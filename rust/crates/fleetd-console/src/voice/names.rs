//! A spoken name and the agent it is, also where it was heard a little wrong.

/// Strip leading articles and trailing space-separated role words (`"the gpu AI lead"` -> `"gpu AI"`)
/// without altering hyphenated seat names like `"fleet-demogc-expert"`.
pub(crate) fn strip_spoken_seat_qualifiers(raw: &str) -> String {
    let mut s = raw.trim().trim_start_matches('@').trim();
    loop {
        let lower = s.to_ascii_lowercase();
        let mut changed = false;
        for head in ["the ", "our ", "my "] {
            if lower.starts_with(head) && s.len() > head.len() {
                s = s[head.len()..].trim();
                changed = true;
                break;
            }
        }
        if changed {
            continue;
        }
        for tail in [" lead", " seat", " agent"] {
            if lower.ends_with(tail) && s.len() > tail.len() {
                s = s[..s.len() - tail.len()].trim();
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }
    s.to_owned()
}

/// Whether every word of `said` belongs to one of these names, also heard a little wrong: "harbor paint" is not harbor.
pub(crate) fn is_name_of(said: &str, names: &[&str]) -> bool {
    let bare = strip_spoken_seat_qualifiers(said);
    let (key, words) = (compact_alnum(&bare), distinguishing_tokens(&bare));
    names.iter().any(|name| {
        let (own, parts) = (compact_alnum(name), distinguishing_tokens(name));
        levenshtein(&key, &own) * 4 <= own.len() || (!words.is_empty() && words.iter().all(|w| parts.iter().any(|p| token_similarity(w, p) >= 0.62)))
    })
}

/// Match a requested seat name (including speech mishearings like `"arbor neon"` -> `"harbor-neon"`,
/// `"LeadClaud"` -> `"lead-claude-next"`, `"the gpu AI lead"` -> `"gpu-ai-claude"`) strictly
/// against the active routing table seats.
///
/// Rejects nonexistent invented seats like `"fleet-demogc-expert"` (Contract §5) because generic
/// tokens (`fleet`, `expert`, `seat`, `lead`) do not count as distinguishing matches!
pub(crate) fn match_seat_by_sound(requested: &str, valid_seats: &[String]) -> Option<String> {
    match seats_by_sound(requested, valid_seats).as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    }
}

/// The seats that fit the name equally well: one is a match, several are his to choose from.
pub(crate) fn seats_by_sound(requested: &str, valid_seats: &[String]) -> Vec<String> {
    let raw_req = requested.trim().trim_start_matches('@').trim();
    if raw_req.is_empty() || valid_seats.is_empty() {
        return Vec::new();
    }
    // 1. Exact case-insensitive match on raw or qualifier-stripped form.
    if let Some(exact) = valid_seats.iter().find(|s| s.eq_ignore_ascii_case(raw_req)) {
        return vec![exact.clone()];
    }
    let stripped = strip_spoken_seat_qualifiers(raw_req);
    let req = stripped.as_str();
    if req.is_empty() {
        return Vec::new();
    }
    if let Some(exact) = valid_seats.iter().find(|s| s.eq_ignore_ascii_case(req)) {
        return vec![exact.clone()];
    }
    // 2. Compact alphanumeric match (handles "LeadClaud" vs "lead-claude", "lead claude next").
    let req_compact = compact_alnum(req);
    if req_compact.len() < 3 {
        return Vec::new();
    }
    if let Some(hit) = valid_seats.iter().find(|s| compact_alnum(s) == req_compact) {
        return vec![hit.clone()];
    }
    // 3. Distinguishing-token + phonetic/edit-distance scoring.
    let req_tokens = distinguishing_tokens(req);
    if req_tokens.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(f64, &String)> = Vec::new();
    for seat in valid_seats {
        let seat_tokens = distinguishing_tokens(seat);
        if seat_tokens.is_empty() {
            continue;
        }
        let score = sound_match_score(&req_compact, &req_tokens, &compact_alnum(seat), &seat_tokens);
        if score >= 0.72 {
            scored.push((score, seat));
        }
    }
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let best = scored.first().map_or(0.0, |(score, _)| *score);
    scored.into_iter().take_while(|(score, _)| best - score < 0.08).map(|(_, seat)| seat.clone()).collect()
}

pub(crate) fn compact_alnum(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

pub(super) fn distinguishing_tokens(s: &str) -> Vec<String> {
    const GENERIC: &[&str] = &["fleet", "expert", "seat", "lead", "agent", "worker", "platform", "inc"];
    let mut raw: Vec<String> = s
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    // Split camelCase / glued tokens like "LeadClaud" -> ["lead", "claud"].
    if raw.len() == 1 {
        let mut split_camel = Vec::new();
        let mut cur = String::new();
        for ch in s.chars().filter(|c| c.is_ascii_alphanumeric()) {
            if ch.is_uppercase() && !cur.is_empty() {
                split_camel.push(cur.to_ascii_lowercase());
                cur.clear();
            }
            cur.push(ch);
        }
        if !cur.is_empty() {
            split_camel.push(cur.to_ascii_lowercase());
        }
        if split_camel.len() > 1 {
            raw = split_camel;
        }
    }
    raw.into_iter()
        .filter(|t| !GENERIC.contains(&t.as_str()))
        .collect()
}

fn sound_match_score(
    req_compact: &str,
    req_tokens: &[String],
    seat_compact: &str,
    seat_tokens: &[String],
) -> f64 {
    // Every distinguishing token of the request must find a strong match in the seat's distinguishing tokens.
    let mut sum = 0.0;
    for rt in req_tokens {
        let best_tok = seat_tokens
            .iter()
            .map(|st| token_similarity(rt, st))
            .fold(0.0_f64, f64::max);
        if best_tok < 0.62 {
            return 0.0;
        }
        sum += best_tok;
    }
    let avg = sum / (req_tokens.len() as f64);
    // Bonus when compact form is a strong prefix or close edit match (e.g., "leadclaud" vs "leadclaudenext").
    let compact_bonus = if seat_compact.starts_with(req_compact) || req_compact.starts_with(seat_compact) {
        0.10
    } else if phonetic_key(req_compact) == phonetic_key(seat_compact) {
        0.12
    } else {
        0.0
    };
    (avg + compact_bonus).min(1.0)
}

fn token_similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    if a.len() >= 4 && b.len() >= 4 && (b.ends_with(a) || a.ends_with(b) || b.starts_with(a) || a.starts_with(b)) {
        let min_l = a.len().min(b.len()) as f64;
        let max_l = a.len().max(b.len()) as f64;
        return 0.68 + 0.30 * (min_l / max_l);
    }
    let (key, shorter) = (phonetic_key(a), a.len().min(b.len()));
    if key == phonetic_key(b) && (key.len() >= 3 || key.len() == 2 && shorter >= 4) {
        return 0.85;
    }
    // One letter of a short word makes another word: "when" is not Wren, and "one" is not Neon.
    if shorter < 5 {
        return 0.0;
    }
    let dist = levenshtein(a, b);
    let max_l = a.len().max(b.len()).max(1);
    1.0 - (dist as f64 / max_l as f64)
}

/// Simple consonant-skeleton phonetic key for ASR mishearings ("claud" == "claude", "arbor" ~ "harbor").
fn phonetic_key(s: &str) -> String {
    let mut out = String::new();
    let mut prev = '\0';
    for ch in s.chars() {
        let mapped = match ch {
            'c' | 'k' | 'q' => 'k',
            'z' => 's',
            'p' | 'b' => 'b',
            't' | 'd' => 't',
            'g' | 'j' => 'g',
            'v' | 'f' => 'f',
            'a' | 'e' | 'i' | 'o' | 'u' | 'y' | 'h' | 'w' => continue,
            other => other,
        };
        if mapped != prev {
            out.push(mapped);
            prev = mapped;
        }
    }
    out
}

pub(crate) fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::his_words::{classify_pass_policy, PassPolicy};

    #[test]
    fn match_seat_by_sound_matches_mishearings_and_rejects_nonexistent_seats() {
        let table = vec![
            "beta-claude-next".to_owned(),
            "fleet-demolc-expert".to_owned(),
            "fleet-demohd-expert".to_owned(),
            "harbor-neon".to_owned(),
            "project-a-platform-claude".to_owned(),
        ];
        assert_eq!(
            match_seat_by_sound("arbor neon", &table).as_deref(),
            Some("harbor-neon")
        );
        assert_eq!(
            match_seat_by_sound("BetaClaud", &table).as_deref(),
            Some("beta-claude-next")
        );
        // Nonexistent seat names must NEVER match land/seats expert!
        assert_eq!(match_seat_by_sound("fleet-demogc-expert", &table), None);
        assert_eq!(match_seat_by_sound("ghost-404", &table), None);
        // A common word is no name: his order would go out in his name to an agent he did not name.
        let short = ["harbor-neon", "wren-codex"].map(str::to_owned);
        for word in ["when", "one", "new", "anyone", "run", "them"] {
            assert_eq!(match_seat_by_sound(word, &short), None, "{word}");
        }
        assert_eq!(match_seat_by_sound("kodex", &short).as_deref(), Some("wren-codex"));
        let ai_table = vec!["lead-seat".to_owned(), "gpu-ai-claude".to_owned(), "cellar-claude".to_owned()];
        for spoken in ["gpu ai", "gpu-ai", "the gpu AI lead"] {
            assert_eq!(match_seat_by_sound(spoken, &ai_table).as_deref(), Some("gpu-ai-claude"), "{spoken}");
        }
        assert_eq!(classify_pass_policy("Have gpu ai check the build.", &ai_table), PassPolicy::OwnerPass);
        assert_eq!(classify_pass_policy("Have the gpu AI lead check the build.", &ai_table), PassPolicy::OwnerPass);
    }
}
