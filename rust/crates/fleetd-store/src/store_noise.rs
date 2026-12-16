//! Gen3 `fleetd/hooks/store/noise.py` + the `keyword_noise`/`corpus_profile` half of
//! `fleetd/hooks/store/resolve.py` and `fleetd/hooks/store/write.py` it measures with, plus the
//! premise attestation chain (`fleetd/hooks/premise/_chain.py`, `fleetd/hooks/premise/_common.py`,
//! `fleetd/hooks/premise/_verify.py`) the corpus floor verifies seals through.
//!
//! `fleet store noise [--all] [--json]` — every keyword that is ONE COMMON WORD, the entries it
//! drags in, and the per-drag cut line. Reads only; never writes.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::settings_ops::SettingsEngine;
use crate::store_cmd_argv::ParsedArgs;
use crate::store_model::{self, Generic, StoreEntry};
use crate::store_obs;
use crate::store_resolve::{self, Census, Lane};
use crate::time;

const HEAD: usize = 15;
const DF_GENERIC: usize = 3;
const STEM_COMMON_FLOOR: usize = 4;
const LONE_COMMON: f64 = 0.04;
const NOISE_COMMON: f64 = 0.01;
const DUP_TAG: &str = "prem:b2b:";
const CORE_KEYS_GEN3: [&str; 11] = [
    "v", "op", "premise_id", "root", "project", "digest", "ts", "source", "attest_by",
    "supersedes", "supersedes_record",
];
const ATTEST_KEYS: [&str; 11] = [
    "attest_payload", "attest_ts", "attest_by", "attest_record", "attest_chain_index",
    "attest_supersedes_record", "attest_anchor", "attest_anchor_turn", "attest_turn",
    "attest_receipt", "attest_supersedes_turn",
];

/// gen3 `pk.slug(s, cap=60)` — the coverage/noise id slug (NOT store_model::slug).
fn pk_slug(s: &str, cap: usize) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            out.push(c.to_ascii_lowercase());
            prev_dash = c == '-';
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    // Python re.sub([^A-Za-z0-9_-] -> "-").strip("-").lower()[:cap]: strip BEFORE cap? No —
    // strip("-") removes edge dashes, THEN [:cap] truncates, which can leave a trailing '-'.
    let stripped = out.trim_matches('-').to_string();
    let cut: String = stripped.chars().take(cap).collect();
    if cut.is_empty() {
        "default".to_string()
    } else {
        cut
    }
}

/// `load.typed_id(e)`: `type:slug` with the dash-continuation repair.
fn typed_id(e: &StoreEntry) -> String {
    let raw = e.id.clone();
    let mut key = pk_slug(&raw, 60);
    if key.ends_with('-') {
        let full = pk_slug(&raw, raw.len());
        let mut n = key.len() + 1;
        let fb: Vec<char> = full.chars().collect();
        while n < fb.len() && fb[n - 1] == '-' {
            n += 1;
        }
        key = fb[..n].iter().collect();
    }
    format!("{}:{}", e.entry_type, key)
}

/// `write._kw_list`: ordered, case-insensitively de-duplicated keyword cells (original case kept).
fn kw_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for cell in raw.split(',') {
        let c = cell.trim();
        if c.is_empty() {
            continue;
        }
        if seen.insert(c.to_lowercase()) {
            out.push(c.to_string());
        }
    }
    out
}

fn weak_shape(w: &str) -> bool {
    w.chars().count() <= 2 || !w.chars().any(|c| c.is_ascii_lowercase())
}

/// `_tokens`: `[a-z0-9][a-z0-9'-]*`-ish — gen3 freetext.dup_tokens with no stoplist is
/// `re.findall(r"[^\W_]+", s.lower())`: runs of word chars minus underscore.
fn tokens(s: &str) -> HashSet<String> {
    let low = s.to_lowercase();
    let mut out = HashSet::new();
    let mut cur = String::new();
    for c in low.chars() {
        // \w minus _ : letters, digits (unicode-aware in Python; ASCII covers the store's prose)
        if c == '_' {
            if !cur.is_empty() {
                out.insert(std::mem::take(&mut cur));
            }
        } else if c.is_alphanumeric() {
            cur.push(c);
        } else if !cur.is_empty() {
            out.insert(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.insert(cur);
    }
    out
}

fn statement_words(e: &StoreEntry) -> HashSet<String> {
    // _statement_words: re.findall(r"[a-z0-9][a-z0-9'-]*", statement.lower())
    let low = e.statement.to_lowercase();
    let mut out = HashSet::new();
    let mut cur = String::new();
    for c in low.chars() {
        if c.is_ascii_alphanumeric() || c == '\'' || c == '-' {
            cur.push(c);
        } else {
            if !cur.is_empty() {
                out.insert(std::mem::take(&mut cur));
            }
        }
    }
    if !cur.is_empty() {
        out.insert(cur);
    }
    // Python pattern requires first char [a-z0-9] — a leading ' or - starts a token only
    // after a valid start; emulate by dropping tokens that start with ' or -.
    out.retain(|t| t.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()));
    out
}

// ---------------------------------------------------------------------------
// premise attestation chain (fleetd/hooks/premise/*)
// ---------------------------------------------------------------------------

fn chain_path(state_root: &Path) -> PathBuf {
    state_root.join(".state").join("attest-chain.jsonl")
}

fn records_from(data: &[u8]) -> Vec<Value> {
    let mut out = Vec::new();
    for line in data.split(|b| *b == b'\n') {
        if line.iter().any(|b| !b.is_ascii_whitespace()) {
            if let Ok(v) = serde_json::from_slice::<Value>(line) {
                out.push(v);
            }
        }
    }
    out
}

fn chain_records(state_root: &Path) -> Vec<Value> {
    // fail-open-allow: gen3's chain read treats an absent or unreadable attest-chain.jsonl
    // as an empty chain (every record then reads unattested), never a store failure.
    match fleetd_infra::fs::read_regular(&chain_path(state_root)) {
        Ok(data) => records_from(&data),
        Err(_) => Vec::new(),
    }
}

fn canon_core(core: &Map<String, Value>) -> String {
    // premise/_chain._canon_core: json.dumps(sort_keys=True, separators=(",",":"),
    // ensure_ascii=False). encode_compact_sorted keeps UTF-8 raw and sorts keys; a
    // serde float edge (exponent spelling) cannot fail serialization of parsed records.
    fleetd_infra::json::encode_compact_sorted(&Value::Object(core.clone()))
        .unwrap_or_default()
}

fn record_hash(core: &Map<String, Value>, prev: &str) -> String {
    fleetd_infra::crypto::blake2b_hex(
        format!("{}{}", canon_core(core), prev).as_bytes(),
        32,
    )
}

/// `premise/_common.canonicalize`: NFC -> `"`->`'` -> collapse whitespace -> strip.
/// NFC has no std port; ASCII text is unaffected (divergence noted for non-ASCII statements).
fn canonicalize(statement: &str) -> String {
    let s = statement.replace('"', "'");
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn digest_payload(statement: &str) -> String {
    format!(
        "{}{}",
        DUP_TAG,
        fleetd_infra::crypto::blake2b_hex(canonicalize(statement).as_bytes(), 32)
    )
}

fn payload_digest(payload: &str) -> &str {
    if let Some(rest) = payload.strip_prefix(DUP_TAG) {
        let end = rest.find(':').unwrap_or(rest.len());
        &rest[..end]
    } else {
        ""
    }
}

fn frontmatter_of(path: &Path) -> Option<HashMap<String, String>> {
    // fail-open-allow: gen3 reads the seal's attest_* claims off the loaded entry dict;
    // an artifact unreadable here is one load_all could not have produced, so "no claims"
    // is gen3's own unattested answer, not a hidden failure.
    let raw = fleetd_infra::fs::read_regular(path).ok()?;
    let raw = String::from_utf8(raw).ok()?;
    let (fm, _) = store_model::parse_frontmatter(&raw);
    Some(fm)
}

/// `_front(e, key)`: the entry field, else its frontmatter file. StoreEntry carries no attest_*
/// fields, so every claim reads the artifact's frontmatter (gen3's fallback arm).
fn front(_e: &StoreEntry, key: &str, fm: &HashMap<String, String>) -> String {
    fm.get(key).cloned().unwrap_or_default()
}

fn root_label(e: &StoreEntry) -> String {
    if !e.source_root.trim().is_empty() {
        e.source_root.clone()
    } else {
        "global".to_string()
    }
}

fn norm_root(r: &str) -> &str {
    match r {
        "" | "global" | "fleet-global" => "global",
        other => other,
    }
}

fn claims_seal(fm: &HashMap<String, String>) -> bool {
    ATTEST_KEYS.iter().any(|k| {
        fm.get(*k)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
    })
}

/// `verify_record(rec_hash, expect, recs)` -> (ok, detail).
fn verify_record(
    rec_hash: &str,
    expect: &HashMap<String, String>,
    recs: &[Value],
) -> (bool, String) {
    for (i, rec) in recs.iter().enumerate() {
        if rec.get("rec_hash").and_then(Value::as_str) != Some(rec_hash) {
            continue;
        }
        let prev = if i > 0 {
            recs[i - 1]
                .get("rec_hash")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        } else {
            String::new()
        };
        let rec_prev = rec.get("prev").and_then(Value::as_str).unwrap_or("");
        if rec_prev != prev {
            return (
                false,
                format!("predecessor linkage broken at index {i}"),
            );
        }
        let mut core = Map::new();
        for k in CORE_KEYS_GEN3 {
            core.insert(
                k.to_string(),
                rec.get(k).cloned().unwrap_or(Value::String(String::new())),
            );
        }
        if record_hash(&core, &prev) != rec_hash {
            return (
                false,
                format!("record does not recompute (tampered) at index {i}"),
            );
        }
        for (k, want) in expect {
            let got = rec.get(k.as_str()).and_then(Value::as_str).unwrap_or("").to_string();
            let (got, want) = if k == "root" {
                (norm_root(&got).to_string(), norm_root(want).to_string())
            } else {
                (got, want.clone())
            };
            if got != want {
                return (
                    false,
                    format!(
                        "record commits {k}={}, not the checked premise's {} — a foreign or stale record, not this proof",
                        store_obs::py_repr_value(rec.get(k.as_str()).unwrap_or(&Value::Null)),
                        store_obs::py_repr_str(&want)
                    ),
                );
            }
        }
        let short: String = rec_hash.chars().take(12).collect();
        let prev_short: String = prev.chars().take(12).collect();
        return (
            true,
            format!(
                "record {} at index {} links to {}",
                short,
                i,
                if prev.is_empty() {
                    "genesis".to_string()
                } else {
                    format!("{prev_short}…")
                }
            ),
        );
    }
    let short: String = rec_hash.chars().take(12).collect();
    (false, format!("no native record {short} in the chain"))
}

/// `_record_expect(e, project)`: the hashed fields a valid record must commit. project=None here
/// (corpus_profile verifies store-wide), matching gen3's `corpus_profile(cand)` call.
fn record_expect(e: &StoreEntry, fm: &HashMap<String, String>) -> HashMap<String, String> {
    let sup = front(e, "attest_supersedes_record", fm);
    let mut m = HashMap::new();
    m.insert("premise_id".into(), e.id.clone());
    m.insert("digest".into(), digest_payload(&e.statement));
    m.insert(
        "op".into(),
        if sup.is_empty() { "create" } else { "supersede" }.to_string(),
    );
    m.insert("root".into(), root_label(e));
    m.insert("project".into(), String::new());
    m.insert("supersedes_record".into(), sup);
    m
}

/// `_attest_verdict(e, project=None, recs)` -> ("verified"|"unverified"|"unattested", why).
fn attest_verdict(
    e: &StoreEntry,
    recs: &[Value],
) -> (String, String) {
    if e.path.as_os_str().is_empty() {
        return ("unverified".into(), "no artifact path to read the seal from".into());
    }
    let fm = match frontmatter_of(&e.path) {
        Some(fm) => fm,
        None => {
            return (
                "unverified".into(),
                "artifact unreadable for verification — OSError".into(),
            )
        }
    };
    let claims: HashMap<&str, String> = ATTEST_KEYS
        .iter()
        .map(|k| (*k, fm.get(*k).cloned().unwrap_or_default().trim().to_string()))
        .collect();
    if !claims.values().any(|v| !v.is_empty()) {
        return ("unattested".into(), String::new());
    }
    let payload = claims["attest_payload"].clone();
    let rec = claims["attest_record"].clone();
    if payload.is_empty() && rec.is_empty() {
        return (
            "unverified".into(),
            "no native record — a legacy turn pointer alone is not verification".into(),
        );
    }
    if payload_digest(&payload) != payload_digest(&digest_payload(&e.statement)) {
        return (
            "unverified".into(),
            "digest MISMATCH — the stored statement no longer hashes to the attested payload".into(),
        );
    }
    if rec.is_empty() {
        return (
            "unverified".into(),
            "no native record hash recorded — a digest match alone is not verification".into(),
        );
    }
    // verify_record cannot raise in this port (every lookup is total), matching the contained
    // gen3 arm's intent.
    let (ok, detail) = verify_record(&rec, &record_expect(e, &fm), recs);
    if ok {
        ("verified".into(), detail)
    } else {
        ("unverified".into(), format!("native chain BROKEN — {detail}"))
    }
}

struct CorpusProfile {
    n: usize,
    cut: usize,
    df: HashMap<String, usize>,
    common: HashSet<String>,
    floor_measured: bool,
}

fn dup_overlap(settings: &SettingsEngine, now: f64) -> f64 {
    settings
        .get("freetext.duplicate_percent", None, now)
        .ok()
        .and_then(|r| r.value.as_f64())
        .unwrap_or(80.0)
        / 100.0
}

/// `_dup_folds`: cluster index per row — a row whose statement token-set Jaccard >= overlap of
/// an EARLIER row joins that row's cluster.
fn dup_folds(entries: &[StoreEntry], overlap: f64) -> Vec<usize> {
    let toks: Vec<HashSet<String>> = entries.iter().map(|e| tokens(&e.statement)).collect();
    let mut tf: HashMap<&str, usize> = HashMap::new();
    for t in &toks {
        for w in t {
            *tf.entry(w.as_str()).or_insert(0) += 1;
        }
    }
    let pct = (overlap * 100.0).round() as i64;
    let mut seen: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut rep: Vec<usize> = (0..entries.len()).collect();
    for (i, t) in toks.iter().enumerate() {
        if t.is_empty() {
            continue;
        }
        // need = ceil(pct * |t| / 100)  (integer ceiling, never float)
        let need = (pct * t.len() as i64 + 99) / 100;
        let mut prefix: Vec<&str> = t.iter().map(|s| s.as_str()).collect();
        prefix.sort_by(|a, b| {
            tf.get(a).copied().unwrap_or(0).cmp(&tf.get(b).copied().unwrap_or(0)).then(a.cmp(b))
        });
        prefix.truncate((t.len() as i64 - need + 1).max(0) as usize);
        let mut cands: BTreeSet<usize> = BTreeSet::new();
        for w in &prefix {
            if let Some(rows) = seen.get(w) {
                cands.extend(rows.iter().copied());
            }
        }
        for j in cands {
            let u = &toks[j];
            let inter = t.intersection(u).count();
            let union = t.union(u).count();
            if union > 0 && inter as f64 / union as f64 >= overlap {
                rep[i] = rep[j];
                break;
            }
        }
        for w in &prefix {
            seen.entry(w).or_default().push(i);
        }
    }
    rep
}

fn floor_profile(
    word_sets: Vec<HashSet<String>>,
    verified: usize,
) -> CorpusProfile {
    let mut df: HashMap<String, usize> = HashMap::new();
    for ws in &word_sets {
        for w in ws {
            *df.entry(w.clone()).or_insert(0) += 1;
        }
    }
    let n = word_sets.len();
    let cut = STEM_COMMON_FLOOR.max(n / 100);
    let common: HashSet<String> = if n == 0 {
        HashSet::new()
    } else {
        df.iter()
            .filter(|(_, c)| **c >= cut)
            .map(|(w, _)| w.clone())
            .collect()
    };
    CorpusProfile {
        n,
        cut,
        df,
        common,
        floor_measured: verified > 0,
    }
}

/// `corpus_profile(cand, overlap)`: the stem-common profile over DISTINCT VERIFIED statements.
fn corpus_profile(cand: &[StoreEntry], state_root: &Path, overlap: f64) -> CorpusProfile {
    let recs = chain_records(state_root);
    let mut verified: Vec<usize> = Vec::new();
    for (i, e) in cand.iter().enumerate() {
        // _claims_seal reads the loaded dict's attest_* fields; StoreEntry does not parse them,
        // so the claim is read from the artifact's frontmatter — the same bytes _attest_meta reads.
        let claims = frontmatter_of(&e.path)
            .map(|fm| claims_seal(&fm))
            .unwrap_or(false);
        if !claims {
            continue;
        }
        if attest_verdict(e, &recs).0 == "verified" {
            verified.push(i);
        }
    }
    let vrows: Vec<StoreEntry> = verified.iter().map(|&i| cand[i].clone()).collect();
    let vrep = dup_folds(&vrows, overlap);
    let mut clusters: HashMap<usize, HashSet<String>> = HashMap::new();
    for (k, &i) in verified.iter().enumerate() {
        clusters
            .entry(vrep[k])
            .or_default()
            .extend(statement_words(&cand[i]));
    }
    floor_profile(clusters.into_values().collect(), verified.len())
}

// ---------------------------------------------------------------------------
// keyword_noise + the report
// ---------------------------------------------------------------------------

fn df_map(cand: &[StoreEntry], generic: &Generic) -> HashMap<String, usize> {
    store_resolve::df_map(cand, generic)
}

struct Flagged {
    keyword: String,
    why: Vec<String>,
    df: usize,
    frac: Option<f64>,
    carriers: Vec<StoreEntry>,
    drags: Vec<StoreEntry>,
    generic: bool,
}

fn keyword_noise(
    state_root: &Path,
    settings: &SettingsEngine,
    project: Option<&str>,
    now: f64,
) -> (usize, usize, usize, Vec<Flagged>, usize, f64, CorpusProfile) {
    // entries = load_all(project=project, include_dormant=False, types=_JIT_TYPES)
    //         = rows in the project's roots, injectable + unexpired + non-dormant + JIT type.
    let roots = store_model::scoped_roots(state_root, &BTreeMap::new(), project);
    let files = store_model::scoped_files(&roots);
    let rows = store_model::rows_of(&roots, &files, false, now);
    let cand: Vec<StoreEntry> = rows
        .iter()
        .filter(|e| {
            store_resolve::JIT_TYPES.contains(&e.entry_type.as_str())
                && matches!(e.status.as_str(), "live" | "provisional")
                && e.load_class != "dormant"
                && !store_model::expired(e, now)
        })
        .cloned()
        .collect();
    let generic = Generic::new(&store_model::host_generic_words(state_root));
    let census = Census::load(state_root);
    let df = df_map(&cand, &generic);
    let corpus = corpus_profile(&cand, state_root, dup_overlap(settings, now));
    let mut carriers: HashMap<String, Vec<StoreEntry>> = HashMap::new();
    for e in &cand {
        let mut words: Vec<String> = store_model::cells(&e.keywords)
            .into_iter()
            .filter(|w| !w.contains(' '))
            .collect();
        if e.entry_type == "lexicon" {
            for t in e.alias_triggers.split(',') {
                let t = t.trim().to_lowercase();
                if !t.is_empty() && !t.contains(' ') {
                    words.push(t);
                }
            }
        }
        for w in words {
            let seen = carriers.entry(w).or_default();
            if !seen
                .iter()
                .any(|x| x.entry_type == e.entry_type && x.id == e.id)
            {
                seen.push(e.clone());
            }
        }
    }
    let rank_multi = store_resolve::rank_multi(state_root);
    let mut flagged: Vec<Flagged> = Vec::new();
    let mut keys: Vec<String> = carriers.keys().cloned().collect();
    keys.sort();
    for w in keys {
        let rows = carriers.get(&w).cloned().unwrap_or_default();
        let types: HashSet<&str> = rows.iter().map(|e| e.entry_type.as_str()).collect();
        let is_generic = types
            .iter()
            .any(|t| generic.of(*t == "heuristic").contains(&w));
        let weak = weak_shape(&w);
        let common = corpus.common.contains(&w);
        let wide = df.get(&w).copied().unwrap_or(0) >= DF_GENERIC;
        let frac = if census.measured() {
            Some(census.frac(&w))
        } else {
            None
        };
        let hot = frac.is_some_and(|f| f >= NOISE_COMMON);
        if !(is_generic || weak || common || wide || hot) {
            continue;
        }
        let mut why = Vec::new();
        if is_generic {
            why.push("a generic word for its type".to_string());
        }
        if weak {
            why.push("a number or a two-letter token".to_string());
        }
        if common {
            why.push(format!(
                "store-corpus-common (statement-df {} of {}, cut {})",
                corpus.df.get(&w).copied().unwrap_or(0),
                corpus.n,
                corpus.cut
            ));
        }
        if wide {
            why.push(format!(
                "carried by {} candidates (the sole-probe bar is {})",
                df.get(&w).copied().unwrap_or(0),
                DF_GENERIC
            ));
        }
        if hot {
            let f = frac.unwrap_or(0.0);
            why.push(format!(
                "reaches {:.1}% of recent turns (the sweep's bar is {:.0}%, the lone-word hold's is {:.0}%)",
                f * 100.0,
                NOISE_COMMON * 100.0,
                LONE_COMMON * 100.0
            ));
        }
        // drag = resolve_prompt(w, entries=rows, df=df, census=census, cap=len(rows))
        let sub = Lane::new(&rows, None, &generic, now);
        let hits = sub.resolve_with_df(&w, &census, rank_multi, rows.len(), &df);
        let drags: Vec<StoreEntry> = hits.iter().map(|(e, _)| (*e).clone()).collect();
        let word_df = df.get(&w).copied().unwrap_or(0);
        flagged.push(Flagged {
            keyword: w,
            why,
            df: word_df,
            frac,
            carriers: rows,
            drags,
            generic: is_generic,
        });
    }
    flagged.sort_by(|a, b| {
        b.drags
            .len()
            .cmp(&a.drags.len())
            .then(b.df.cmp(&a.df))
            .then(a.keyword.cmp(&b.keyword))
    });
    let mut dragged: HashMap<(String, String), StoreEntry> = HashMap::new();
    for r in &flagged {
        for e in &r.drags {
            dragged.insert((e.entry_type.clone(), e.id.clone()), e.clone());
        }
    }
    let exposure = if cand.is_empty() {
        0.0
    } else {
        dragged.len() as f64 / cand.len() as f64
    };
    (
        cand.len(),
        df.len(),
        carriers.len(),
        flagged,
        dragged.len(),
        exposure,
        corpus,
    )
}

/// `noise._noise_cut`.
fn noise_cut(e: &StoreEntry, word: &str, suffix: &str) -> String {
    let tid = typed_id(e);
    let cells = kw_list(&e.keywords);
    let low = word.to_lowercase();
    let alias: Vec<String> = if e.entry_type == "lexicon" {
        e.alias_triggers
            .split(',')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty() && t.to_lowercase() == low)
            .collect()
    } else {
        Vec::new()
    };
    if !alias.is_empty() {
        let shape = if cells.iter().any(|c| c.to_lowercase() == low) {
            "alias-and-keyword"
        } else {
            "alias-only"
        };
        return format!(
            "cut it: {tid} — {shape}: reaches {} through alias_triggers {}; no verb edits alias_triggers today (mint-only), and retire does not admit lexicons; re-mint the lexicon without this alias or keyword",
            store_obs::py_repr_str(word),
            store_obs::py_repr_str(&alias.join(", "))
        );
    }
    if cells.len() > 1 {
        return format!(
            "cut it: fleet store keywords {tid} --remove {}{suffix}",
            crate::store_backup::quote(word)
        );
    }
    if e.entry_type == "lexicon" {
        return format!(
            "cut it: {tid} — its only keyword is {}; `--remove` would leave it with none and retire does not admit lexicons; replace its keywords with specific probes using `store keywords --set`",
            store_obs::py_repr_str(word)
        );
    }
    format!(
        "cut it: fleet store retire {} {tid}{suffix} — its only keyword is {}, and `--remove` would leave it with none, which the writer refuses",
        time::now() as i64,
        store_obs::py_repr_str(word)
    )
}

/// The `keyword_noise` report as a serde Value — entry dicts serialize the way gen3's
/// `json.dumps(report, default=str)` writes them (the fields noise reads plus the entry's own).
fn entry_json(e: &StoreEntry) -> Value {
    json!({
        "id": e.id, "type": e.entry_type, "status": e.status,
        "keywords": e.keywords, "alias_triggers": e.alias_triggers,
        "statement": e.statement, "project": e.project, "scope": e.scope,
        "load_class": e.load_class, "confidence": e.confidence,
        "path": e.path,
    })
}

/// `noise.run(project, every, as_json)` -> (stdout, rc).
pub fn cmd_noise(
    state_root: &Path,
    settings: &SettingsEngine,
    ns: &ParsedArgs,
    project: Option<&str>,
    now: f64,
) -> (String, u8) {
    let every = ns.has("--all");
    let as_json = ns.has("--json");
    let (candidates, probes, keywords, flagged, dragged, exposure, corpus) =
        keyword_noise(state_root, settings, project, now);
    let rc: u8 = if flagged.is_empty() { 0 } else { 1 };
    if as_json {
        let flagged_json: Vec<Value> = flagged
            .iter()
            .map(|r| {
                json!({
                    "keyword": r.keyword,
                    "why": r.why,
                    "df": r.df,
                    "frac": r.frac,
                    "carriers": r.carriers.iter().map(entry_json).collect::<Vec<_>>(),
                    "drags": r.drags.iter().map(entry_json).collect::<Vec<_>>(),
                    "generic": r.generic,
                })
            })
            .collect();
        let report = json!({
            "candidates": candidates,
            "probes": probes,
            "keywords": keywords,
            "flagged": flagged_json,
            "dragged": dragged,
            "exposure": exposure,
            "corpus": {
                "n": corpus.n,
                "cut": corpus.cut,
                "measured": corpus.floor_measured,
            },
        });
        // json.dumps(report, indent=1, ensure_ascii=False, default=str) + "\n" via say()
        return (format!("{}\n", fleetd_infra::pyjson::dumps_value(&report, Some(1), false)), rc);
    }
    let mut out: Vec<String> = vec!["fleet store noise — the entries ONE COMMON WORD drags in".to_string()];
    out.push(format!(
        "  {candidates} candidates, {probes} distinct probes, {keywords} single-word keyword{}",
        if keywords == 1 { "" } else { "s" }
    ));
    if flagged.is_empty() {
        out.push("  no single-word keyword is one common word — clean.".to_string());
        return (format!("{}\n", out.join("\n")), 0);
    }
    out.push(format!(
        "  exposure: {dragged} of {candidates} candidates ({:.1}%) can be fired by ONE common word alone",
        exposure * 100.0
    ));
    let rows: &[Flagged] = if every {
        &flagged
    } else {
        &flagged[..flagged.len().min(HEAD)]
    };
    for r in rows {
        out.push(format!("  {} — {}", r.keyword, r.why.join("; ")));
        if !r.drags.is_empty() {
            let shown: &[StoreEntry] = if every {
                &r.drags
            } else {
                &r.drags[..r.drags.len().min(6)]
            };
            let mut line = String::from("      fires alone: ");
            line.push_str(
                &shown
                    .iter()
                    .map(typed_id)
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            if r.drags.len() > shown.len() {
                let _ = write!(line, " (+{} more)", r.drags.len() - shown.len());
            }
            out.push(line);
        }
        let drag_keys: HashSet<(String, String)> = r
            .drags
            .iter()
            .map(|d| (d.entry_type.clone(), d.id.clone()))
            .collect();
        let spare: Vec<&StoreEntry> = r
            .carriers
            .iter()
            .filter(|e| !drag_keys.contains(&(e.entry_type.clone(), e.id.clone())))
            .collect();
        if !spare.is_empty() {
            out.push(format!(
                "      also carried by {} entr{} that {} another probe",
                spare.len(),
                if spare.len() == 1 { "y" } else { "ies" },
                if spare.len() == 1 { "needs" } else { "need" }
            ));
        }
        // Lifecycle verbs infer cwd when this flag is absent; pin the report's lens even for the
        // global inventory — gen3 spells it `*` (FLEET).
        let suffix = format!(
            " --project {}",
            crate::store_backup::quote(project.unwrap_or("*"))
        );
        let drags: &[StoreEntry] = if every {
            &r.drags
        } else {
            &r.drags[..r.drags.len().min(HEAD)]
        };
        for e in drags {
            out.push(format!("      {}", noise_cut(e, &r.keyword, &suffix)));
        }
        if r.drags.len() > drags.len() {
            let n = r.drags.len() - drags.len();
            out.push(format!(
                "      ... and {n} more drag{} (--all lists every one)",
                if n == 1 { "" } else { "s" }
            ));
        }
    }
    if flagged.len() > rows.len() {
        let n = flagged.len() - rows.len();
        out.push(format!(
            "  ... and {n} more flagged keyword{} (--all lists every row)",
            if n == 1 { "" } else { "s" }
        ));
    }
    (format!("{}\n", out.join("\n")), rc)
}
