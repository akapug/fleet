
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

pub(crate) struct Part {
    pub(crate) label: String,
    pub(crate) title: String,
    pub(crate) line: usize,
    pub(crate) cover: Option<String>,
}

/// Read `path`, list its numbered parts, and note which ones are covered by a `task/N`, commit SHA,
/// `dropped` word, or task row citing `basename:line`.
pub(crate) fn audit_plan(path: &Path, rows: &BTreeMap<String, Arc<serde_json::Map<String, Value>>>) -> Result<Vec<String>, String> {
    let bytes = fleetd_infra::fs::read_regular(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let text = String::from_utf8(bytes).map_err(|e| format!("non-UTF-8 {}: {e}", path.display()))?;
    let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let raw = extract_parts(&text);
    let mut parts: Vec<Part> = Vec::with_capacity(raw.len());
    for (label, title, line, body) in raw {
        let cover = inline_cover(&body).or_else(|| row_cover(base, line, &label, rows));
        parts.push(Part { label, title, line, cover });
    }
    let uncovered = parts.iter().filter(|p| p.cover.is_none()).count();
    let mut out = vec![format!(
        "{base}: {} numbered part(s), {} covered, {uncovered} without task or commit",
        parts.len(),
        parts.len() - uncovered
    )];
    for p in &parts {
        match &p.cover {
            Some(c) => out.push(format!("  {} (L{}): {} [{}]", p.label, p.line, p.title, c)),
            None => out.push(format!("  {} (L{}): {} [UNCOVERED]", p.label, p.line, p.title)),
        }
    }
    Ok(out)
}

fn extract_parts(text: &str) -> Vec<(String, String, usize, String)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut found: Vec<(String, String, usize)> = Vec::new();
    let mut in_fence = false;
    for (idx, line) in lines.iter().enumerate() {
        let t = line.trim();
        if t.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some((label, title)) = heading_part(t) {
            found.push((label, title, idx + 1));
        }
    }
    let mut out = Vec::with_capacity(found.len());
    for (i, (label, title, line)) in found.iter().enumerate() {
        let end = found.get(i + 1).map_or(lines.len(), |n| n.2 - 1);
        let body = lines[(*line - 1)..end].join("\n");
        out.push((label.clone(), title.clone(), *line, body));
    }
    out
}

fn heading_part(t: &str) -> Option<(String, String)> {
    let rest = t.strip_prefix('#')?.trim_start_matches('#');
    let rest = rest.strip_prefix(' ')?.trim();
    let rest = rest
        .strip_prefix("Part ")
        .or_else(|| rest.strip_prefix("Piece "))
        .or_else(|| rest.strip_prefix("Slice "))
        .or_else(|| rest.strip_prefix("Step "))
        .unwrap_or(rest);
    let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '.'))?;
    let raw_label = rest[..end].trim_end_matches('.');
    if raw_label.is_empty() || !raw_label.chars().next()?.is_ascii_digit() {
        return None;
    }
    let after = rest[end..].trim_start_matches(['.', ')', ':', '-', ' ']);
    if after.is_empty() {
        return None;
    }
    Some((raw_label.to_string(), after.chars().take(80).collect()))
}

fn inline_cover(body: &str) -> Option<String> {
    if let Some(id) = find_task_id(body) {
        return Some(id);
    }
    if let Some(sha) = find_commit_sha(body) {
        return Some(format!("commit {sha}"));
    }
    let lower = body.to_ascii_lowercase();
    if ["dropped", "withdrawn", "retired", "not built", "deferred"]
        .iter()
        .any(|w| lower.split(|c: char| !c.is_ascii_alphanumeric() && c != ' ').any(|s| s.contains(w)))
    {
        return Some("dropped".into());
    }
    None
}

fn find_task_id(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut pos = 0;
    while let Some(rel) = s[pos..].find("task/") {
        let i = pos + rel;
        let mut end = i + 5;
        while end < b.len() && b[end].is_ascii_digit() {
            end += 1;
        }
        if end > i + 5 {
            return Some(s[i..end].to_string());
        }
        pos = end;
    }
    None
}

fn find_commit_sha(s: &str) -> Option<String> {
    for tok in s.split(|c: char| !c.is_ascii_hexdigit()) {
        if (7..=40).contains(&tok.len()) && tok.bytes().any(|c| c.is_ascii_digit()) && tok.bytes().any(|c| matches!(c, b'a'..=b'f')) {
            return Some(tok.to_string());
        }
    }
    None
}

fn row_cover(base: &str, line: usize, label: &str, rows: &BTreeMap<String, Arc<serde_json::Map<String, Value>>>) -> Option<String> {
    if base.is_empty() {
        return None;
    }
    let exact = format!("{base}:{line}");
    let part_tag = format!("part {label}");
    for (id, row) in rows {
        let blob = serde_json::to_string(row.as_ref()).unwrap_or_default();
        if blob.contains(&exact) || (blob.contains(base) && blob.to_ascii_lowercase().contains(&part_tag)) {
            return Some(id.clone());
        }
    }
    None
}
