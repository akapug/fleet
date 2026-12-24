//! How a task row is named: the one rule for the task ledger (fleetd-tasks) and for whoever cites a row (a chat ack).

pub fn num_id(token: &str) -> Option<u64> {
    let lower = token.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("task/").or_else(|| lower.strip_prefix("task-")).unwrap_or(&lower);
    let digits = rest.strip_prefix('#').unwrap_or(rest);
    (!digits.is_empty() && digits.len() <= 6 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok()).flatten()
}

pub fn own_id(id: &str) -> Option<(&str, u64)> {
    let t = id.trim();
    let at = t.rfind(['/', '#'])?;
    let (prefix, n) = (&t[..at], &t[at + 1..]);
    let prefix_ok = prefix.len() <= 64
        && prefix.starts_with(|c: char| c.is_ascii_alphanumeric())
        && prefix.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    let n_ok = !n.is_empty() && n.len() <= 9 && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit());
    (prefix_ok && n_ok && !prefix.eq_ignore_ascii_case("task")).then(|| (prefix, n.parse().unwrap_or(0)))
}

pub fn normalize_id(token: &str) -> Option<String> {
    if let Some(n) = num_id(token) { return Some(format!("task/{n}")); }
    let lower = token.trim().to_ascii_lowercase();
    let slug = lower.strip_prefix("task/").or_else(|| lower.strip_prefix("task-"))?;
    let ok = (2..=64).contains(&slug.len())
        && slug.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !slug.bytes().all(|b| b.is_ascii_digit());
    ok.then(|| format!("task/{slug}"))
}

/// The id a token names in either record: [`normalize_id`]'s `task/..`, or a routed row's own `prefix/N`.
pub fn row_id(token: &str) -> Option<String> {
    normalize_id(token).or_else(|| own_id(token).map(|(prefix, n)| format!("{prefix}/{n}")))
}
