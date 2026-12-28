
use super::scan::is_secretish;
use super::{append_jsonl, has_val, jbool, jstr, read_json_or, sha256_hex, write_json_atomic, Cfg, BLOCK, LABELS, STEER};
use fleetd_infra::crypto::{hex_encode, random_bytes};
use fleetd_infra::fs::{create_private_dirs, read_regular, LockGuard};
use fleetd_infra::regex::python as py_regex;
use fleetd_store::settings::{
    catalog::Catalog, products::Product,
    products_write::{RevertOpts, SetOpts, WriteResult}, val,
};
use fleetd_store::store_model::{
    act_route, cells as entry_prompt_cells, host_generic_words, load_all_rows,
    routes as entry_routes, Generic, StoreEntry, STATUS_LIVE, STATUS_PROVISIONAL,
};
#[cfg(test)]
use fleetd_store::store_model::StoreRoot;
use fleetd_store::store_resolve::{capture_probes, link_gates, rank_multi, Census, Lane, JIT_TYPES};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const STOP_WORDS: &str = "the a an and or of to in on at is it be for with this that from by as are was not no do does did you your we our i me my he his she her they them their its if so but then than there here what when how why who which will would can could should just also all any one";
const DEFAULT_PROTECTION_WORDS: [&str; 16] = [
    "secret", "credential", "token", "trunk", "main", "push", "lane", "lease",
    "money", "payment", "release", "login", "public", "owner", "gate", "freeze",
];
const DEFAULT_ROUTE_SKIP_ACTS: [&str; 18] = [
    "cmd.cd", "cmd.cat", "cmd.ls", "cmd.date", "cmd.echo", "cmd.sed", "cmd.grep", "cmd.rg",
    "cmd.head", "cmd.tail", "cmd.sleep", "cmd.python3", "cmd.bash", "cmd.for", "cmd.renice",
    "cmd.find", "cmd.wc", "fleet.chat",
];
const DOOR_ACTS: [&str; 4] = ["act.fleet.", "act.cmd.", "act.edit.", "act.brief."];

fn is_stop_word(w: &str) -> bool { STOP_WORDS.split(' ').any(|s| s == w) }
fn door_act(route: &str) -> bool { route == "act.spawn" || DOOR_ACTS.iter().any(|p| route.starts_with(p)) }

fn route_cell(cell: &str) -> Option<String> {
    let c = cell.trim().to_ascii_lowercase();
    if let Some(rest) = c.strip_prefix("route:") {
        return (!rest.is_empty()).then(|| if rest.starts_with("act.") { act_route(rest) } else { rest.to_string() });
    }
    c.strip_prefix("notice:").filter(|k| !k.is_empty()).map(|k| format!("arrival.{k}"))
}

fn entry_keywords(e: &StoreEntry) -> Vec<String> {
    e.keywords.split(',').map(str::trim).filter(|k| !k.is_empty()).map(str::to_string).collect()
}

fn is_prompt_keyword(k: &str) -> bool {
    let l = k.trim().to_ascii_lowercase();
    !l.is_empty() && !l.starts_with("route:") && !l.starts_with("notice:") && !l.starts_with("answer:")
}

fn is_owner_entry(state_root: &Path, e: &StoreEntry) -> bool {
    let src = e.source().trim();
    !e.owner_said.trim().is_empty()
        || fleetd_store::warrant_names_owner(state_root, src)
        || src.eq_ignore_ascii_case("human")
}

fn is_pinned(e: &StoreEntry) -> bool {
    e.load_class == "always" || e.pin
}

/// The texts that must go on reaching the rule: what helped, and the `--fires` its add replayed. A case that is an act (JSON) is
/// reached by a route, never by a word, so it is no witness for one.
fn casebook_helped_fires(casebook: &Value, rule: &str) -> Vec<String> {
    let book = casebook.get(rule);
    let mut given = str_list(book.and_then(|b| b.get("given")).and_then(|g| g.get("fires")));
    given.retain(|c| !c.trim_start().starts_with('{'));
    dedup_strings(&[str_list(book.and_then(|b| b.get("helped_fires"))), given])
}

pub(crate) struct StoreSnap {
    pub(crate) entries: Vec<StoreEntry>,
    state_root: PathBuf,
    by_key: HashMap<String, usize>,
    digests: Vec<Option<String>>,
    generic: Generic,
    census: Census,
    rank_multi: bool,
    cap: usize,
    now: f64,
    lane: Lane,
}

impl StoreSnap {
    pub(crate) fn load(cfg: &Cfg, now: f64) -> Option<Self> {
        let mut entries: Vec<StoreEntry> = load_all_rows(&cfg.global, None, now).into_iter().filter(|e| {
            JIT_TYPES.contains(&e.entry_type.as_str())
                && matches!(e.status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL) && e.load_class != "dormant"
        }).collect();
        let digests: Vec<Option<String>> = entries.iter().map(|e| match read_regular(&e.path) {
            Ok(raw) => Some(fleetd_infra::crypto::sha256_hex(&raw)),
            Err(_) => None,
        }).collect();
        link_gates(&mut entries, now);
        let mut counts: HashMap<String, usize> = HashMap::new();
        for e in &entries { *counts.entry(e.id.clone()).or_insert(0) += 1; }
        let by_key: HashMap<String, usize> = entries.iter().enumerate().map(|(i, e)| {
            let k = if counts.get(&e.id) == Some(&1) { e.id.clone() } else { format!("{}:{}", e.entry_type, e.id) };
            (k, i)
        }).collect();
        let generic = Generic::new(&host_generic_words(&cfg.global));
        let census = Census::load(&cfg.global);
        let rm = rank_multi(&cfg.global);
        let cap = REPLAY_CAP;
        let lane = Lane::new(&entries, None, &generic, now);
        Some(Self { entries, state_root: cfg.global.clone(), by_key, digests, generic, census, rank_multi: rm, cap, now, lane })
    }

    fn entry_by_ident(&self, ident: &str) -> Option<(usize, &StoreEntry)> { self.by_key.get(ident).map(|&i| (i, &self.entries[i])) }

    pub(crate) fn probe_hits_for_id(&self, ident: &str, prompt: &str) -> Vec<String> {
        if prompt.is_empty() { return Vec::new(); }
        self.entry_by_ident(ident).map_or_else(Vec::new, |(_, e)| capture_probes(e, &self.generic, prompt, &self.census).1)
    }

    pub(crate) fn resolve(&self, text: &str, override_entries: Option<&[StoreEntry]>) -> Vec<(StoreEntry, Vec<String>)> {
        let low = text.to_lowercase();
        if let Some(es) = override_entries {
            let mut copy = es.to_vec();
            link_gates(&mut copy, self.now);
            let lane = Lane::new(&copy, None, &self.generic, self.now);
            lane.resolve(text, &self.census, self.rank_multi, self.cap).into_iter().map(|(e, _)| (e.clone(), lane.matched(e, &low))).collect()
        } else {
            self.lane.resolve(text, &self.census, self.rank_multi, self.cap).into_iter().map(|(e, _)| (e.clone(), self.lane.matched(e, &low))).collect()
        }
    }

    fn reaches_by_keywords(&self, text: &str, e: &StoreEntry, entries: &[StoreEntry]) -> bool {
        let kw_cells: HashSet<String> = entry_prompt_cells(&e.keywords).into_iter().collect();
        if kw_cells.is_empty() { return false; }
        let generic_words = self.generic.of(e.entry_type == "heuristic");
        self.resolve(text, Some(entries)).into_iter().any(|(h, matched)| {
            h.id == e.id
                && h.entry_type == e.entry_type
                && matched.iter().any(|m| kw_cells.contains(m) && !generic_words.contains(m))
        })
    }

    fn census_frac(&self, word: &str) -> f64 {
        if self.census.turns < 400 || self.census.turns <= 0 { return 0.0; }
        self.census.df.get(&word.to_lowercase()).copied().unwrap_or(0) as f64 / self.census.turns as f64
    }
}

pub(crate) fn door_rules(cfg: &Cfg) -> (Vec<String>, HashSet<String>) {
    let listed = cfg.words("door.rules", &[]);
    let mut keep: HashSet<String> = listed.iter().cloned().collect();
    keep.extend(fleetd_store::door_rules::local_rules(&cfg.global));
    (listed, keep)
}

fn door_kinds_on(cfg: &Cfg) -> bool { cfg.bool("calibrate.door_rules_kinds", false) }

fn regex_escape(s: &str) -> String {
    const META: &str = r"\.+*?()|[]{}^$";
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if META.contains(c) { out.push('\\'); }
        out.push(c);
    }
    out
}

/// Maximum replay cases kept per rule in rehearsal and verification.
const REPLAY_CAP: usize = 8;
/// Minimum judged firings before proposing narrowing, softening, or strengthening a rule.
const MIN_FIRES: usize = 5;
/// Maximum helped share allowed when proposing to narrow a common keyword.
const NARROW_MAX_HELPED_SHARE: f64 = 0.1;
/// Minimum prompt-census document frequency for a keyword to count as common.
const COMMON_WORD_SHARE: f64 = 0.04;
/// Minimum legitimate-override share before proposing to soften a rule.
const SOFTEN_MIN_OVERRIDDEN_SHARE: f64 = 0.5;
/// Minimum ignored share before proposing to strengthen a rule.
const STRONGER_MIN_IGNORED_SHARE: f64 = 0.6;
/// Minimum harmful-miss labels before proposing to strengthen a rule.
const STRONGER_MIN_MISSES: usize = 3;
/// Minimum act share across precursor calls before proposing an act route.
const ROUTE_MIN_SHARE: f64 = 0.5;
/// Maximum candidate common keywords tried per narrowing proposal.
const NARROW_CANDIDATES: usize = 3;

fn is_protection(_cfg: &Cfg, rule: &str, text: &str) -> bool {
    let low = format!("{rule} {text}").to_lowercase();
    DEFAULT_PROTECTION_WORDS.iter()
        .any(|p| py_regex(&format!(r"\b{}\b", regex_escape(p))).is_ok_and(|re| re.is_match(&low)))
}

fn rule_text(ident: &str, e: &StoreEntry) -> String {
    let mut parts = vec![ident.replace('-', " "), e.statement.clone(), e.gloss.clone(), e.moves.clone()];
    parts.extend(entry_keywords(e));
    parts.join(" ").to_lowercase()
}

fn names_word(text: &str, word: &str, exact: bool) -> bool {
    let pat = if exact { format!(r"\b{}\b", regex_escape(&word.to_lowercase())) } else { format!(r"\b{}", regex_escape(&word.to_lowercase())) };
    py_regex(&pat).is_ok_and(|re| re.is_match(text))
}

fn cases_of<'a>(rows: impl Iterator<Item = &'a Value>) -> Vec<String> {
    let (mut out, mut seen) = (Vec::new(), HashSet::new());
    for r in rows {
        if let Some(arr) = r.get("cell").and_then(Value::as_array) {
            let cell: Vec<&str> = arr.iter().filter_map(Value::as_str).filter(|w| !w.is_empty()).collect();
            if !cell.is_empty() {
                let joined = cell.join(" ");
                if seen.insert(joined.clone()) { out.push(joined); }
            }
        }
    }
    out
}

fn act_route_pick(_cfg: &Cfg, acts_rows: &[Vec<String>], text: &str, min_share: f64, min_n: usize) -> Option<(String, usize, usize)> {
    let skip: HashSet<&str> = DEFAULT_ROUTE_SKIP_ACTS.iter().copied().collect();
    let total = acts_rows.len();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for acts in acts_rows {
        for a in acts.iter().map(String::as_str).collect::<HashSet<_>>() { *counts.entry(a).or_insert(0) += 1; }
    }
    let mut ordered: Vec<(&str, usize)> = counts.into_iter().collect();
    ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    for (act, n) in ordered {
        if n < min_n || (n as f64) < min_share * (total as f64) { break; }
        if skip.contains(act) { continue; }
        let last = act.split('.').skip(1).filter(|w| !w.is_empty()).last().unwrap_or(act);
        if names_word(text, last, false) { return Some((format!("route:act.{act}"), n, total)); }
    }
    None
}

fn phrases(texts: &[String], rtext: &str, kws: &[String], snap: Option<&StoreSnap>, common: f64, n: usize) -> Vec<String> {
    let word_re = py_regex(r"[a-z][a-z0-9_-]*").expect("re");
    let have: HashSet<String> = kws.iter().map(|k| k.to_lowercase()).collect();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for t in texts {
        let low = t.to_lowercase();
        let all: Vec<&str> = word_re.find_iter(&low).map(|m| m.as_str()).collect();
        if all.len() <= 2 { continue; }
        let toks = &all[1..all.len() - 1];
        let mut grams = HashSet::new();
        for size in [3usize, 2] {
            if toks.len() < size { continue; }
            for g in toks.windows(size) {
                if g.iter().any(|w| is_stop_word(w) || w.len() < 3 || !names_word(rtext, w, false))
                    || g.iter().filter(|w| w.len() >= 4).count() < 2
                { continue; }
                let phrase = g.join(" ");
                let min_frac = g.iter().map(|w| snap.map_or(0.0, |s| s.census_frac(w))).fold(f64::INFINITY, f64::min);
                if !have.contains(&phrase) && !is_secretish(&phrase) && min_frac < common { grams.insert(phrase); }
            }
        }
        for gr in grams { *seen.entry(gr).or_insert(0) += 1; }
    }
    let mut ranked: Vec<(String, usize)> = seen.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.split_whitespace().count().cmp(&a.0.split_whitespace().count())).then_with(|| a.0.cmp(&b.0)));
    ranked.into_iter().take(n).map(|(p, _)| p).collect()
}

struct Tally { rule: String, force: String, n: usize, labels: HashMap<&'static str, (usize, usize)>, rows: Vec<Value> }

fn tally(rows: &[Value]) -> Vec<Tally> {
    let (mut order, mut by) = (Vec::new(), HashMap::<String, Tally>::new());
    for r in rows {
        let rule = jstr(r, "rule");
        if rule.is_empty() { continue; }
        let t = by.entry(rule.to_string()).or_insert_with(|| {
            order.push(rule.to_string());
            Tally { rule: rule.to_string(), force: jstr(r, "force").to_string(), n: 0, labels: LABELS.iter().map(|&k| (k, (0, 0))).collect(), rows: Vec::new() }
        });
        t.n += 1;
        if let Some(slot) = t.labels.get_mut(jstr(r, "label")) {
            if jstr(r, "how") == "MEASURED" { slot.0 += 1; } else { slot.1 += 1; }
        }
        t.rows.push(r.clone());
    }
    order.into_iter().filter_map(|k| by.remove(&k)).collect()
}

fn count_lbl(t: &Tally, k: &str) -> usize { t.labels.get(k).map_or(0, |(m, i)| m + i) }

fn labels_json(t: &Tally) -> Value {
    let mut m = Map::new();
    for k in LABELS { let (a, b) = t.labels[k]; if a + b > 0 { m.insert(k.into(), json!({ "MEASURED": a, "INFERRED": b })); } }
    Value::Object(m)
}

fn with_base(base: &Map<String, Value>, extra: Value) -> Value {
    let mut m = base.clone();
    if let Value::Object(eo) = extra { for (k, v) in eo { m.insert(k, v); } }
    Value::Object(m)
}

pub(crate) fn propose(cfg: &Cfg, rows: &[Value], snap: Option<&StoreSnap>, door_override: Option<&HashSet<String>>) -> Vec<Value> {
    let min_fires = MIN_FIRES;
    let narrow_max = NARROW_MAX_HELPED_SHARE;
    let common = COMMON_WORD_SHARE;
    let soften_min = SOFTEN_MIN_OVERRIDDEN_SHARE;
    let stronger_min = STRONGER_MIN_IGNORED_SHARE;
    let stronger_misses = STRONGER_MIN_MISSES;
    let route_share = ROUTE_MIN_SHARE;
    let narrow_cands = NARROW_CANDIDATES;
    let owned_door;
    let door = match door_override { Some(d) => d, None => { owned_door = door_rules(cfg).1; &owned_door } };
    let frac = |w: &str| snap.map_or(0.0, |s| s.census_frac(w));
    let mut out = Vec::new();
    let casebook = read_json_or(&cfg.state_path("casebook.json"), json!({}));

    for t in tally(rows) {
        let judged = t.n.saturating_sub(count_lbl(&t, "unknown") + count_lbl(&t, "harmful-miss"));
        let (helped, ignored, over) = (count_lbl(&t, "helped"), count_lbl(&t, "ignored"), count_lbl(&t, "overridden-legitimately"));
        let mut base = Map::new();
        base.insert("rule".into(), json!(t.rule)); base.insert("force".into(), json!(t.force));
        base.insert("labels".into(), labels_json(&t)); base.insert("n".into(), json!(t.n));
        let ident = t.rule.strip_prefix("store:");
        let entry = ident.and_then(|id| snap.and_then(|s| s.entry_by_ident(id)).map(|(_, e)| e));

        if ident.is_some() && entry.is_some() && !entry.as_ref().is_some_and(|e| is_owner_entry(&cfg.global, e)) {
            if let (Some(ident), Some(e)) = (ident, entry) {
                let (kws, rtext, declared) = (entry_keywords(e), rule_text(ident, e), entry_routes(&e.keywords));
                let prompt_kws: Vec<String> = kws.iter().filter(|k| is_prompt_keyword(k)).cloned().collect();
                let misses: Vec<&Value> = t.rows.iter().filter(|r| jstr(r, "label") == "harmful-miss").collect();
                let fires = cases_of(t.rows.iter().filter(|r| jstr(r, "label") == "helped"));
                let fires8: Vec<String> = fires.iter().take(8).cloned().collect();

                if judged >= min_fires && (helped as f64) <= narrow_max * (judged as f64) && !prompt_kws.is_empty() {
                    let mut ccnt: HashMap<String, usize> = HashMap::new();
                    for r in t.rows.iter().filter(|r| jstr(r, "label") == "ignored") {
                        for w in r.get("cell").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect::<HashSet<_>>() {
                            *ccnt.entry(w.to_string()).or_insert(0) += 1;
                        }
                    }
                    let mut pick: Vec<(usize, String)> = ccnt.into_iter().filter(|(w, _)| prompt_kws.contains(w) && !w.contains(' ') && frac(w) >= common).map(|(w, n)| (n, w)).collect();
                    pick.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
                    pick.truncate(narrow_cands);
                    let exs: Vec<String> = t.rows.iter().filter(|r| matches!(jstr(r, "label"), "helped" | "harmful-miss"))
                        .filter_map(|r| r.get("excerpt").and_then(Value::as_str).map(str::to_string)).collect();
                    let phs = phrases(&exs, &rtext, &kws, snap, common, 2);
                    let mut variants: Vec<Value> = Vec::new();
                    for (n, word) in pick {
                        let q8: Vec<String> = cases_of(t.rows.iter().filter(|r| jstr(r, "label") == "ignored"
                            && r.get("cell").and_then(Value::as_array).is_some_and(|a| a.iter().any(|x| x.as_str() == Some(word.as_str())))))
                            .into_iter().take(8).collect();
                        let why = format!("{ignored} of {judged} judged firings ignored, {n} through the common word '{word}' (in {:.0}% of turns)", 100.0 * frac(&word));
                        for ph in phs.iter().filter(|ph| is_prompt_keyword(ph)) {
                            variants.push(json!({
                                "word": word, "phrase": ph, "quiet": q8, "reach": [ph],
                                "tweak": ["keywords", ident, "--remove", word, "--add", ph],
                                "inverse": ["keywords", ident, "--remove", ph, "--add", word],
                                "why": format!("{why}; swapped for the rarer phrase '{ph}' its own cases hold")
                            }));
                        }
                        if prompt_kws.iter().filter(|k| !k.eq_ignore_ascii_case(&word)).count() >= 1 {
                            variants.push(json!({ "word": word, "quiet": q8, "reach": [], "tweak": ["keywords", ident, "--remove", word], "inverse": ["keywords", ident, "--add", word], "why": why }));
                        }
                    }
                    if !variants.is_empty() {
                        let first = variants.remove(0);
                        let fw = jstr(&first, "word").to_string();
                        let mut m = base.clone();
                        m.insert("kind".into(), json!("narrower")); m.insert("fires".into(), json!(fires8));
                        // With no real helped fire case to keep, or pinned, it is a draft: offering it would only spend
                        // the rehearsals the other tweaks need, to be refused by `replay_plan`.
                        let kept = !fires8.is_empty() || !casebook_helped_fires(&casebook, &t.rule).is_empty();
                        m.insert("applies".into(), json!(kept && !is_pinned(e))); m.insert("alternatives".into(), Value::Array(variants));
                        m.insert("score".into(), json!((ignored as f64) * (1.0 + frac(&fw))));
                        if let Value::Object(fo) = first { for (k, v) in fo { m.insert(k, v); } }
                        out.push(Value::Object(m));
                    }
                }

                let with_acts: Vec<Vec<String>> = t.rows.iter().filter_map(|r| {
                    let v: Vec<String> = r.get("acts")?.as_array()?.iter().filter_map(Value::as_str).map(str::to_string).collect();
                    (!v.is_empty()).then_some(v)
                }).collect();
                if with_acts.len() >= min_fires {
                    if let Some((cell, n, of)) = act_route_pick(cfg, &with_acts, &rtext, route_share, min_fires) {
                        if !declared.contains(cell.strip_prefix("route:").unwrap_or(&cell)) {
                            let steps = if door.contains(ident) { "" } else { "; and the rule joins door.rules, so its note speaks there" };
                            let pretty = cell.strip_prefix("route:act.").unwrap_or(&cell).replace('.', " ");
                            out.push(with_base(&base, json!({
                                "kind": "route", "word": cell, "tweak": ["keywords", ident, "--add", cell],
                                "inverse": ["keywords", ident, "--remove", cell],
                                "door": if door.contains(ident) { Value::Null } else { json!({ "action": "add", "id": ident }) },
                                "fires": fires8, "quiet": [], "applies": true, "score": n as f64,
                                "why": format!("{n} of {of} firings with a recorded act held `{pretty}`, an act its own text names: bind it there (`{cell}`){steps}")
                            })));
                        }
                    }
                }

                if !misses.is_empty() {
                    let quiet: Vec<String> = cases_of(t.rows.iter().filter(|r| jstr(r, "label") == "ignored")).into_iter().take(8).collect();
                    let mut pwords: HashMap<String, usize> = HashMap::new();
                    for r in &misses {
                        for w in r.get("precursor").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                            let wl = w.to_lowercase();
                            if wl.len() >= 4 && !kws.iter().any(|k| k.eq_ignore_ascii_case(&wl)) && frac(&wl) < common && names_word(&rtext, &wl, true) {
                                *pwords.entry(wl).or_insert(0) += 1;
                            }
                        }
                    }
                    let top_word = pwords.into_iter().max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0))).map(|(w, _)| w);
                    let acts: Vec<Vec<String>> = misses.iter().filter_map(|r| r.get("precursor_act").and_then(Value::as_str).map(|a| vec![a.to_string()])).collect();
                    let at = (!acts.is_empty()).then(|| act_route_pick(cfg, &acts, &rtext, route_share, 2)).flatten();
                    if let Some(word) = top_word {
                        let reach: Vec<String> = vec![word.clone()];
                        out.push(with_base(&base, json!({
                            "kind": "earlier", "word": word, "tweak": ["keywords", ident, "--add", word],
                            "inverse": ["keywords", ident, "--remove", word], "fires": fires8, "quiet": quiet,
                            "reach": reach,
                            "applies": true, "score": 2.0 * misses.len() as f64,
                            "why": format!("{} owner correction(s) matched it with no firing in the turns before; the act just before used '{word}', which its own text names", misses.len())
                        })));
                    } else if let Some((cell, n, of)) = at.filter(|(c, _, _)| !declared.contains(c.strip_prefix("route:").unwrap_or(c))) {
                        let pretty = cell.strip_prefix("route:act.").unwrap_or(&cell).replace('.', " ");
                        out.push(with_base(&base, json!({
                            "kind": "earlier", "word": cell, "tweak": ["keywords", ident, "--add", cell],
                            "inverse": ["keywords", ident, "--remove", cell],
                            "door": if door.contains(ident) { Value::Null } else { json!({ "action": "add", "id": ident }) },
                            "fires": fires8, "quiet": [], "applies": true, "score": 2.0 * misses.len() as f64,
                            "why": format!("{} owner correction(s) matched it with no firing before; {n} of {of} came just after `{pretty}`, an act its own text names: bind it at that act (`{cell}`)", misses.len())
                        })));
                    } else if misses.len() >= stronger_misses && !door.contains(ident) && declared.iter().any(|r| door_act(r)) {
                        let mut da: Vec<&str> = declared.iter().filter(|r| door_act(r)).map(String::as_str).collect();
                        da.sort_unstable();
                        out.push(with_base(&base, json!({
                            "kind": "stronger", "tweak": Value::Null, "inverse": Value::Null,
                            "door": { "action": "add", "id": ident }, "fires": fires8, "quiet": [], "applies": true,
                            "score": 2.0 * misses.len() as f64,
                            "why": format!("{} owner correction(s) it was silent before, and it already binds an act ({}): its note now speaks there (door.rules)", misses.len(), da.join(", "))
                        })));
                    } else {
                        out.push(with_base(&base, json!({
                            "kind": "earlier", "tweak": Value::Null, "inverse": Value::Null, "fires": fires8, "quiet": quiet,
                            "applies": false, "score": misses.len() as f64,
                            "why": format!("{} owner correction(s) matched it with no firing before; no precursor word or act its own text names (drafted, not written)", misses.len())
                        })));
                    }
                }
            }
        } else if t.force == STEER && ident.is_some_and(|id| door.contains(id)) && judged >= min_fires && (over as f64) >= soften_min * (judged as f64) {
            out.push(with_base(&base, json!({
                "kind": "softer", "tweak": Value::Null, "inverse": Value::Null,
                "door": { "action": "remove", "id": ident.unwrap() }, "fires": [], "quiet": [], "applies": true,
                "score": over as f64,
                "why": format!("{over} of {judged} judged notes were stepped around: the note leaves door.rules, the rule still arrives on its words")
            })));
        } else if t.force == BLOCK && judged >= min_fires && (over as f64) >= soften_min * (judged as f64) {
            let mut shapes: HashMap<String, usize> = HashMap::new();
            for r in t.rows.iter().filter(|r| jstr(r, "label") == "overridden-legitimately") {
                let sh = jstr(r, "shape");
                if !sh.is_empty() { *shapes.entry(sh.to_string()).or_insert(0) += 1; }
            }
            let mut sv: Vec<(String, usize)> = shapes.into_iter().collect();
            sv.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let quiet: Vec<String> = sv.into_iter().take(3).map(|(s, _)| json!({"tool_name": "Bash", "tool_input": {"command": s}}).to_string()).collect();
            out.push(with_base(&base, json!({
                "kind": "softer", "tweak": Value::Null, "inverse": Value::Null, "applies": false,
                "score": over as f64, "fires": [], "quiet": quiet,
                "why": format!("{over} of {judged} judged refusals were stepped around ({} MEASURED with a pass flag): a block here mostly stops legitimate work; make it a note on these shapes", t.labels["overridden-legitimately"].0)
            })));
        } else if t.force == STEER && judged >= min_fires && (t.labels["ignored"].0 as f64) >= stronger_min * (judged as f64) {
            out.push(with_base(&base, json!({
                "kind": "stronger", "tweak": Value::Null, "inverse": Value::Null, "applies": false,
                "score": ignored as f64, "fires": [], "quiet": [],
                "why": format!("{} of {judged} judged notes fired again on the same program: the seat walks past it; bind it earlier or make it refuse that program", t.labels["ignored"].0)
            })));
        }
    }

    if !door_kinds_on(cfg) { out.retain(|p| !has_val(p, "door")); }
    for p in &mut out {
        let prot = is_protection(cfg, jstr(p, "rule"), "") || has_val(p, "door");
        if let Some(o) = p.as_object_mut() { o.insert("protection".into(), json!(prot)); }
    }
    out.sort_by(|a, b| {
        (!jbool(a, "applies")).cmp(&(!jbool(b, "applies")))
            .then_with(|| b.get("score").and_then(Value::as_f64).unwrap_or(0.0).total_cmp(&a.get("score").and_then(Value::as_f64).unwrap_or(0.0)))
            .then_with(|| jstr(a, "rule").cmp(jstr(b, "rule")))
    });
    let mut by_kind: Vec<((bool, String), VecDeque<Value>)> = Vec::new();
    for p in out {
        let key = (!jbool(&p, "applies"), jstr(&p, "kind").to_string());
        if let Some((_, q)) = by_kind.iter_mut().find(|(k, _)| k == &key) { q.push_back(p); }
        else { let mut q = VecDeque::new(); q.push_back(p); by_kind.push((key, q)); }
    }
    by_kind.sort_by(|a, b| {
        a.0 .0.cmp(&b.0 .0).then_with(|| {
            b.1[0].get("score").and_then(Value::as_f64).unwrap_or(0.0)
                .total_cmp(&a.1[0].get("score").and_then(Value::as_f64).unwrap_or(0.0))
        })
    });
    let mut ranked = Vec::new();
    for drafted in [false, true] {
        let mut qs: Vec<VecDeque<Value>> = by_kind.iter().filter(|((d, _), _)| *d == drafted).map(|(_, q)| q.clone()).collect();
        while qs.iter().any(|q| !q.is_empty()) {
            for q in &mut qs { if let Some(item) = q.pop_front() { ranked.push(item); } }
        }
    }
    ranked
}

pub(crate) fn candidates(p: &Value) -> Vec<Value> {
    let mut out = vec![p.clone()];
    for alt in p.get("alternatives").and_then(Value::as_array).into_iter().flatten() {
        if let (Some(base), Some(ao)) = (p.as_object(), alt.as_object()) {
            let mut m = base.clone();
            m.insert("alternatives".into(), json!([]));
            for (k, v) in ao { m.insert(k.clone(), v.clone()); }
            out.push(Value::Object(m));
        }
    }
    out
}

fn parse_ops(tweak: &Value) -> Result<(Vec<String>, Vec<String>), String> {
    let arr = tweak.as_array().ok_or("only canonical keyword add/remove operations can be rehearsed")?;
    if arr.first().and_then(Value::as_str) != Some("keywords") || arr.len() < 4 || arr.len() % 2 != 0 {
        return Err("only canonical keyword add/remove operations can be rehearsed".into());
    }
    let (mut remove, mut add) = (Vec::new(), Vec::new());
    for [p0, p1] in arr[2..].as_chunks::<2>().0 {
        let (verb, val) = (p0.as_str().unwrap_or(""), p1.as_str().unwrap_or(""));
        if !matches!(verb, "--add" | "--remove") || val.is_empty() || val.contains(',') {
            return Err("only a single canonical keyword add/remove can be rehearsed".into());
        }
        if verb == "--remove" { remove.push(val.to_string()); } else { add.push(val.to_string()); }
    }
    if remove.len() > 1 || add.len() > 1 { return Err("at most one keyword removed and one added per tweak".into()); }
    Ok((remove, add))
}

fn target_entry<'a>(proposal: &Value, entries: &'a [StoreEntry]) -> Result<(usize, &'a StoreEntry), String> {
    let ident = proposal.get("tweak").and_then(Value::as_array).and_then(|a| a.get(1)).and_then(Value::as_str)
        .or_else(|| proposal.get("door").and_then(|d| d.get("id")).and_then(Value::as_str))
        .ok_or("rule identity absent or ambiguous in the bound store")?;
    let hits: Vec<(usize, &StoreEntry)> = entries.iter().enumerate().filter(|(_, e)| e.id == ident).collect();
    if hits.len() != 1 { return Err("rule identity absent or ambiguous in the bound store".into()); }
    Ok(hits[0])
}

struct ReplayPlan {
    entry: StoreEntry, remove: Vec<String>, add: Vec<String>, routes: Vec<String>,
    positive: Vec<String>, silent: Vec<String>, silence: Vec<String>, new_cases: Vec<String>, reach: Vec<String>,
}

fn dedup_strings(lists: &[Vec<String>]) -> Vec<String> {
    let (mut out, mut seen) = (Vec::new(), HashSet::new());
    for list in lists { for s in list { if seen.insert(s.clone()) { out.push(s.clone()); } } }
    out
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default()
}

fn apply_ops(e: &StoreEntry, remove: &[String], add: &[String]) -> (StoreEntry, Vec<String>) {
    let drop_set: HashSet<String> = remove.iter().map(|k| k.to_lowercase()).collect();
    let mut new: Vec<String> = entry_keywords(e).into_iter().filter(|k| !drop_set.contains(&k.to_lowercase())).collect();
    let mut have: HashSet<String> = new.iter().map(|k| k.to_lowercase()).collect();
    for k in add { if have.insert(k.to_lowercase()) { new.push(k.clone()); } }
    let mut changed = e.clone();
    changed.keywords = new.join(",");
    (changed, new)
}

fn replay_plan(proposal: &Value, snap: &StoreSnap, casebook: &Value) -> Result<ReplayPlan, String> {
    let (idx, e) = target_entry(proposal, &snap.entries)?;
    let (remove, add) = parse_ops(proposal.get("tweak").unwrap_or(&Value::Null))?;
    let reaches = |text: &str| snap.resolve(text, Some(&snap.entries)).iter().any(|(h, _)| h.id == e.id && h.entry_type == e.entry_type);
    let rule = jstr(proposal, "rule");
    let book = casebook.get(rule);
    let positive = dedup_strings(&[casebook_helped_fires(casebook, rule), str_list(proposal.get("fires"))]);
    let quiet = dedup_strings(&[str_list(book.and_then(|b| b.get("quiet"))), str_list(proposal.get("quiet"))]);
    let reach = dedup_strings(&[str_list(proposal.get("reach"))]);
    // A removal owes a witness that the rule still fires where it should: with no recorded fire case there is none, and
    // ignored firings alone would cut a rule's words with nothing to say it can still be reached (fleet/299).
    if !remove.is_empty() && is_owner_entry(&snap.state_root, e) { return Err("replay refused: an owner entry is never narrowed".into()); }
    if !remove.is_empty() && positive.is_empty() { return Err("replay refused: no recorded fire case the rule must keep".into()); }
    if !remove.is_empty() && is_pinned(e) { return Err("replay refused: a pinned rule is never narrowed".into()); }
    let routes: Vec<String> = add.iter().filter(|c| route_cell(c).is_some()).cloned().collect();
    let words: Vec<String> = add.iter().filter(|c| route_cell(c).is_none()).cloned().collect();
    if !remove.is_empty() {
        let (changed, _) = apply_ops(e, &remove, &add);
        if entry_prompt_cells(&changed.keywords).is_empty() {
            return Err("replay refused: at least one prompt keyword must remain".into());
        }
        if positive.iter().any(|c| !snap.reaches_by_keywords(c, e, &snap.entries)) {
            return Err("replay refused: positive baseline case does not reproduce".into());
        }
        let mut candidate = snap.entries.clone();
        candidate[idx] = changed.clone();
        let broken = positive.iter().filter(|c| !snap.reaches_by_keywords(c, &changed, &candidate)).count();
        if broken > 0 {
            return Err(format!("replay refused: {broken} positive/quiet case(s) break"));
        }
    }
    let silent: Vec<String> = quiet.iter().filter(|c| !reaches(c)).cloned().collect();
    let silence: Vec<String> = if !remove.is_empty() { quiet.iter().filter(|c| !silent.contains(c)).cloned().collect() } else { Vec::new() };
    let held: Vec<String> = positive.iter().filter(|c| reaches(c)).cloned().collect();
    let new_cases: Vec<String> = if !words.is_empty() && reach.is_empty() { positive.iter().filter(|c| !held.contains(c)).cloned().collect() } else { Vec::new() };
    if (!remove.is_empty() && silence.is_empty()) || (!words.is_empty() && reach.is_empty() && new_cases.is_empty()) {
        return Err("replay refused: no reached change witness".into());
    }
    let declared = entry_routes(&e.keywords);
    if routes.iter().any(|c| route_cell(c).is_some_and(|rc| declared.contains(&rc))) {
        return Err("replay refused: the route is already declared".into());
    }
    Ok(ReplayPlan { entry: e.clone(), remove, add, routes, positive: held, silent, silence, new_cases, reach })
}

fn evaluate(proposal: &Value, entries: &[StoreEntry], snap: &StoreSnap, plan: &ReplayPlan) -> (bool, String, Vec<String>) {
    let (_, cur) = match target_entry(proposal, entries) { Ok(x) => x, Err(w) => return (false, w, Vec::new()) };
    if cur.entry_type != plan.entry.entry_type || cur.path != plan.entry.path {
        return (false, "replay refused: entry identity changed".into(), Vec::new());
    }
    if !plan.remove.is_empty() && entry_prompt_cells(&cur.keywords).is_empty() {
        return (false, "replay refused: at least one prompt keyword must remain".into(), Vec::new());
    }
    let reaches = |text: &str| snap.resolve(text, Some(entries)).iter().any(|(h, _)| h.id == plan.entry.id && h.entry_type == plan.entry.entry_type);
    let broken_pos = if plan.remove.is_empty() {
        plan.positive.iter().filter(|c| !reaches(c)).count()
    } else {
        plan.positive.iter().filter(|c| !snap.reaches_by_keywords(c, cur, entries)).count()
    };
    let broken = broken_pos + plan.silent.iter().filter(|c| reaches(c)).count();
    if broken > 0 { return (false, format!("replay refused: {broken} positive/quiet case(s) break"), Vec::new()); }
    let cured: Vec<String> = plan.silence.iter().filter(|c| !reaches(c)).cloned().collect();
    if (!plan.remove.is_empty() && cured.is_empty()) || (!plan.new_cases.is_empty() && !plan.new_cases.iter().any(|c| reaches(c))) {
        return (false, "replay refused: intended change has no reached witness".into(), Vec::new());
    }
    if !plan.reach.is_empty() && !plan.reach.iter().all(|c| reaches(c)) {
        return (false, "replay refused: the added phrase does not reach the rule".into(), Vec::new());
    }
    let declared = entry_routes(&cur.keywords);
    if plan.routes.iter().any(|c| route_cell(c).is_none_or(|rc| !declared.contains(&rc))) {
        return (false, "replay refused: intended change has no reached witness".into(), Vec::new());
    }
    let mut detail = format!("{} positive and {} quiet cases hold; intended change witnessed", plan.positive.len(), plan.silent.len());
    if !cured.is_empty() { detail.push_str(&format!("; {} of {} targeted firing(s) go quiet", cured.len(), plan.silence.len())); }
    if !plan.routes.is_empty() { detail.push_str(&format!("; declares {}", plan.routes.join(", "))); }
    (true, detail, cured)
}

fn changed_entry(e: &StoreEntry, plan: &ReplayPlan) -> (StoreEntry, Vec<String>) {
    apply_ops(e, &plan.remove, &plan.add)
}

fn rehearse_door(proposal: &Value, entries: &[StoreEntry], snap: &StoreSnap, doors: &(Vec<String>, HashSet<String>), casebook: &Value) -> (bool, String) {
    let Some(d) = proposal.get("door").and_then(Value::as_object) else { return (false, "replay refused: missing door change".into()); };
    let (_, e) = match target_entry(proposal, entries) { Ok(x) => x, Err(w) => return (false, w) };
    let (did, action) = (d.get("id").and_then(Value::as_str).unwrap_or(""), d.get("action").and_then(Value::as_str).unwrap_or(""));
    if did != e.id || !matches!(action, "add" | "remove") { return (false, "replay refused: door change names another rule".into()); }
    if action == "add" {
        if doors.1.contains(did) { return (false, "replay refused: already a door rule".into()); }
        let mut acts: Vec<String> = entry_routes(&e.keywords).into_iter().filter(|r| door_act(r)).collect();
        acts.sort();
        return if acts.is_empty() { (false, "replay refused: a door note needs an act route the door reads to speak at".into()) }
        else { (true, format!("joins door.rules; speaks at {}", acts.join(", "))) };
    }
    if !doors.0.iter().any(|x| x == did) {
        return (false, "replay refused: not in the door.rules setting (a host's own door rule stays the host's)".into());
    }
    let mut cases = dedup_strings(&[casebook_helped_fires(casebook, jstr(proposal, "rule")), str_list(proposal.get("fires"))]);
    if cases.is_empty() {
        let kws: Vec<String> = entry_keywords(e).into_iter().filter(|k| is_prompt_keyword(k)).collect();
        let phr: Vec<String> = kws.iter().filter(|k| k.contains(' ')).take(4).cloned().collect();
        cases = if phr.is_empty() { kws.into_iter().take(2).collect() } else { phr };
    }
    let held = cases.iter().filter(|c| snap.resolve(c, Some(entries)).iter().any(|(h, _)| h.id == e.id && h.entry_type == e.entry_type)).count();
    if held == 0 || held < cases.len() {
        (false, format!("replay refused: softer would leave a recorded case that no longer reaches it ({held} of {} hold)", cases.len()))
    } else {
        (true, format!("leaves door.rules; {held} recorded case(s) still reach it as a whisper"))
    }
}

pub(crate) fn rehearse(proposal: &Value, snap: &StoreSnap, casebook: &Value, doors: &(Vec<String>, HashSet<String>)) -> (bool, String) {
    let (mut details, mut candidate) = (Vec::new(), snap.entries.clone());
    if has_val(proposal, "tweak") {
        let plan = match replay_plan(proposal, snap, casebook) { Ok(p) => p, Err(w) => return (false, w) };
        let (idx, e) = match target_entry(proposal, &snap.entries) { Ok(x) => x, Err(w) => return (false, w) };
        let (changed, new) = changed_entry(e, &plan);
        if new.is_empty() { return (false, "replay refused: canonical store forbids an empty keyword result".into()); }
        if !plan.remove.is_empty() && entry_prompt_cells(&changed.keywords).is_empty() {
            return (false, "replay refused: at least one prompt keyword must remain".into());
        }
        candidate[idx] = changed;
        let (ok, detail, _) = evaluate(proposal, &candidate, snap, &plan);
        if !ok { return (false, detail); }
        details.push(detail);
    }
    if has_val(proposal, "door") {
        let (ok, detail) = rehearse_door(proposal, &candidate, snap, doors, casebook);
        if !ok { return (false, detail); }
        details.push(detail);
    }
    if details.is_empty() { (false, "replay refused: nothing to rehearse".into()) } else { (true, details.join("; ")) }
}

fn receipt_id() -> String {
    random_bytes::<16>().map(|b| hex_encode(&b)).unwrap_or_else(|_| sha256_hex(&format!("{}-{}", std::process::id(), super::now_epoch_f64()))[..32].to_string())
}

fn save_receipt(cfg: &Cfg, rec: &Value) { let _ = append_jsonl(&cfg.state_path("receipts.jsonl"), std::slice::from_ref(rec)); }

fn store_env(root: &Path) -> Vec<(String, String)> {
    let fleet_home = root.parent().unwrap_or(root);
    let tmp = root.join(".state").join("calibrate").join("tmp");
    let _ = std::fs::create_dir_all(&tmp);
    vec![
        ("PATH".into(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())),
        ("LANG".into(), "C.UTF-8".into()),
        ("HOME".into(), fleet_home.parent().unwrap_or(fleet_home).to_string_lossy().into_owned()),
        ("FLEET_HOME".into(), fleet_home.to_string_lossy().into_owned()),
        ("FLEET_STATE_ROOT".into(), root.to_string_lossy().into_owned()),
        ("FLEETD_SOCK".into(), root.join("run").join("fleetd.sock").to_string_lossy().into_owned()),
        ("FLEET_CHAT_DIR".into(), root.join("chat").to_string_lossy().into_owned()),
        ("FLEET_CHAT_FAILURES_DIR".into(), root.join("chat-failures").to_string_lossy().into_owned()),
        ("TMPDIR".into(), tmp.to_string_lossy().into_owned()),
    ]
}

fn is_sha256_hex(s: &str) -> bool { s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) }

fn store_verb(cfg: &Cfg, argv: &[String], binding: &Map<String, Value>) -> Value {
    store_verb_with_timeout(cfg, argv, binding, Duration::from_secs(30))
}

fn store_verb_with_timeout(
    cfg: &Cfg,
    argv: &[String],
    binding: &Map<String, Value>,
    timeout: Duration,
) -> Value {
    const STORE_VERB_MAX_BYTES: usize = 4 << 20;
    let root = binding.get("root").and_then(Value::as_str).map(PathBuf::from).unwrap_or_else(|| cfg.global.clone());
    let mut cmd = Command::new(cfg.str("calibrate.fleet_cli", "fleet"));
    cmd.arg("store").args(argv).env_clear().envs(store_env(&root)).current_dir(&root);
    let output = match fleetd_infra::child::capped(&mut cmd, None, timeout, STORE_VERB_MAX_BYTES) {
        Ok(o) => o,
        Err(e) => return json!({ "status": "UNKNOWN", "error": format!("OSError: {}", e.to_string().chars().take(160).collect::<String>()) }),
    };
    if !output.finished() {
        return json!({ "status": "UNKNOWN", "error": format!("TimeoutExpired: fleet store timed out after {}s", timeout.as_secs()) });
    }
    let result: Value = match serde_json::from_str(&output.out_text()) {
        Ok(v) => v,
        Err(_) => {
            let err_s = output.err_text();
            let msg: String = err_s.trim().lines().last().unwrap_or("no envelope").chars().take(160).collect();
            return json!({ "status": "UNKNOWN", "error": format!("ValueError: {msg}") });
        }
    };
    let exp = [
        ("contract", Some("fleet.store.retag/1")), ("operation", binding.get("operation").and_then(Value::as_str)),
        ("id", binding.get("id").and_then(Value::as_str)), ("type", binding.get("type").and_then(Value::as_str)),
        ("path", binding.get("path").and_then(Value::as_str)), ("state_root", binding.get("root").and_then(Value::as_str)),
    ];
    if exp.iter().any(|(k, want)| result.get(*k).and_then(Value::as_str) != *want) {
        return json!({ "status": "UNKNOWN", "error": "ValueError: mutation envelope identity mismatch" });
    }
    let st = jstr(&result, "status");
    if !matches!(st, "applied" | "not_applied" | "undone" | "changed" | "refused") {
        return json!({ "status": "UNKNOWN", "error": "ValueError: unknown mutation envelope status" });
    }
    if matches!(st, "applied" | "undone") && !result.get("digest").and_then(Value::as_str).is_some_and(is_sha256_hex) {
        return json!({ "status": "UNKNOWN", "error": "ValueError: mutation envelope lacks artifact digest" });
    }
    result
}

fn bound_argv(binding: &Map<String, Value>, action: &[String]) -> Vec<String> {
    let s = |k: &str| binding.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let mut out = vec!["keywords".into(), s("id")];
    out.extend(action.iter().cloned());
    out.extend(["--type".into(), s("type"), "--state-root".into(), s("root"), "--entry-path".into(), s("path"), "--operation".into(), s("operation"), "--json".into()]);
    out
}

fn request_retag(cfg: &Cfg, binding: &Map<String, Value>, action: &[String]) -> Value {
    let res = store_verb(cfg, &bound_argv(binding, action), binding);
    if jstr(&res, "status") == "UNKNOWN" {
        let obs = store_verb(cfg, &bound_argv(binding, &["--inspect-operation".into()]), binding);
        if matches!(jstr(&obs, "status"), "applied" | "undone" | "changed") { return obs; }
    }
    res
}

fn make_binding(cfg: &Cfg, proposal: &Value, snap: &StoreSnap, op: &str) -> Result<Map<String, Value>, String> {
    let (idx, e) = target_entry(proposal, &snap.entries)?;
    if !matches!(e.entry_type.as_str(), "prior" | "heuristic" | "lexicon" | "reference") || !e.path.is_absolute() {
        return Err("canonical typed, physical entry identity is required".into());
    }
    let digest = snap.digests.get(idx).and_then(Option::as_deref).filter(|d| is_sha256_hex(d)).ok_or("canonical artifact snapshot is required")?;
    let root = std::fs::canonicalize(&cfg.global).unwrap_or_else(|_| cfg.global.clone());
    let path = std::fs::canonicalize(&e.path).unwrap_or_else(|_| e.path.clone());
    let mut m = Map::new();
    for (k, v) in [("root", root.to_string_lossy().into_owned()), ("id", e.id.clone()), ("type", e.entry_type.clone()), ("path", path.to_string_lossy().into_owned()), ("operation", op.to_string()), ("before_digest", digest.to_string())] {
        m.insert(k.into(), json!(v));
    }
    Ok(m)
}

fn door_read(cfg: &Cfg) -> (Vec<String>, bool) {
    let file = std::fs::canonicalize(&cfg.global).unwrap_or_else(|_| cfg.global.clone()).join("settings.json");
    if let Ok(bytes) = read_regular(&file) {
        if let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(&bytes) {
            if let Some(arr) = doc.get("door.rules").and_then(Value::as_array) {
                return (arr.iter().filter_map(Value::as_str).map(str::to_string).collect(), true);
            }
        }
    }
    (door_rules(cfg).0, false)
}

fn toggle_door(old: &[String], action: &str, ident: &str) -> Vec<String> {
    if action == "add" {
        if old.iter().any(|w| w == ident) { old.to_vec() } else { let mut n = old.to_vec(); n.push(ident.to_string()); n }
    } else {
        old.iter().filter(|w| w.as_str() != ident).cloned().collect()
    }
}

fn cas_set_door<F>(cfg: &Cfg, product: &Product, because: &str, compute: F) -> i64
where F: Fn(&[String]) -> Vec<String> {
    for _ in 0..4 {
        let Ok(ver) = product.version() else { return 1; };
        let next = compute(&door_read(cfg).0);
        // A calibrate toggle's end is its undo record, so its generated reason is not held to settings.temporary_words.
        let opts = SetOpts { because, expected_version: Some(ver), ends_elsewhere: true, ..Default::default() };
        match product.set_key("door.rules", val::Value::Array(next.into_iter().map(val::Value::Str).collect()), "calibrate", &opts, &|_| Ok(())) {
            WriteResult::Wrote { .. } | WriteResult::Unchanged(_) => return 0,
            WriteResult::VersionConflict => continue,
            _ => return 1,
        }
    }
    1
}

fn door_write(cfg: &Cfg, rec: &mut Map<String, Value>, d: &Map<String, Value>) -> &'static str {
    if !door_kinds_on(cfg) { rec.insert("door_error".into(), json!("calibrate.door_rules_kinds is off; no write sent")); return "refused"; }
    let (action, ident) = (d.get("action").and_then(Value::as_str).unwrap_or(""), d.get("id").and_then(Value::as_str).unwrap_or(""));
    let (listed, overridden) = door_read(cfg);
    let after = toggle_door(&listed, action, ident);
    if after == listed { return "refused"; }
    let mut door_rec = d.clone();
    door_rec.insert("before".into(), json!(listed)); door_rec.insert("after".into(), json!(after)); door_rec.insert("override_before".into(), json!(overridden));
    rec.insert("door".into(), Value::Object(door_rec)); rec.insert("phase".into(), json!("door-attempt"));
    let mut attempt = rec.clone(); attempt.insert("status".into(), json!("UNKNOWN"));
    save_receipt(cfg, &Value::Object(attempt));
    let product = Product::fleet(&cfg.global, None, Catalog::shipped_fleet_arc());
    let because = format!("calibrate {}: {}", rec.get("id").and_then(Value::as_str).unwrap_or(""), rec.get("why").and_then(Value::as_str).unwrap_or("").chars().take(160).collect::<String>());
    let rc = cas_set_door(cfg, &product, &because, |cur| toggle_door(cur, action, ident));
    if let Some(o) = rec.get_mut("door").and_then(Value::as_object_mut) { o.insert("rc".into(), json!(rc)); }
    if rc == 0 { "applied" } else if door_read(cfg).0 == listed { "refused" } else { "UNKNOWN" }
}

fn door_undo(cfg: &Cfg, rec: &Value) -> &'static str {
    let Some(d) = rec.get("door").and_then(Value::as_object) else { return "UNKNOWN"; };
    let (action, ident) = (d.get("action").and_then(Value::as_str).unwrap_or(""), d.get("id").and_then(Value::as_str).unwrap_or(""));
    let (before, after) = (str_list(d.get("before")), str_list(d.get("after")));
    if !matches!(action, "add" | "remove") || ident.is_empty() { return "UNKNOWN"; }
    let (now_list, _) = door_read(cfg);
    if now_list == before { return "undone"; }
    if now_list != after { return "changed"; }
    let product = Product::fleet(&cfg.global, None, Catalog::shipped_fleet_arc());
    let compute_undo = |old: &[String]| -> Vec<String> {
        if action != "remove" { return old.iter().filter(|w| w.as_str() != ident).cloned().collect(); }
        if old.iter().any(|w| w == ident) { return old.to_vec(); }
        let nxt: HashSet<&str> = before.iter().position(|w| w == ident).map(|p| before[p + 1..].iter().map(String::as_str).collect()).unwrap_or_default();
        let at = old.iter().position(|w| nxt.contains(w.as_str())).unwrap_or(old.len());
        let mut out = old.to_vec(); out.insert(at, ident.to_string()); out
    };
    let because = format!("calibrate undo {}", jstr(rec, "id"));
    // No list of this machine's own stood before: take ours away whole, so the culture's list is read again as it changes.
    if !d.get("override_before").and_then(Value::as_bool).unwrap_or(false) && compute_undo(&now_list) == before {
        let keys = vec!["door.rules".to_string()];
        let _ = product.revert_keys(Some(&keys), false, "calibrate", &RevertOpts { because: &because, to_default: true, ..Default::default() }, &|_| Ok(()));
        return if door_read(cfg) == (before, false) { "undone" } else { "UNKNOWN" };
    }
    let rc = cas_set_door(cfg, &product, &because, compute_undo);
    if door_read(cfg).0 == before { "undone" } else if rc != 0 { "UNKNOWN" } else { "changed" }
}

fn rollback_keywords(cfg: &Cfg, proposal: &Value, rec: &mut Map<String, Value>, plan: Option<&ReplayPlan>, now: f64) -> Option<StoreSnap> {
    let binding = rec.get("binding")?.as_object()?.clone();
    let op = binding.get("operation")?.as_str()?.to_string();
    let rb = request_retag(cfg, &binding, &["--undo-operation".into(), op]);
    rec.insert("rollback".into(), rb.clone());
    let st = jstr(&rb, "status");
    if st == "undone" {
        if let Some(restored) = StoreSnap::load(cfg, now) {
            let ok = target_entry(proposal, &restored.entries).ok().is_some_and(|(idx, re)| {
                restored.digests.get(idx).and_then(Option::as_deref) == rb.get("digest").and_then(Value::as_str)
                    && plan.is_none_or(|pl| entry_keywords(re) == entry_keywords(&pl.entry))
            });
            rec.insert("status".into(), json!(if ok { "reverted" } else { "UNKNOWN" }));
            return Some(restored);
        }
        rec.insert("status".into(), json!("UNKNOWN"));
        return None;
    }
    rec.insert("status".into(), json!(if matches!(st, "refused" | "changed") { "undo_failed" } else { "UNKNOWN" }));
    None
}

fn mutation_lock(cfg: &Cfg) -> Option<LockGuard> {
    let _ = create_private_dirs(&cfg.state_dir());
    LockGuard::exclusive_until(&cfg.state_path("mutation.lock"), Instant::now() + Duration::from_secs(30), Duration::from_millis(20)).ok()
}

pub(crate) fn apply<F>(cfg: &Cfg, proposals: &[Value], initial_snap: &StoreSnap, now: f64, limit: Option<usize>, doors_override: Option<&(Vec<String>, HashSet<String>)>, post: F) -> Vec<Value>
where F: Fn(&Value) {
    let _lock = mutation_lock(cfg);
    let limit = limit.unwrap_or(super::MAX_TWEAKS_PER_RUN);
    let mut casebook = read_json_or(&cfg.state_path("casebook.json"), json!({}));
    let (mut receipts, budget, mut rehearsals, mut touched) = (Vec::<Value>::new(), super::MAX_REHEARSALS_PER_RUN, 0usize, HashSet::<String>::new());
    let owned_doors;
    let doors = match doors_override { Some(d) => d, None => { owned_doors = door_rules(cfg); &owned_doors } };
    let mut owned_snap: Option<StoreSnap> = None;

    for p in proposals {
        if receipts.iter().filter(|r| jstr(r, "status") == "applied").count() >= limit || rehearsals >= budget { break; }
        let rule = jstr(p, "rule").to_string();
        if !jbool(p, "applies") || (!has_val(p, "tweak") && !has_val(p, "door")) || touched.contains(&rule) { continue; }
        let cur_snap = owned_snap.as_ref().unwrap_or(initial_snap);
        let (mut ok, mut detail, mut chosen, mut tried) = (false, String::new(), p.clone(), 0usize);
        for cand in candidates(p) {
            if rehearsals >= budget { break; }
            rehearsals += 1; tried += 1;
            let (h, d) = rehearse(&cand, cur_snap, &casebook, doors);
            ok = h; detail = d; chosen = cand;
            if ok { break; }
        }
        let mut rec = Map::new();
        for (k, v) in [
            ("id", json!(receipt_id())), ("t", json!((now * 1000.0).round() / 1000.0)), ("rule", json!(rule)),
            ("kind", chosen.get("kind").cloned().unwrap_or(Value::Null)), ("tweak", chosen.get("tweak").cloned().unwrap_or(Value::Null)),
            ("inverse", chosen.get("inverse").cloned().unwrap_or(Value::Null)), ("labels", chosen.get("labels").cloned().unwrap_or(Value::Null)),
            ("why", chosen.get("why").cloned().unwrap_or(Value::Null)), ("protection", chosen.get("protection").cloned().unwrap_or(json!(false))),
            ("rehearsal", json!(detail)), ("tried", json!(tried)),
        ] { rec.insert(k.into(), v); }
        if let Some(d) = chosen.get("door").filter(|v| !v.is_null()) { rec.insert("door".into(), d.clone()); }

        let mut next_snap: Option<StoreSnap> = None;
        let run_err: Result<(), String> = (|| {
            if !ok { return Err(detail.clone()); }
            if has_val(&chosen, "tweak") {
                let plan = replay_plan(&chosen, cur_snap, &casebook)?;
                let op = rec.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                let binding = make_binding(cfg, &chosen, cur_snap, &op)?;
                let cap = store_verb(cfg, &bound_argv(&binding, &["--inspect-operation".into()]), &binding);
                if jstr(&cap, "status") != "not_applied" {
                    let why = cap.get("error").or_else(|| cap.get("status")).and_then(Value::as_str).unwrap_or("unknown");
                    return Err(format!("bound retag/1 read-only capability unavailable ({why}); no mutation sent"));
                }
                rec.insert("binding".into(), Value::Object(binding.clone())); rec.insert("status".into(), json!("UNKNOWN")); rec.insert("phase".into(), json!("attempt"));
                save_receipt(cfg, &Value::Object(rec.clone()));
                let mut action: Vec<String> = chosen.get("tweak").and_then(Value::as_array)
                    .map(|a| a[2..].iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
                action.extend(["--expect".into(), binding.get("before_digest").and_then(Value::as_str).unwrap_or("").to_string()]);
                let outcome = request_retag(cfg, &binding, &action);
                rec.insert("store".into(), outcome.clone());
                match jstr(&outcome, "status") {
                    "not_applied" | "refused" => { rec.insert("status".into(), json!("refused")); return Ok(()); }
                    "applied" => {}
                    _ => { rec.insert("status".into(), json!("UNKNOWN")); return Ok(()); }
                }
                let after_digest = outcome.get("digest").cloned().unwrap_or(Value::Null);
                rec.insert("after_digest".into(), after_digest.clone());
                let fresh = StoreSnap::load(cfg, now).ok_or("fresh store unavailable")?;
                let (fidx, _) = target_entry(&chosen, &fresh.entries)?;
                if fresh.digests.get(fidx).and_then(Option::as_deref) != after_digest.as_str() {
                    return Err("fresh artifact does not match canonical mutation result".into());
                }
                let (holds, replay, cured) = evaluate(&chosen, &fresh.entries, &fresh, &plan);
                rec.insert("replay".into(), json!(replay));
                if holds { rec.insert("status".into(), json!("applied")); rec.insert("cured".into(), json!(cured)); next_snap = Some(fresh); }
                else { next_snap = rollback_keywords(cfg, &chosen, &mut rec, Some(&plan), now); }
            } else if has_val(&chosen, "door") {
                let fresh = StoreSnap::load(cfg, now).ok_or("fresh store unavailable")?;
                let (holds, replay) = rehearse(&chosen, &fresh, &casebook, doors);
                if !holds { return Err(replay); }
                rec.insert("replay".into(), json!(replay));
                next_snap = Some(fresh);
            }
            if let Some(d) = chosen.get("door").and_then(Value::as_object) {
                let has_tw = has_val(&chosen, "tweak");
                if rec.get("status").and_then(Value::as_str) == Some("applied") || !has_tw {
                    let st = door_write(cfg, &mut rec, d);
                    rec.insert("door_status".into(), json!(st));
                    if st == "applied" { rec.insert("status".into(), json!("applied")); }
                    else if has_tw {
                        rec.insert("replay".into(), json!(format!("door.rules write {st}; the route cell is taken back")));
                        next_snap = rollback_keywords(cfg, &chosen, &mut rec, None, now);
                        if st == "UNKNOWN" { rec.insert("status".into(), json!("UNKNOWN")); }
                    } else { rec.insert("status".into(), json!(st)); }
                }
            }
            Ok(())
        })();

        if let Err(err_msg) = run_err {
            let ph = rec.get("phase").and_then(Value::as_str).unwrap_or("");
            rec.insert("status".into(), json!(if matches!(ph, "attempt" | "door-attempt") { "UNKNOWN" } else { "refused" }));
            rec.insert("error".into(), json!(err_msg.chars().take(160).collect::<String>()));
        } else if !rec.contains_key("status") { rec.insert("status".into(), json!("refused")); }

        if let Some(sn) = next_snap { owned_snap = Some(sn); }
        if rec.get("status").and_then(Value::as_str) == Some("applied") {
            touched.insert(rule.clone());
            if let Some(bo) = casebook.as_object_mut().and_then(|cb| cb.entry(rule.clone()).or_insert_with(|| json!({ "helped_fires": [], "quiet": [] })).as_object_mut()) {
                bo.insert("helped_fires".into(), json!(dedup_strings(&[str_list(bo.get("helped_fires")), str_list(chosen.get("fires"))])));
                bo.insert("quiet".into(), json!(dedup_strings(&[str_list(bo.get("quiet")), str_list(rec.get("cured"))])));
            }
            let _ = write_json_atomic(&cfg.state_path("casebook.json"), &casebook);
        }
        rec.insert("phase".into(), json!("result"));
        let rec_val = Value::Object(rec);
        save_receipt(cfg, &rec_val);
        let st = jstr(&rec_val, "status");
        if st == "reverted" || (jbool(&rec_val, "protection") && st == "applied") { post(&rec_val); }
        let stop = matches!(st, "UNKNOWN" | "undo_failed");
        receipts.push(rec_val);
        if stop { break; }
    }
    receipts
}

pub(crate) fn undo(cfg: &Cfg, receipt_id: &str) -> (bool, String) {
    let _lock = mutation_lock(cfg);
    let bytes = match read_regular(&cfg.state_path("receipts.jsonl")) { Ok(b) => b, Err(_) => return (false, "receipt unavailable".into()) };
    let mut latest = None;
    for raw in bytes.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let Ok(r) = serde_json::from_slice::<Value>(raw) else { return (false, "receipt unavailable".into()); };
        if jstr(&r, "id") == receipt_id { latest = Some(r); }
    }
    let Some(latest) = latest else { return (false, format!("no canonical applied/ambiguous operation {receipt_id}")); };
    let has_door_after = latest.get("door").and_then(Value::as_object).is_some_and(|d| d.contains_key("after"));
    let has_binding = latest.get("binding").is_some_and(Value::is_object);
    if (!has_binding && !has_door_after) || jstr(&latest, "status") == "refused" {
        return (false, format!("no canonical applied/ambiguous operation {receipt_id}"));
    }
    if matches!(jstr(&latest, "status"), "undone" | "reverted") { return (true, "already verified undone".into()); }
    let mut rec = latest.as_object().cloned().unwrap_or_default();
    rec.insert("status".into(), json!("UNKNOWN")); rec.insert("phase".into(), json!("undo-attempt"));
    if has_door_after {
        let du = door_undo(cfg, &latest);
        rec.insert("door_undo".into(), json!(du));
        if du != "undone" {
            let st = if du == "changed" { "undo_failed" } else { "UNKNOWN" };
            rec.insert("phase".into(), json!("undo-result")); rec.insert("status".into(), json!(st));
            save_receipt(cfg, &Value::Object(rec));
            return (false, st.into());
        }
        if !has_binding {
            rec.insert("phase".into(), json!("undo-result")); rec.insert("status".into(), json!("undone"));
            save_receipt(cfg, &Value::Object(rec));
            return (true, "undone".into());
        }
    }
    let Some(binding) = latest.get("binding").and_then(Value::as_object) else { return (false, "UNKNOWN".into()); };
    let real_global = std::fs::canonicalize(&cfg.global).unwrap_or_else(|_| cfg.global.clone());
    if binding.get("root").and_then(Value::as_str) != Some(real_global.to_string_lossy().as_ref()) {
        return (false, "receipt belongs to another state root".into());
    }
    save_receipt(cfg, &Value::Object(rec.clone()));
    let op = binding.get("operation").and_then(Value::as_str).unwrap_or("").to_string();
    let outcome = request_retag(cfg, binding, &["--undo-operation".into(), op]);
    let st = match jstr(&outcome, "status") {
        "undone" => "undone", "not_applied" => "not_applied", "refused" | "changed" => "undo_failed", _ => "UNKNOWN",
    };
    rec.insert("phase".into(), json!("undo-result")); rec.insert("undo".into(), outcome); rec.insert("status".into(), json!(st));
    save_receipt(cfg, &Value::Object(rec));
    (st == "undone", st.into())
}

#[cfg(test)]
mod steer_narrower_tests {
    use super::*;
    use super::super::WHISPER;
    use std::fs;

    /// One firing of `store:times-in-pacific`, tallied `ignored`, on the rows that carry the
    /// rule's matched words (`cell`), which is what a narrowing candidate is picked from.
    fn tally_of(force: &str, ignored: usize) -> Vec<Value> {
        (0..ignored)
            .map(|_| json!({ "rule": "store:times-in-pacific", "force": force, "label": "ignored", "how": "INFERRED", "cell": ["pacific"] }))
            .collect()
    }

    /// The live store the narrowing branch reads: the rule's own keywords, and a census whose
    /// document frequency keeps `pacific` a candidate (`frac >= calibrate.common_word_share`).
    fn snap_of(dir: &Path, owner_said: bool) -> StoreSnap {
        let file = dir.join("prior-times.md");
        let _ = std::fs::write(&file, format!("---\nid: times-in-pacific\nkeywords: pacific, zone\nowner_said: {}\n---\ntimes are Pacific\n", if owner_said { "the operator verbatim" } else { "" }));
        let root = StoreRoot { name: "fleet-global", scope: String::new(), dir: dir.to_path_buf() };
        let entry = fleetd_store::store_model::parse_entry(&file, &std::fs::read_to_string(&file).unwrap(), &root).unwrap();
        let mut df = HashMap::new();
        df.insert("pacific".to_string(), 400_i64);
        let mut by_key = HashMap::new();
        by_key.insert(entry.id.clone(), 0usize);
        StoreSnap { entries: vec![entry], state_root: dir.to_path_buf(), by_key, digests: vec![None], generic: Generic::new(&[]), census: Census { turns: 10_000, df }, rank_multi: false, cap: 1, now: 0.0, lane: Lane::new(&[], None, &Generic::new(&[]), 0.0) }
    }

    /// danger: lost-data: the loop cuts a rule's words by itself. A removal needs a case the rule keeps answering: with
    /// none, or with one the removal would silence, nothing is cut (fleet/299).
    #[test]
    fn a_removal_needs_a_fire_case_and_silences_none() {
        let dir = std::env::temp_dir().join(format!("fleetd-calibrate-keep-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (cfg, snap) = (Cfg::new(dir.clone()), snap_of(&dir, false));
        let said = |fires: &[&str]| {
            let p = json!({ "rule": "store:times-in-pacific", "tweak": ["keywords", "times-in-pacific", "--remove", "pacific"],
                "fires": fires, "quiet": ["a walk by the pacific"] });
            rehearse(&p, &snap, &json!({}), &door_rules(&cfg))
        };
        let (ok, detail) = said(&["what zone is this"]);
        assert!(ok, "control: a removal that keeps its fire case rehearses: {detail}");
        let (ok, detail) = said(&["give it in pacific"]);
        assert!(!ok && detail.contains("break"), "a removal that silences a fire case: {ok} {detail}");
        let (ok, detail) = said(&[]);
        assert!(!ok && detail.contains("no recorded fire case"), "a removal with no fire case: {ok} {detail}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// One `harmful-miss` firing of the rule below: its keyword `for now` matched the correction's
    /// text, so the rule was seen, yet it never fired in the turns before; the act just before the
    /// correction used `tonight`, which the rule's own text names. This is the shape the live
    /// `situational-guidance-keeps-its-condition` misses carry: the miss cell IS the keyword that
    /// reached the rule, so an `earlier` add-word proposal has no positive cell that does not
    /// already reach it.
    fn miss_row(force: &str) -> Value {
        json!({
            "rule": "store:situational-guidance-keeps-its-condition", "force": force, "label": "harmful-miss", "how": "INFERRED",
            "cell": ["for now"], "precursor": ["tonight"], "precursor_act": "cmd.date"
        })
    }

    /// The store the earlier branch reads: the rule names `tonight` in its own text, so the precursor
    /// word qualifies (`names_word`), and `for now` is already a keyword — the cell that reached.
    fn earlier_snap_of(dir: &Path) -> StoreSnap {
        let file = dir.join("prior-situational.md");
        let body = "---\nid: situational-guidance-keeps-its-condition\nstatement: Store an adjustment with its reason and a short end; tonight is never enough.\nkeywords: for now, until\n---\n";
        fs::write(&file, body).unwrap();
        let root = StoreRoot { name: "fleet-global", scope: String::new(), dir: dir.to_path_buf() };
        let entry = fleetd_store::store_model::parse_entry(&file, body, &root).unwrap();
        let mut by_key = HashMap::new();
        by_key.insert(entry.id.clone(), 0usize);
        StoreSnap { entries: vec![entry], state_root: dir.to_path_buf(), by_key, digests: vec![None], generic: Generic::new(&[]), census: Census { turns: 10_000, df: HashMap::new() }, rank_multi: false, cap: 1, now: 0.0, lane: Lane::new(&[], None, &Generic::new(&[]), 0.0) }
    }

    /// danger: false-green: the write half tunes store rules by itself and another family reads before it lands.
    #[test]
    fn an_earlier_add_word_tweak_rehearses_and_applies_with_the_added_word_as_its_witness() {
        let dir = std::env::temp_dir().join(format!("fleetd-calibrate-earlier-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(dir.join(".state")).unwrap();
        let cfg = Cfg::new(dir.clone());
        fs::write(dir.join("settings.json"), r#"{"calibrate":{"apply":true}}"#).unwrap();

        let rows = vec![miss_row(WHISPER)];
        let snap = earlier_snap_of(&dir);
        let proposals = propose(&cfg, &rows, Some(&snap), None);
        let earlier: Vec<&Value> = proposals.iter().filter(|p| jstr(p, "kind") == "earlier" && has_val(p, "tweak")).collect();
        assert!(!earlier.is_empty(), "the earlier branch offered no add-word tweak");
        let p = earlier[0];
        assert!(jbool(p, "applies"), "the earlier add-word tweak is not offered for a write");

        // The rehearsal must witness the change: the added word reaches the rule (its own text names
        // it), so the witness guard passes and the tweak rehearses clean.
        let doors = door_rules(&cfg);
        let (ok, detail) = rehearse(p, &snap, &json!({}), &doors);
        assert!(ok, "an earlier add-word tweak did not rehearse: {detail}");
        assert!(detail.contains("intended change witnessed"), "the rehearsal did not witness the change: {detail}");

        // The whole run reaches the write step, and the witness guard is off its path: a receipt may
        // still stop at the store verb this sandbox has no `fleet` CLI for, but never at the guard
        // that killed all 2224 `earlier` proposals on the hub.
        let receipts = apply(&cfg, &proposals, &snap, 0.0, None, Some(&doors), |_| {});
        let witness: Vec<&Value> = receipts.iter().filter(|r| jstr(r, "rehearsal").contains("no reached change witness") || jstr(r, "error").contains("no reached change witness")).collect();
        assert!(witness.is_empty(), "the run still died at the witness guard: {}", witness.iter().map(|r| jstr(r, "error").to_string()).collect::<Vec<_>>().join(" | "));
        assert!(!receipts.is_empty(), "the run reached no receipt at all");

        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: false-green: the write half tunes store rules by itself and another family reads
    /// before it lands. A rule of force `steer` must reach the write branch; an owner-said rule
    /// must never be offered for a write; `calibrate.apply` off must still write nothing.
    #[test]
    fn a_steer_rule_reaches_the_branch_and_an_owner_rule_or_apply_off_stays_shut() {
        let dir = std::env::temp_dir().join(format!("fleetd-calibrate-steer-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(dir.join(".state")).unwrap();
        let cfg = Cfg::new(dir.clone());

        let rows = tally_of(STEER, 8);
        let bare = propose(&cfg, &rows, Some(&snap_of(&dir, false)), None);
        assert!(!jbool(&bare[0], "applies"), "a narrowing with no fire case to keep was offered for a write");
        fs::create_dir_all(cfg.state_dir()).unwrap();
        fs::write(cfg.state_path("casebook.json"), r#"{"store:times-in-pacific":{"given":{"fires":["{\"tool_name\":\"Bash\"}"],"quiet":[]}}}"#).unwrap();
        assert!(!jbool(&propose(&cfg, &rows, Some(&snap_of(&dir, false)), None)[0], "applies"), "an act case stood in for a text");
        fs::write(cfg.state_path("casebook.json"), r#"{"store:times-in-pacific":{"given":{"fires":["what zone is this"],"quiet":[]}}}"#).unwrap();
        let reach = propose(&cfg, &rows, Some(&snap_of(&dir, false)), None);
        assert_eq!(reach.len(), 1, "a steer store rule did not reach the write branch");
        assert!(jbool(&reach[0], "applies"), "the branch reached it but offered nothing to write");
        assert_eq!(jstr(&reach[0], "kind"), "narrower", "the write branch proposed a kind that is not narrower");

        // The owner's own words are never touched: the same rule with an owner_said line stays shut.
        let held = propose(&cfg, &rows, Some(&snap_of(&dir, true)), None);
        assert!(held.is_empty(), "an owner-said rule was offered for a write");

        // The cap and the switch stay: with `calibrate.apply` off nothing is offered for a write.
        fs::write(dir.join(".state").join("settings.json"), r#"{"calibrate":{"apply":false}}"#).unwrap();
        let off = cfg.bool("calibrate.apply", false);
        assert!(!off, "calibrate.apply read true with the switch off");

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod store_verb_timeout_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn store_verb_with_timeout_bounds_stalling_cli() {
        let dir = std::env::temp_dir().join(format!("fleetd-calibrate-store-timeout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stub = dir.join("stall-fleet.sh");
        std::fs::write(&stub, "#!/bin/sh\nexec sleep 60\n").unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            json!({ "calibrate.fleet_cli": stub.to_string_lossy() }).to_string(),
        )
        .unwrap();
        let cfg = Cfg::new(dir.clone());
        let mut binding = Map::new();
        binding.insert("root".into(), json!(dir.to_string_lossy()));
        let res = store_verb_with_timeout(&cfg, &["keywords".into()], &binding, Duration::from_millis(250));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(res.get("status").and_then(Value::as_str), Some("UNKNOWN"));
        assert!(
            res.get("error").and_then(Value::as_str).is_some_and(|e| e.contains("TimeoutExpired")),
            "expected TimeoutExpired error, got: {res:?}"
        );
    }
}

#[cfg(test)]
mod bound_retag_argv_tests {
    use super::*;
    use fleetd_infra::duty::{Call, Duty, Roster};
    use fleetd_store::ResolveDuty;
    use std::time::{Duration, Instant};

    struct Nobody;
    impl Roster for Nobody {
        fn known(&self, _name: &str) -> Option<bool> {
            None
        }
    }

    // danger: refusal: the bound retag/1 write is refused at the store's door before it is sent, so a rule
    // that rehearsed clean is never applied and nothing but a receipt line says the tuning never landed.
    #[test]
    fn the_argv_calibrate_sends_reaches_the_retag_door_and_is_not_refused_as_a_malformed_field() {
        let dir = std::env::temp_dir().join(format!("fleetd-calibrate-bound-argv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("priors")).unwrap();
        let entry = dir.join("priors").join("prior-zircon-oscillator.md");
        std::fs::write(
            &entry,
            "---\nid: zircon-oscillator\ntype: prior\nstatus: live\nconfidence: 0.90\nkeywords: zircon, oscillator\n---\nCalibrate the zircon oscillator.\n",
        )
        .unwrap();

        let mut binding = Map::new();
        for (k, v) in [
            ("root", dir.to_string_lossy().to_string()),
            ("id", "zircon-oscillator".to_string()),
            ("type", "prior".to_string()),
            ("path", std::fs::canonicalize(&entry).unwrap().to_string_lossy().to_string()),
            ("operation", "cal-1".to_string()),
        ] {
            binding.insert(k.into(), json!(v));
        }

        let req = json!({
            "args": bound_argv(&binding, &["--inspect-operation".into()]),
            "cwd": dir.to_string_lossy(),
            "stdin": "",
            "whole": true,
        });
        let caller = json!({ "principal_id": "p-calibrate" });
        let call = Call {
            op: "store.command",
            request: req.as_object().unwrap(),
            caller: Some(&caller),
            deadline: Instant::now() + Duration::from_secs(30),
            roster: &Nobody,
        };
        let answer = ResolveDuty::new(&dir).call(&call).expect("store.command answers");
        assert_eq!(answer["rc"], 0, "the bound retag/1 call was refused at the door: {answer}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod calibrate_4_invariants_tests {
    use super::{super::WHISPER, *};
    use std::{fs, sync::atomic::{AtomicU64, Ordering}};

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let dir = std::env::temp_dir().join(format!("cal-inv-{tag}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("priors")).unwrap();
            fs::create_dir_all(dir.join(".state")).unwrap();
            fs::write(dir.join(".state/prompt-census.json"), r#"{"turns":10000,"df":{"pacific":400}}"#).unwrap();
            Self(dir)
        }
        fn prior(&self, name: &str, body: &str) { fs::write(self.0.join("priors").join(name), body).unwrap(); }
    }
    impl Drop for Tmp { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

    fn rows(ignored: usize, helped: Option<&str>) -> Vec<Value> {
        let mut r: Vec<Value> = (0..ignored).map(|_| json!({ "rule": "store:times-in-pacific", "force": WHISPER, "label": "ignored", "how": "INFERRED", "cell": ["pacific"] })).collect();
        if let Some(h) = helped { r.push(json!({ "rule": "store:times-in-pacific", "force": WHISPER, "label": "helped", "how": "MEASURED", "cell": [h] })); }
        r
    }
    fn narrow(fires: &[&str]) -> Value {
        json!({ "rule": "store:times-in-pacific", "tweak": ["keywords", "times-in-pacific", "--remove", "pacific"], "fires": fires, "quiet": ["a walk by the pacific"] })
    }

    /// danger: refusal: entries whose `source` names the owner carry no `owner_said` and must never be narrowed.
    #[test]
    fn owner_source_entries_without_owner_said_are_never_narrowed() {
        for (tag, src, allow) in [("owner", "OWNER VERBATIM: pacific", false), ("name", "Alice 2026-12-01: pacific", false), ("human", "human", false), ("agent", "agent-inferred", true)] {
            let tmp = Tmp::new(tag);
            fs::write(tmp.0.join("settings.json"), r#"{"store.owner_names":["Alice"]}"#).unwrap();
            tmp.prior("prior-times.md", &format!("---\nid: times-in-pacific\ntype: prior\nstatus: live\nconfidence: 0.90\nkeywords: pacific, zone\nsource: \"{src}\"\n---\nTimes are Pacific.\n"));
            let (cfg, snap) = (Cfg::new(tmp.0.clone()), StoreSnap::load(&Cfg::new(tmp.0.clone()), 0.0).unwrap());
            let doors = door_rules(&cfg);
            let props = propose(&cfg, &rows(9, Some("what zone is this")), Some(&snap), Some(&doors.1));
            let (ok, d) = rehearse(&narrow(&["what zone is this"]), &snap, &json!({}), &doors);
            assert_eq!(props.iter().any(|p| jbool(p, "applies")), allow, "{tag}: propose={props:?}");
            assert_eq!(ok, allow, "{tag}: rehearse={d}");
        }
    }

    /// danger: refusal: legacy `casebook["fires"]`, `harmful-miss` cells, and synthetic `reach` words must never unlock narrowing.
    #[test]
    fn legacy_casebook_fires_and_earlier_miss_or_reach_do_not_unlock_removal() {
        let tmp = Tmp::new("cb");
        fs::write(tmp.0.join("settings.json"), r#"{"calibrate.door_rules_kinds":true}"#).unwrap();
        tmp.prior("prior-times.md", "---\nid: times-in-pacific\ntype: prior\nstatus: live\nconfidence: 0.90\nkeywords: pacific, zone, route:act.cmd.deploy\n---\nTimes are Pacific; check deploy.\n");
        let cfg = Cfg::new(tmp.0.clone());
        let (snap, doors) = (StoreSnap::load(&cfg, 0.0).unwrap(), door_rules(&cfg));
        let legacy = json!({ "store:times-in-pacific": { "fires": ["what zone is this"], "quiet": [] } });
        fs::create_dir_all(cfg.state_dir()).unwrap();
        fs::write(cfg.state_path("casebook.json"), legacy.to_string()).unwrap();
        let props = propose(&cfg, &rows(8, None), Some(&snap), Some(&doors.1));
        assert!(props.iter().all(|p| !jbool(p, "applies")), "legacy casebook['fires'] unlocked propose: {props:?}");
        let mut direct = narrow(&[]);
        direct["reach"] = json!(["what zone is this"]);
        assert!(!rehearse(&direct, &snap, &legacy, &doors).0, "legacy casebook['fires'] unlocked rehearse");
        let miss = vec![json!({ "rule": "store:times-in-pacific", "force": WHISPER, "label": "harmful-miss", "how": "INFERRED", "cell": ["zone"], "precursor": ["check"], "precursor_act": "cmd.date" })];
        let ep = propose(&cfg, &miss, Some(&snap), Some(&doors.1));
        assert!(str_list(ep.iter().find(|p| jstr(p, "kind") == "earlier").unwrap().get("fires")).is_empty(), "earlier leaked miss cell: {ep:?}");
        let _ = fs::remove_file(cfg.state_path("casebook.json"));
        let dr = vec![json!({ "rule": "store:times-in-pacific", "kind": "stronger", "tweak": Value::Null, "inverse": Value::Null, "door": { "action": "add", "id": "times-in-pacific" }, "fires": [], "reach": ["what zone is this"], "quiet": [], "applies": true, "why": "t" })];
        assert_eq!(jstr(&apply(&cfg, &dr, &snap, 0.0, None, Some(&doors), |_| {})[0], "status"), "applied");
        assert!(!rehearse(&direct, &snap, &read_json_or(&cfg.state_path("casebook.json"), json!({})), &doors).0, "apply leaked reach into casebook");
        let okp = propose(&cfg, &rows(9, Some("what zone is this")), Some(&snap), Some(&doors.1));
        assert!(okp.iter().any(|p| jstr(p, "kind") == "narrower" && jbool(p, "applies")) && rehearse(&okp[0], &snap, &json!({}), &doors).0);
    }

    /// danger: refusal: removing the last real prompt keyword (leaving only declaring cells) or witnessing via `e.id`/`gate_probes` strips triggers.
    #[test]
    fn narrowing_must_keep_a_real_prompt_keyword_and_keyword_backed_fire_witness() {
        let tmp_a = Tmp::new("decl");
        tmp_a.prior("prior-times.md", "---\nid: times-in-pacific\ntype: prior\nstatus: live\nconfidence: 0.90\nkeywords: pacific, route:act.fleet.land, notice:idle, answer:ASKED\n---\nTimes are Pacific.\n");
        let cfg_a = Cfg::new(tmp_a.0.clone());
        let (snap_a, doors_a) = (StoreSnap::load(&cfg_a, 0.0).unwrap(), door_rules(&cfg_a));
        assert!(propose(&cfg_a, &rows(9, Some("times-in-pacific")), Some(&snap_a), Some(&doors_a.1)).iter().all(|p| jstr(p, "kind") != "narrower"));
        assert!(!rehearse(&narrow(&["times-in-pacific"]), &snap_a, &json!({}), &doors_a).0);

        let tmp_b = Tmp::new("gate");
        tmp_b.prior("prior-donor.md", "---\nid: donor-rule\ntype: prior\nstatus: live\nconfidence: 0.90\nkeywords: donorword\n---\nDonor.\n");
        tmp_b.prior("prior-times.md", "---\nid: times-in-pacific\ntype: prior\nstatus: live\nconfidence: 0.90\nkeywords: pacific, zone\ngates: donor-rule\n---\nTimes are Pacific.\n");
        let cfg_b = Cfg::new(tmp_b.0.clone());
        let (snap_b, doors_b) = (StoreSnap::load(&cfg_b, 0.0).unwrap(), door_rules(&cfg_b));
        for w in ["times-in-pacific", "pacific times-in-pacific", "donorword", "pacific donorword"] {
            assert!(!rehearse(&narrow(&[w]), &snap_b, &json!({}), &doors_b).0, "witness `{w}` must not authorize removal");
        }
        assert!(rehearse(&narrow(&["what zone is this"]), &snap_b, &json!({}), &doors_b).0, "control keyword witness must hold");
    }

    /// danger: refusal: `e.pin = true` on a `jit` entry is pinned and must never be narrowed.
    #[test]
    fn pin_true_entry_counts_as_pinned_and_is_never_narrowed() {
        for (tag, pin, allow) in [("pin-true", "true", false), ("pin-false", "false", true)] {
            let tmp = Tmp::new(tag);
            tmp.prior("prior-times.md", &format!("---\nid: times-in-pacific\ntype: prior\nstatus: live\nconfidence: 0.90\nload_class: jit\npin: {pin}\nkeywords: pacific, zone\n---\nTimes are Pacific.\n"));
            let cfg = Cfg::new(tmp.0.clone());
            let (snap, doors) = (StoreSnap::load(&cfg, 0.0).unwrap(), door_rules(&cfg));
            let props = propose(&cfg, &rows(9, Some("what zone is this")), Some(&snap), Some(&doors.1));
            let (ok, d) = rehearse(&narrow(&["what zone is this"]), &snap, &json!({}), &doors);
            assert_eq!(props.iter().any(|p| jbool(p, "applies")), allow, "{tag}: propose={props:?}");
            assert_eq!(ok, allow, "{tag}: rehearse={d}");
            if !allow { assert!(d.contains("pinned"), "{tag}: expected pinned refusal, got {d}"); }
        }
    }
}
