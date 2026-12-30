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

pub const SECOND_TRY: &str = "-b";

/// `helper-SEAT-task-N` of a second try's `helper-SEAT-task-N-b`, so that both are lanes of row N; any other name as it is.
pub fn first_try(name: &str) -> &str {
    name.strip_suffix(SECOND_TRY).filter(|first| first.ends_with(|c: char| c.is_ascii_digit())).unwrap_or(name)
}

/// The id a token names in either record: [`normalize_id`]'s `task/..`, or a routed row's own `prefix/N`.
pub fn row_id(token: &str) -> Option<String> {
    normalize_id(token).or_else(|| own_id(token).map(|(prefix, n)| format!("{prefix}/{n}")))
}

pub fn extract_task_ids(text: &str, allow_bare: bool) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut ids = Vec::new();
    let mut push = |n: u64| {
        if n > 0 {
            let id = format!("task/{n}");
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    };
    let mut i = 0;
    while i < bytes.len() {
        let prev_alnum = i > 0 && bytes[i - 1].is_ascii_alphanumeric();
        if !prev_alnum && lower[i..].starts_with("task") {
            let sep = usize::from(matches!(bytes.get(i + 4), Some(b'-' | b'/' | b'_')));
            let rest = &lower[i + 4 + sep..];
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            let next_alnum = rest.as_bytes().get(digits).is_some_and(u8::is_ascii_alphanumeric);
            if (1..=9).contains(&digits) && !next_alnum {
                if let Ok(n) = rest[..digits].parse::<u64>() {
                    push(n);
                    i += 4 + sep + digits;
                    continue;
                }
            }
        }
        if !prev_alnum && bytes[i] == b't' {
            let sep = usize::from(matches!(bytes.get(i + 1), Some(b'-' | b'_')));
            let rest = &lower[i + 1 + sep..];
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            let next_alnum = rest.as_bytes().get(digits).is_some_and(u8::is_ascii_alphanumeric);
            if (4..=6).contains(&digits) && !next_alnum && rest.as_bytes().first() != Some(&b'0') {
                if let Ok(n) = rest[..digits].parse::<u64>() {
                    push(n);
                    i += 1 + sep + digits;
                    continue;
                }
            }
        }
        if allow_bare && !prev_alnum && bytes[i].is_ascii_digit() {
            let digits = lower[i..].bytes().take_while(u8::is_ascii_digit).count();
            let next_alnum = bytes.get(i + digits).is_some_and(u8::is_ascii_alphanumeric);
            if (5..=6).contains(&digits) && !next_alnum && bytes[i] != b'0' {
                if let Ok(n) = lower[i..i + digits].parse::<u64>() {
                    push(n);
                }
            }
            i += digits;
            continue;
        }
        i += lower[i..].chars().next().map_or(1, char::len_utf8);
    }
    ids
}

/// Every task row id (`task/N`) a lane name cites, in appearance order without duplicates (strips optional `lane/` prefix).
pub fn lane_task_ids(lane: &str) -> Vec<String> {
    let tail = lane.strip_prefix("lane/").unwrap_or(lane);
    extract_task_ids(tail, true)
}

/// Every explicit task row id (`task/N`) named in prose/brief/cmdline text (`task/N`, `task-N`, `task_N`, `taskN`,
/// `tNNNN..tNNNNNN`, `t-NNNNN`, `t_NNNNN`), excluding bare numbers so ports, PIDs, dates, and SHAs never collide.
pub fn explicit_task_ids(text: &str) -> Vec<String> {
    extract_task_ids(text, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_task_ids_preserves_shorthand_and_rejects_false_positives() {
        assert_eq!(lane_task_ids("t24771-something"), vec!["task/24771"]);
        assert_eq!(lane_task_ids("lane/t24771"), vec!["task/24771"]);
        assert_eq!(lane_task_ids("fix-t-24771-and-t_24772"), vec!["task/24771", "task/24772"]);
        assert_eq!(lane_task_ids("task24771 task-24772 task/24773 task_24774"), vec!["task/24771", "task/24772", "task/24773", "task/24774"]);
        assert_eq!(lane_task_ids("neon-24583-helper-1224"), vec!["task/24583"]);
        assert_eq!(explicit_task_ids("Work t24771 and task/24772; port 54321 date 1224 sha deadbeef"), vec!["task/24771", "task/24772"]);
        assert!(lane_task_ids("t24771a-t01234-t12-t123-git24771-1224-23231173-01234-task-0").is_empty());
        assert!(explicit_task_ids("multitask-12 task-12abc v24583 deadbeef24771").is_empty());
    }
}
