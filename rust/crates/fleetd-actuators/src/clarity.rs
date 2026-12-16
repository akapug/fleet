//! `clarity`: 12 deterministic STE / Fleetese clarity rules, register tables,
//! balanced backtick/quote verbatim exemptions, curated lexicon support, and write-time hook.

use crate::{arg_val, CommandResult, Duty14Context};
use fleetd_infra::fs::read_regular;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

pub const CLARITY_BLOCK_RC: i32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Register {
    Owner,
    External,
    Internal,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuleInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
}

pub const RULES: &[RuleInfo] = &[
    RuleInfo {
        id: "R01",
        name: "no_passive_voice",
        description: "Avoid passive voice ('is/was/were/been/be <participle>'); name the actor.",
    },
    RuleInfo {
        id: "R02",
        name: "no_hedging",
        description: "Avoid hedging words ('maybe', 'perhaps', 'possibly', 'might', 'probably').",
    },
    RuleInfo {
        id: "R03",
        name: "no_fleetese_jargon",
        description: "Translate internal Fleetese jargon in owner/external registers.",
    },
    RuleInfo {
        id: "R04",
        name: "sentence_length",
        description: "Keep sentences at or under 25 words.",
    },
    RuleInfo {
        id: "R05",
        name: "no_nominalization",
        description: "Replace heavy nominalizations ('implementation of', 'utilization of') with verbs.",
    },
    RuleInfo {
        id: "R06",
        name: "no_filler_phrases",
        description: "Cut filler phrases ('in order to', 'due to the fact that', 'at this point in time').",
    },
    RuleInfo {
        id: "R07",
        name: "no_weasel_quantifiers",
        description: "Replace vague quantifiers ('various', 'several', 'numerous', 'significant') with counts.",
    },
    RuleInfo {
        id: "R08",
        name: "no_future_will_for_facts",
        description: "Use present tense for system behavior instead of 'will return/fail/create/write'.",
    },
    RuleInfo {
        id: "R09",
        name: "no_double_negative",
        description: "Avoid double negatives ('not uncommon', 'not unlikely', 'not impossible', 'not without').",
    },
    RuleInfo {
        id: "R10",
        name: "no_ambiguous_pronoun_start",
        description: "Do not start a sentence with a bare 'This is', 'It is', 'That is', or 'They are'.",
    },
    RuleInfo {
        id: "R11",
        name: "no_marketing_superlatives",
        description: "Avoid hype words ('seamlessly', 'effortlessly', 'blazingly', 'revolutionary', 'world-class').",
    },
    RuleInfo {
        id: "R12",
        name: "curated_lexicon_ban",
        description: "Enforce banned-to-preferred terms from the curated lexicon.",
    },
];

/// Fleetese -> plain English register table (active in Owner & External registers).
pub const FLEETESE_REGISTER: &[(&str, &str)] = &[
    ("seat", "agent session"),
    ("meld", "design discussion"),
    ("bead", "tracked task"),
    ("cone", "owned file set"),
    ("tooth", "failing test"),
    ("fold", "session summary"),
    ("herdr", "terminal multiplexer"),
    ("lane", "work branch"),
    ("ratchet", "enforced limit"),
    ("credhome", "credential directory"),
];

const HEDGING_WORDS: &[&str] = &[
    "maybe", "perhaps", "might", "possibly", "arguably", "somewhat", "probably",
];

const HEDGING_PHRASES: &[&str] = &["sort of", "kind of"];

const PASSIVE_AUX: &[&str] = &["is", "are", "was", "were", "be", "been", "being"];

const PASSIVE_PARTICIPLES: &[&str] = &[
    "created",
    "deleted",
    "updated",
    "written",
    "read",
    "executed",
    "handled",
    "processed",
    "sent",
    "stored",
    "checked",
    "verified",
    "blocked",
    "rejected",
    "allowed",
    "logged",
    "computed",
    "built",
    "merged",
    "deployed",
    "triggered",
    "recorded",
    "removed",
    "saved",
    "opened",
    "closed",
    "locked",
    "unlocked",
    "parsed",
    "loaded",
    "found",
    "dropped",
    "fixed",
];

const NOMINALIZATIONS: &[(&str, &str)] = &[
    ("implementation of", "implementing"),
    ("utilization of", "using"),
    ("facilitation of", "helping"),
    ("optimization of", "optimizing"),
    ("configuration of", "configuring"),
    ("verification of", "verifying"),
    ("execution of", "running"),
];

const FILLER_PHRASES: &[(&str, &str)] = &[
    ("in order to", "to"),
    ("due to the fact that", "because"),
    ("at this point in time", "now"),
    ("for the purpose of", "for"),
    ("it should be noted that", ""),
    ("as a matter of fact", ""),
    ("in the event that", "if"),
];

const WEASEL_WORDS: &[&str] = &[
    "various",
    "several",
    "numerous",
    "many",
    "significant",
    "substantial",
];

const WEASEL_PHRASES: &[&str] = &["a lot of", "a number of"];

const FUTURE_FACT_PHRASES: &[(&str, &str)] = &[
    ("will return", "returns"),
    ("will fail", "fails"),
    ("will create", "creates"),
    ("will write", "writes"),
    ("will read", "reads"),
    ("will refuse", "refuses"),
    ("will exit", "exits"),
    ("will delete", "deletes"),
];

const DOUBLE_NEGATIVES: &[(&str, &str)] = &[
    ("not uncommon", "common"),
    ("not unlikely", "likely"),
    ("not impossible", "possible"),
    ("not without", "with"),
    ("never fail to", "always"),
    ("not insignificant", "significant"),
];

const AMBIGUOUS_STARTS: &[&str] = &["this is", "it is", "that is", "they are"];

const MARKETING_WORDS: &[&str] = &[
    "seamlessly",
    "effortlessly",
    "blazingly",
    "revolutionary",
    "cutting-edge",
    "next-gen",
    "world-class",
    "supercharged",
    "game-changing",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Finding {
    pub rule_id: String,
    pub rule_name: String,
    pub matched: String,
    pub suggestion: String,
    pub line: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClarityReport {
    pub register: Register,
    pub finding_count: usize,
    pub findings: Vec<Finding>,
}

/// Curated lexicon mapping banned term (lowercase) -> preferred replacement.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CuratedLexicon {
    pub banned: BTreeMap<String, String>,
}

impl CuratedLexicon {
    pub fn builtin() -> Self {
        let mut banned = BTreeMap::new();
        banned.insert("utilize".to_string(), "use".to_string());
        banned.insert("leverage".to_string(), "use".to_string());
        banned.insert("synergy".to_string(), "cooperation".to_string());
        banned.insert("paradigm".to_string(), "model".to_string());
        Self { banned }
    }

    pub fn load_file(path: &Path) -> Result<Self, String> {
        let bytes = read_regular(path)
            .map_err(|e| format!("unreadable curated lexicon ({}): {e}", path.display()))?;
        let raw = String::from_utf8(bytes)
            .map_err(|e| format!("unreadable curated lexicon ({}): {e}", path.display()))?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(format!("curated lexicon is empty: {}", path.display()));
        }
        if trimmed.starts_with('{') {
            let map: BTreeMap<String, String> = serde_json::from_str(trimmed)
                .map_err(|e| format!("invalid JSON curated lexicon ({}): {e}", path.display()))?;
            let normalized = map
                .into_iter()
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                .filter(|(k, _)| !k.is_empty())
                .collect();
            return Ok(Self { banned: normalized });
        }
        let mut banned = BTreeMap::new();
        for (idx, line) in raw.lines().enumerate() {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') {
                continue;
            }
            let Some((lhs, rhs)) = l.split_once("->").or_else(|| l.split_once('=')) else {
                return Err(format!(
                    "malformed lexicon line {} in {}: expected 'banned -> preferred'",
                    idx + 1,
                    path.display()
                ));
            };
            let k = lhs.trim().to_ascii_lowercase();
            if k.is_empty() {
                return Err(format!("empty banned term on line {}", idx + 1));
            }
            banned.insert(k, rhs.trim().to_string());
        }
        Ok(Self { banned })
    }
}

/// Mask balanced fenced code blocks (```...```), inline backticks (`...`), and balanced
/// double-quoted verbatim spans ("...") with spaces while preserving newlines so line numbers
/// remain exact and verbatim content never triggers false positives.
pub fn strip_verbatim_exemptions(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = Vec::with_capacity(len);
    let mut i = 0;

    while i < len {
        // Fenced code block ```...```
        if i + 2 < len && &bytes[i..i + 3] == b"```" {
            if let Some(rel_end) = find_bytes(&bytes[i + 3..], b"```") {
                let end = i + 3 + rel_end + 3;
                mask_preserving_newlines(&bytes[i..end], &mut out);
                i = end;
                continue;
            }
            // Unbalanced fence: emit literally without swallowing rest of doc
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        // Inline backtick `...` (must balance on same line)
        if bytes[i] == b'`' {
            if let Some(rel_end) = find_byte_same_line(&bytes[i + 1..], b'`') {
                let end = i + 1 + rel_end + 1;
                mask_preserving_newlines(&bytes[i..end], &mut out);
                i = end;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        // Balanced double-quoted verbatim span "..." (same line, supports \" escape)
        if bytes[i] == b'"' {
            if let Some(rel_end) = find_unescaped_quote_same_line(&bytes[i + 1..]) {
                let end = i + 1 + rel_end + 1;
                mask_preserving_newlines(&bytes[i..end], &mut out);
                i = end;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }

    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_byte_same_line(haystack: &[u8], target: u8) -> Option<usize> {
    for (idx, &b) in haystack.iter().enumerate() {
        if b == b'\n' {
            return None;
        }
        if b == target {
            return Some(idx);
        }
    }
    None
}

/// The double quote a prose span closes on (prose, not JSON: fleetd-infra owns JSON).
const QUOTE: u8 = b'"';

fn find_unescaped_quote_same_line(haystack: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < haystack.len() {
        match haystack[i] {
            b'\n' => return None,
            b'\\' => i += 2,
            QUOTE => return Some(i),
            _ => i += 1,
        }
    }
    None
}

fn mask_preserving_newlines(slice: &[u8], out: &mut Vec<u8>) {
    for &b in slice {
        if b == b'\n' {
            out.push(b'\n');
        } else {
            out.push(b' ');
        }
    }
}

/// Evaluate all 12 clarity rules against `text`.
pub fn check_text(text: &str, register: Register, lexicon: &CuratedLexicon) -> ClarityReport {
    let masked = strip_verbatim_exemptions(text);
    let mut findings = Vec::new();

    for (line_idx, raw_line) in masked.lines().enumerate() {
        let line_no = line_idx + 1;
        let lower = raw_line.to_ascii_lowercase();
        let words = tokenize_words(&lower);

        // R01: passive voice (aux + participle)
        for pair in words.windows(2) {
            if PASSIVE_AUX.contains(&pair[0].as_str())
                && PASSIVE_PARTICIPLES.contains(&pair[1].as_str())
            {
                findings.push(Finding {
                    rule_id: "R01".to_string(),
                    rule_name: "no_passive_voice".to_string(),
                    matched: format!("{} {}", pair[0], pair[1]),
                    suggestion: "rewrite in active voice with an explicit subject".to_string(),
                    line: line_no,
                });
            }
        }

        // R02: hedging words & phrases
        for w in &words {
            if HEDGING_WORDS.contains(&w.as_str()) {
                findings.push(Finding {
                    rule_id: "R02".to_string(),
                    rule_name: "no_hedging".to_string(),
                    matched: w.clone(),
                    suggestion: "state the fact or condition directly".to_string(),
                    line: line_no,
                });
            }
        }
        for phrase in HEDGING_PHRASES {
            if contains_phrase(&lower, phrase) {
                findings.push(Finding {
                    rule_id: "R02".to_string(),
                    rule_name: "no_hedging".to_string(),
                    matched: (*phrase).to_string(),
                    suggestion: "remove vague qualifier".to_string(),
                    line: line_no,
                });
            }
        }

        // R03: Fleetese jargon (Owner & External registers)
        if matches!(register, Register::Owner | Register::External) {
            for (term, plain) in FLEETESE_REGISTER {
                if words.iter().any(|w| w == term) {
                    findings.push(Finding {
                        rule_id: "R03".to_string(),
                        rule_name: "no_fleetese_jargon".to_string(),
                        matched: (*term).to_string(),
                        suggestion: format!("use '{plain}'"),
                        line: line_no,
                    });
                }
            }
        }

        // R04: sentence length (> 25 words)
        for sentence in split_sentences(raw_line) {
            let sw = tokenize_words(&sentence.to_ascii_lowercase());
            if sw.len() > 25 {
                findings.push(Finding {
                    rule_id: "R04".to_string(),
                    rule_name: "sentence_length".to_string(),
                    matched: format!("{} words", sw.len()),
                    suggestion: "split into shorter sentences (<= 25 words)".to_string(),
                    line: line_no,
                });
            }
            // R10: ambiguous pronoun start
            if sw.len() >= 2 {
                let start = format!("{} {}", sw[0], sw[1]);
                if AMBIGUOUS_STARTS.contains(&start.as_str()) {
                    findings.push(Finding {
                        rule_id: "R10".to_string(),
                        rule_name: "no_ambiguous_pronoun_start".to_string(),
                        matched: start,
                        suggestion: "name the concrete subject at the start of the sentence"
                            .to_string(),
                        line: line_no,
                    });
                }
            }
        }

        // R05: nominalizations
        for (phrase, replacement) in NOMINALIZATIONS {
            if contains_phrase(&lower, phrase) {
                findings.push(Finding {
                    rule_id: "R05".to_string(),
                    rule_name: "no_nominalization".to_string(),
                    matched: (*phrase).to_string(),
                    suggestion: format!("use '{replacement}'"),
                    line: line_no,
                });
            }
        }

        // R06: filler phrases
        for (phrase, replacement) in FILLER_PHRASES {
            if contains_phrase(&lower, phrase) {
                let suggestion = if replacement.is_empty() {
                    "delete filler phrase".to_string()
                } else {
                    format!("use '{replacement}'")
                };
                findings.push(Finding {
                    rule_id: "R06".to_string(),
                    rule_name: "no_filler_phrases".to_string(),
                    matched: (*phrase).to_string(),
                    suggestion,
                    line: line_no,
                });
            }
        }

        // R07: weasel quantifiers
        for w in &words {
            if WEASEL_WORDS.contains(&w.as_str()) {
                findings.push(Finding {
                    rule_id: "R07".to_string(),
                    rule_name: "no_weasel_quantifiers".to_string(),
                    matched: w.clone(),
                    suggestion: "give a concrete number or bound".to_string(),
                    line: line_no,
                });
            }
        }
        for phrase in WEASEL_PHRASES {
            if contains_phrase(&lower, phrase) {
                findings.push(Finding {
                    rule_id: "R07".to_string(),
                    rule_name: "no_weasel_quantifiers".to_string(),
                    matched: (*phrase).to_string(),
                    suggestion: "give a concrete number or bound".to_string(),
                    line: line_no,
                });
            }
        }

        // R08: future 'will' for present technical facts
        for (phrase, replacement) in FUTURE_FACT_PHRASES {
            if contains_phrase(&lower, phrase) {
                findings.push(Finding {
                    rule_id: "R08".to_string(),
                    rule_name: "no_future_will_for_facts".to_string(),
                    matched: (*phrase).to_string(),
                    suggestion: format!("use present tense '{replacement}'"),
                    line: line_no,
                });
            }
        }

        // R09: double negatives
        for (phrase, replacement) in DOUBLE_NEGATIVES {
            if contains_phrase(&lower, phrase) {
                findings.push(Finding {
                    rule_id: "R09".to_string(),
                    rule_name: "no_double_negative".to_string(),
                    matched: (*phrase).to_string(),
                    suggestion: format!("use '{replacement}'"),
                    line: line_no,
                });
            }
        }

        // R11: marketing superlatives
        for w in &words {
            if MARKETING_WORDS.contains(&w.as_str()) {
                findings.push(Finding {
                    rule_id: "R11".to_string(),
                    rule_name: "no_marketing_superlatives".to_string(),
                    matched: w.clone(),
                    suggestion: "remove hype word; state measurable behavior".to_string(),
                    line: line_no,
                });
            }
        }

        // R12: curated lexicon ban
        for (banned, preferred) in &lexicon.banned {
            let matched = if banned.contains(' ') {
                contains_phrase(&lower, banned)
            } else {
                words.iter().any(|w| w == banned)
            };
            if matched {
                findings.push(Finding {
                    rule_id: "R12".to_string(),
                    rule_name: "curated_lexicon_ban".to_string(),
                    matched: banned.clone(),
                    suggestion: format!("use '{preferred}'"),
                    line: line_no,
                });
            }
        }
    }

    ClarityReport {
        register,
        finding_count: findings.len(),
        findings,
    }
}

fn tokenize_words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in line.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '\'' {
            cur.push(ch);
        } else if !cur.is_empty() {
            let cleaned = cur.trim_matches(|c| c == '-' || c == '\'');
            if !cleaned.is_empty() {
                out.push(cleaned.to_string());
            }
            cur.clear();
        }
    }
    if !cur.is_empty() {
        let cleaned = cur.trim_matches(|c| c == '-' || c == '\'');
        if !cleaned.is_empty() {
            out.push(cleaned.to_string());
        }
    }
    out
}

fn split_sentences(line: &str) -> Vec<&str> {
    line.split(['.', '!', '?'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}

fn contains_phrase(haystack: &str, phrase: &str) -> bool {
    let hb = haystack.as_bytes();
    let pb = phrase.as_bytes();
    if pb.is_empty() || hb.len() < pb.len() {
        return false;
    }
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(phrase) {
        let abs = start + pos;
        let end = abs + pb.len();
        let left_ok = abs == 0 || !is_word_byte(hb[abs - 1]);
        let right_ok = end == hb.len() || !is_word_byte(hb[end]);
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// CLI dispatch for `fleet clarity check|rules|skill`.
pub fn dispatch(args: &[&str], ctx: &Duty14Context) -> CommandResult {
    match args.first().copied().unwrap_or("check") {
        "rules" => CommandResult::ok_json(json!({
            "rules": RULES,
            "fleetese_register": FLEETESE_REGISTER
                .iter()
                .map(|(k, v)| json!({"term": k, "plain": v}))
                .collect::<Vec<_>>(),
        })),
        "skill" => CommandResult::ok(
            "Use Simplified Technical English: active voice, present tense for facts, <= 25 words per sentence, no hedging, no Fleetese jargon for the owner.",
        ),
        "check" => {
            let strict = args.contains(&"--strict");
            let register = if args.contains(&"--owner") {
                Register::Owner
            } else if args.contains(&"--external") {
                Register::External
            } else {
                Register::Internal
            };

            let lexicon = match arg_val(args, "--lexicon") {
                Some(path) => match CuratedLexicon::load_file(Path::new(path)) {
                    Ok(lex) => lex,
                    Err(e) => return CommandResult::fail(CLARITY_BLOCK_RC, e),
                },
                None => CuratedLexicon::builtin(),
            };

            let text = if let Some(file_path) = arg_val(args, "--file") {
                let bytes = match read_regular(Path::new(file_path)) {
                    Ok(b) => b,
                    Err(e) => {
                        return CommandResult::fail(CLARITY_BLOCK_RC, format!("read file: {e}"));
                    }
                };
                match String::from_utf8(bytes) {
                    Ok(s) => s,
                    Err(e) => {
                        return CommandResult::fail(CLARITY_BLOCK_RC, format!("read file: {e}"));
                    }
                }
            } else if let Some(inline) = arg_val(args, "--text") {
                inline.to_string()
            } else {
                ctx.stdin.clone()
            };

            // Write-time hook invariant: empty stdin returns rc 2.
            if text.trim().is_empty() {
                return CommandResult::fail(CLARITY_BLOCK_RC, "clarity check received empty input");
            }

            let report = check_text(&text, register, &lexicon);
            let data = serde_json::to_value(&report).unwrap_or(Value::Null);
            if strict && report.finding_count > 0 {
                CommandResult::fail_json(
                    CLARITY_BLOCK_RC,
                    format!("clarity strict check failed with {} finding(s)", report.finding_count),
                    data,
                )
            } else {
                CommandResult::ok_json(data)
            }
        }
        other => CommandResult::fail(2, format!("unknown clarity subcommand: {other}")),
    }
}
