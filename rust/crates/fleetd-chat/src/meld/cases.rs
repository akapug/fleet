//! Every function that judges open counts reads directly from disk and fails closed (`Err`) on
//! missing, symlinked, empty, or malformed files — never returning 0 open on unreadable state.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Subdirectory under `global_dir` where meld close writes per-room/epoch JSONL cases files.
pub const CASES_DIR: &str = "meld-cases";

/// Prefix for typed case lines inside meld room rows (`CASE: {...}`).
pub const CASE_PREFIX: &str = "CASE: ";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaseState {
    Open,
    Placed,
    Refused,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardAnswer {
    #[serde(default)]
    pub happened: String,
    #[serde(default)]
    pub cost: String,
    #[serde(default)]
    pub without: String,
    #[serde(default)]
    pub undoable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseLine {
    pub id: String,
    pub insight: String,
    pub part: String,
    #[serde(default)]
    pub owner_point: bool,
    pub state: CaseState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused_why: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard: Option<GuardAnswer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_rev: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_row: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuardVerdict {
    /// Not a guard line (`guard` is `None`).
    NotAGuard,
    /// All three guard questions answered and not a `"never seen"` + `undoable` no-guard note.
    Complete,
    /// Guard is missing one or more of the three required answers (`happened`, `cost`, `without`).
    Incomplete { missing: Vec<&'static str> },
    /// `"never seen"` + `undoable: true`: should not be a guard, must be a note / refused.
    NoGuardNote,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OwnerPointEntry {
    pub id: String,
    pub part: String,
    pub insight: String,
    pub status_display: String,
    pub is_open: bool,
    pub open_reasons: Vec<String>,
    pub no_guard_note: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OpenCaseEntry {
    pub id: String,
    pub part: String,
    pub insight: String,
    pub owner_point: bool,
    pub reasons: Vec<String>,
    pub no_guard_note: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OwnerSummary {
    pub path: String,
    pub project: Option<String>,
    pub room: Option<String>,
    pub epoch: Option<i64>,
    pub plan_rev: Option<String>,
    pub parts: Vec<String>,
    pub owner_points: Vec<OwnerPointEntry>,
    pub open_cases: Vec<OpenCaseEntry>,
    pub open_count: usize,
    pub placed_count: usize,
    pub refused_count: usize,
    pub total_count: usize,
}

impl OwnerSummary {
    /// Short, phone-readable lines for the owner: counts from disk, each owner point beside its
    /// proving test (`placed_at`) or `UNPLACED`/`REFUSED`, and every open case named explicitly.
    pub fn render_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let mut scope = Vec::new();
        if let Some(p) = &self.project {
            scope.push(format!("project={p}"));
        }
        if let Some(r) = &self.room {
            match self.epoch {
                Some(e) => scope.push(format!("room={r}@{e}")),
                None => scope.push(format!("room={r}")),
            }
        }
        let scope_tail = if scope.is_empty() {
            String::new()
        } else {
            format!(" [{}]", scope.join(" "))
        };
        lines.push(format!(
            "PLAN CASES (from {}){}: open={} placed={} refused={} total={}",
            self.path, scope_tail, self.open_count, self.placed_count, self.refused_count, self.total_count
        ));
        if self.owner_points.is_empty() {
            lines.push("Owner points (0): none".to_string());
        } else {
            lines.push(format!("Owner points ({}):", self.owner_points.len()));
            for point in &self.owner_points {
                lines.push(format!(
                    "  - [{}] (part={}) {} -> {}",
                    point.id, point.part, point.insight, point.status_display
                ));
            }
        }
        if self.open_cases.is_empty() {
            lines.push("Open cases (0, read from file): none".to_string());
        } else {
            lines.push(format!("Open cases ({}, read from file):", self.open_cases.len()));
            for open in &self.open_cases {
                let tag = if open.owner_point { ", owner" } else { "" };
                lines.push(format!(
                    "  - [{}] (part={}{}) {}: {}",
                    open.id,
                    open.part,
                    tag,
                    open.insight,
                    open.reasons.join("; ")
                ));
            }
        }
        lines
    }

    pub fn render(&self) -> String {
        self.render_lines().join("\n")
    }

    fn explicit_revision(&self) -> Option<&str> {
        self.plan_rev.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }

    /// Canonical revision identifier for this cases file: explicit `plan_rev` if present, else `e<epoch>`.
    pub fn revision(&self) -> Option<String> {
        self.explicit_revision().map(str::to_owned).or_else(|| self.epoch.map(|e| format!("e{e}")))
    }

    /// Verify that this cases file's revision matches `expected_rev`.
    /// Fails closed when the file declares no revision or when the revision differs.
    pub fn check_revision(&self, expected_rev: &str) -> Result<(), String> {
        let want = expected_rev.trim();
        if want.is_empty() {
            return Err("plan_rev must be non-empty".to_string());
        }
        let Some(actual) = self.revision() else {
            return Err(format!(
                "stale or unversioned plan_rev: assignment expects {want:?}, but cases file {} declares no plan_rev or epoch",
                self.path
            ));
        };
        // Only a revision derived from the epoch has a bare-number alias.
        if actual == want || (self.explicit_revision().is_none() && actual.strip_prefix('e') == Some(want)) {
            return Ok(());
        }
        Err(format!(
            "stale plan_rev: assignment expects {want:?}, but cases file {} is at revision {actual:?}",
            self.path
        ))
    }

    /// Open cases belonging to `part` (exact case-insensitive match, `"*"`, or `"all"`).
    /// Fails closed (`Err`) when `part` does not match any part defined in this cases file.
    pub fn open_for_part(&self, part: &str) -> Result<Vec<&OpenCaseEntry>, String> {
        let want = part.trim();
        if want.is_empty() {
            return Err("part name must be non-empty".to_string());
        }
        // Global cases apply to every part, but don't introduce names alongside concrete parts.
        let mut named = self.parts.iter().filter(|p| !global_part(p)).peekable();
        if self.parts.is_empty() || (named.peek().is_some() && !named.any(|p| p.eq_ignore_ascii_case(want))) {
            return Err(format!(
                "unknown plan part {want:?} in {} (known parts: {})",
                self.path,
                self.parts.join(", ")
            ));
        }
        Ok(self.open_cases.iter().filter(|entry| part_matches(&entry.part, want)).collect())
    }
}

/// Fail closed when `path` is an epoch cases file (`e<epoch>.jsonl`) and a newer epoch file
/// (`e<N>.jsonl` with `N > epoch`) already exists in the same room directory on disk.
pub fn check_not_superseded(path: &Path, summary: &OwnerSummary) -> Result<(), String> {
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return Ok(());
    };
    let Some(file_epoch) = parse_epoch_filename(file_name) else {
        return Ok(());
    };
    if let Some(summary_epoch) = summary.epoch {
        if summary_epoch != file_epoch {
            return Err(format!(
                "cases file {} epoch mismatch: filename says e{file_epoch}, records say e{summary_epoch}",
                path.display()
            ));
        }
    }
    let Some(dir) = path.parent() else {
        return Ok(());
    };
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot check sibling epochs in {}: {e}", dir.display()))?;
    let mut newest: Option<(i64, PathBuf)> = None;
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot read sibling epoch entry in {}: {e}", dir.display()))?;
        let candidate = entry.path();
        let meta = std::fs::symlink_metadata(&candidate)
            .map_err(|e| format!("cannot stat sibling cases file {}: {e}", candidate.display()))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        let Some(name) = candidate.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(epoch) = parse_epoch_filename(name) else {
            continue;
        };
        if epoch > file_epoch && newest.as_ref().is_none_or(|(prev, _)| epoch > *prev) {
            newest = Some((epoch, candidate));
        }
    }
    if let Some((newer, newer_path)) = newest {
        return Err(format!(
            "stale plan epoch: assignment points at e{file_epoch} ({}), but newer epoch e{newer} exists at {}",
            path.display(),
            newer_path.display()
        ));
    }
    Ok(())
}

/// Canonical cases-file path for one room and epoch: `<global_dir>/meld-cases/<slug(room)>/e<epoch>.jsonl`.
pub fn cases_path(global_dir: &Path, room: &str, epoch: i64) -> PathBuf {
    global_dir
        .join(CASES_DIR)
        .join(crate::store::slug(room))
        .join(format!("e{epoch}.jsonl"))
}

/// Newest epoch's cases file for `room` under `<global_dir>/meld-cases/<slug(room)>/`.
/// Fails closed (`Err`) when the room has no readable regular cases file.
pub fn latest_cases_path(global_dir: &Path, room: &str) -> Result<PathBuf, String> {
    let dir_name = crate::store::slug(room);
    if dir_name.is_empty() {
        return Err(format!("invalid room name for cases lookup: {room:?}"));
    }
    let dir = global_dir.join(CASES_DIR).join(&dir_name);
    let entries = std::fs::read_dir(&dir)
        .map_err(|e| format!("no cases directory for room {room} ({}): {e}", dir.display()))?;
    let mut best: Option<(i64, PathBuf)> = None;
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot read cases directory {}: {e}", dir.display()))?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("cannot stat cases file {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(epoch) = parse_epoch_filename(name) else {
            continue;
        };
        if best.as_ref().is_none_or(|(prev, _)| epoch > *prev) {
            best = Some((epoch, path));
        }
    }
    best.map(|(_, p)| p)
        .ok_or_else(|| format!("no cases file found for room {room} in {}", dir.display()))
}

/// Locate all cases files under `<global_dir>/meld-cases/` whose records match `project`,
/// ordered newest epoch first. Fails closed if a candidate file for any room is unreadable/corrupt?
/// Files belonging to other projects are skipped; unreadable files under `meld-cases` fail closed
/// only if we cannot scan the root directory itself, while unreadable matching files fail closed
/// when read by callers.
pub fn find_project_cases(global_dir: &Path, project: &str) -> Result<Vec<PathBuf>, String> {
    let project = project.trim();
    if project.is_empty() {
        return Err("project name must be non-empty".to_string());
    }
    let root = global_dir.join(CASES_DIR);
    if !root.exists() {
        return Ok(Vec::new());
    }
    let room_dirs = std::fs::read_dir(&root)
        .map_err(|e| format!("cannot read cases root {}: {e}", root.display()))?;
    let mut matched: Vec<(i64, PathBuf)> = Vec::new();
    for room_entry in room_dirs {
        let room_entry =
            room_entry.map_err(|e| format!("cannot read cases root {}: {e}", root.display()))?;
        let room_path = room_entry.path();
        let Ok(room_meta) = std::fs::symlink_metadata(&room_path) else {
            continue;
        };
        if room_meta.file_type().is_symlink() || !room_meta.file_type().is_dir() {
            continue;
        }
        let files = std::fs::read_dir(&room_path)
            .map_err(|e| format!("cannot read cases dir {}: {e}", room_path.display()))?;
        for file_entry in files {
            let file_entry = file_entry
                .map_err(|e| format!("cannot read cases dir {}: {e}", room_path.display()))?;
            let path = file_entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(epoch) = parse_epoch_filename(name) else {
                continue;
            };
            let Ok(cases) = parse_cases_file(&path) else {
                continue;
            };
            if cases.iter().any(|c| c.project.as_deref() == Some(project)) {
                matched.push((epoch, path));
            }
        }
    }
    matched.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(matched.into_iter().map(|(_, p)| p).collect())
}

fn parse_epoch_filename(name: &str) -> Option<i64> {
    let digits = name.strip_prefix('e')?.strip_suffix(".jsonl")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<i64>().ok()
}

fn is_answered(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t.starts_with('<') {
        return false;
    }
    let low = t.to_ascii_lowercase();
    !matches!(low.as_str(), "todo" | "tbd" | "n/a" | "na" | "none" | "pending" | "..." | "\u{2026}")
}

fn is_never_seen(s: &str) -> bool {
    let norm: String = s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    matches!(norm.as_str(), "never seen" | "never-seen" | "never_seen")
        || norm.starts_with("never seen ")
        || norm.starts_with("never seen,")
        || norm.starts_with("never seen;")
        || norm.starts_with("never seen(")
        || norm.starts_with("never seen:")
}

fn global_part(part: &str) -> bool {
    part == "*" || part.eq_ignore_ascii_case("all")
}

/// True when a case's `part` applies to `target_part` (exact case-insensitive match, `"*"`, or `"all"`).
pub fn part_matches(case_part: &str, target_part: &str) -> bool {
    let cp = case_part.trim();
    let target = target_part.trim();
    !target.is_empty() && (global_part(cp) || cp.eq_ignore_ascii_case(target))
}

/// Evaluate a case line's guard against the 3-question rule:
/// - `happened` (when it really happened, or `"never seen"`),
/// - `cost` (what it costs honest work),
/// - `without` (what happens without it).
///
/// Also applies the `"never seen"` + `undoable == true` => no-guard-note rule.
pub fn evaluate_guard(case: &CaseLine) -> GuardVerdict {
    let Some(g) = &case.guard else {
        return GuardVerdict::NotAGuard;
    };
    let mut missing = Vec::new();
    if !is_answered(&g.happened) {
        missing.push("happened");
    }
    if !is_answered(&g.cost) {
        missing.push("cost");
    }
    if !is_answered(&g.without) {
        missing.push("without");
    }
    if !missing.is_empty() {
        return GuardVerdict::Incomplete { missing };
    }
    if is_never_seen(&g.happened) && g.undoable {
        return GuardVerdict::NoGuardNote;
    }
    GuardVerdict::Complete
}

fn case_open_reasons(case: &CaseLine) -> (Vec<String>, bool) {
    let mut reasons = Vec::new();
    let mut resolved_refused = false;
    match case.state {
        CaseState::Open => reasons.push("unplaced (state=open)".to_string()),
        CaseState::Placed => {
            if !is_answered(case.placed_at.as_deref().unwrap_or("")) {
                reasons.push("placed without placed_at".to_string());
            }
        }
        CaseState::Refused => {
            if !is_answered(case.refused_why.as_deref().unwrap_or("")) {
                reasons.push("refused without refused_why".to_string());
            } else {
                resolved_refused = true;
            }
        }
    }
    let verdict = evaluate_guard(case);
    let no_guard_note = matches!(verdict, GuardVerdict::NoGuardNote);
    if !resolved_refused {
        match verdict {
            GuardVerdict::NotAGuard | GuardVerdict::Complete => {}
            GuardVerdict::Incomplete { missing } => {
                reasons.push(format!("incomplete guard: missing {}", missing.join(", ")));
            }
            GuardVerdict::NoGuardNote => {
                reasons.push(
                    "no-guard note: guard is \"never seen\" and undoable (refuse as note instead of building a guard)"
                        .to_string(),
                );
            }
        }
    }
    (reasons, no_guard_note)
}

fn validate_case_line(case: &CaseLine, line_no: usize) -> Result<(), String> {
    if case.id.trim().is_empty() || case.id.contains('\n') || case.id.contains('\r') {
        return Err(format!("line {line_no}: case id must be a non-empty single line"));
    }
    if case.insight.trim().is_empty() {
        return Err(format!("line {line_no}: case {:?} insight must be non-empty", case.id));
    }
    if case.part.trim().is_empty() {
        return Err(format!("line {line_no}: case {:?} part must be non-empty", case.id));
    }
    Ok(())
}

/// Read and parse a canonical JSONL cases file directly from disk.
/// Fails closed (`Err`) on missing, symlinked, non-regular, empty, malformed JSON, missing
/// required fields, or duplicate case IDs. Never echoes raw file text in errors.
pub fn parse_cases_file(path: &Path) -> Result<Vec<CaseLine>, String> {
    let bytes = fleetd_infra::fs::read_regular(path)
        .map_err(|e| format!("cases file unreadable ({}): {e}", path.display()))?;
    let raw = String::from_utf8(bytes)
        .map_err(|e| format!("cases file is not valid UTF-8 ({}): {e}", path.display()))?;
    let mut cases = Vec::new();
    let mut seen_ids = BTreeSet::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let line_no = idx + 1;
        let parsed: CaseLine = serde_json::from_str(trimmed).map_err(|e| {
            format!("cases file {} line {line_no}: invalid JSONL case ({e})", path.display())
        })?;
        validate_case_line(&parsed, line_no)?;
        if !seen_ids.insert(parsed.id.clone()) {
            return Err(format!(
                "cases file {} line {line_no}: duplicate case id {:?}",
                path.display(),
                parsed.id
            ));
        }
        cases.push(parsed);
    }
    if cases.is_empty() {
        return Err(format!("cases file {} contains no cases", path.display()));
    }
    Ok(cases)
}

/// Validate and atomically write a canonical JSONL cases file to disk.
pub fn write_cases_file(path: &Path, cases: &[CaseLine]) -> Result<(), String> {
    if cases.is_empty() {
        return Err("refusing to write empty cases file".to_string());
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!("refusing to write through symlink: {}", path.display()));
        }
    }
    let mut seen_ids = BTreeSet::new();
    let mut out = String::new();
    for (idx, case) in cases.iter().enumerate() {
        let line_no = idx + 1;
        validate_case_line(case, line_no)?;
        if !seen_ids.insert(case.id.clone()) {
            return Err(format!("duplicate case id {:?} at entry {line_no}", case.id));
        }
        let encoded = serde_json::to_string(case)
            .map_err(|e| format!("failed to serialize case {:?}: {e}", case.id))?;
        out.push_str(&encoded);
        out.push('\n');
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create cases dir {}: {e}", parent.display()))?;
    }
    crate::store::atomic_write(path, out.as_bytes())
        .map_err(|e| format!("cannot write cases file {}: {e}", path.display()))
}

/// Read the cases file directly from disk and compute the owner list and live counts.
/// Never caches or trusts a told count; fails closed (`Err`) on missing/corrupt files or
/// conflicting file-level metadata (`project`, `epoch`, `plan_rev`).
pub fn owner_list(path: &Path) -> Result<OwnerSummary, String> {
    let cases = parse_cases_file(path)?;
    let mut owner_points = Vec::new();
    let mut open_cases = Vec::new();
    let mut parts_set = BTreeSet::new();
    let (mut open_count, mut placed_count, mut refused_count) = (0usize, 0usize, 0usize);
    let mut project: Option<String> = None;
    let mut room: Option<String> = None;
    let mut epoch: Option<i64> = None;
    let mut plan_rev: Option<String> = None;

    for case in &cases {
        parts_set.insert(case.part.trim().to_string());
        if let Some(p) = case.project.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(prev) = &project {
                if prev != p {
                    return Err(format!(
                        "cases file {} mixes conflicting projects ({prev:?} vs {p:?})",
                        path.display()
                    ));
                }
            } else {
                project = Some(p.to_string());
            }
        }
        if let Some(r) = case.room.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if room.is_none() {
                room = Some(r.to_string());
            }
        }
        if let Some(e) = case.epoch {
            if let Some(prev) = epoch {
                if prev != e {
                    return Err(format!(
                        "cases file {} mixes conflicting epochs ({prev} vs {e})",
                        path.display()
                    ));
                }
            } else {
                epoch = Some(e);
            }
        }
        if let Some(rev) = case.plan_rev.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(prev) = &plan_rev {
                if prev != rev {
                    return Err(format!(
                        "cases file {} mixes conflicting plan_rev values ({prev:?} vs {rev:?})",
                        path.display()
                    ));
                }
            } else {
                plan_rev = Some(rev.to_string());
            }
        }
        let (reasons, no_guard_note) = case_open_reasons(case);
        let is_open = !reasons.is_empty();
        if is_open {
            open_count += 1;
            open_cases.push(OpenCaseEntry {
                id: case.id.clone(),
                part: case.part.clone(),
                insight: case.insight.clone(),
                owner_point: case.owner_point,
                reasons: reasons.clone(),
                no_guard_note,
            });
        } else {
            match case.state {
                CaseState::Placed => placed_count += 1,
                CaseState::Refused => refused_count += 1,
                CaseState::Open => open_count += 1,
            }
        }
        if case.owner_point {
            let status_display = if is_open {
                let extra = case
                    .placed_at
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|p| format!("; placed_at={p}"))
                    .unwrap_or_default();
                format!("UNPLACED ({}{})", reasons.join("; "), extra)
            } else {
                match case.state {
                    CaseState::Placed => case.placed_at.clone().unwrap_or_default(),
                    CaseState::Refused => {
                        let why = case.refused_why.as_deref().unwrap_or("").trim();
                        if no_guard_note {
                            format!("REFUSED: {why} [no-guard note]")
                        } else {
                            format!("REFUSED: {why}")
                        }
                    }
                    CaseState::Open => "UNPLACED".to_string(),
                }
            };
            owner_points.push(OwnerPointEntry {
                id: case.id.clone(),
                part: case.part.clone(),
                insight: case.insight.clone(),
                status_display,
                is_open,
                open_reasons: reasons,
                no_guard_note,
            });
        }
    }

    Ok(OwnerSummary {
        path: path.to_string_lossy().into_owned(),
        project,
        room,
        epoch,
        plan_rev,
        parts: parts_set.into_iter().collect(),
        owner_points,
        open_cases,
        open_count,
        placed_count,
        refused_count,
        total_count: cases.len(),
    })
}

/// Read the cases file directly from disk and return all open cases belonging to `part`
/// (including unplaced cases, incomplete guards, and active `"never seen"` + `undoable` guards).
/// Fails closed (`Err`) on missing/corrupt files, empty `part`, or a `part` not defined in the file.
pub fn open_cases_for_part(path: &Path, part: &str) -> Result<Vec<OpenCaseEntry>, String> {
    let summary = owner_list(path)?;
    Ok(summary.open_for_part(part)?.into_iter().cloned().collect())
}

/// Mark case `id` as `placed` at `placed_at` in `path`, write atomically, and return the fresh
/// disk-read [`OwnerSummary`].
pub fn place_case(path: &Path, id: &str, placed_at: &str) -> Result<OwnerSummary, String> {
    let id = id.trim();
    let placed_at = placed_at.trim();
    if id.is_empty() {
        return Err("case id must be non-empty".to_string());
    }
    if !is_answered(placed_at) {
        return Err("--at must name where the case is placed (file:line, test, or board case)".to_string());
    }
    let mut cases = parse_cases_file(path)?;
    let Some(slot) = cases.iter_mut().find(|c| c.id == id) else {
        return Err(format!("case id {id:?} not found in {}", path.display()));
    };
    slot.state = CaseState::Placed;
    slot.placed_at = Some(placed_at.to_string());
    slot.refused_why = None;
    write_cases_file(path, &cases)?;
    owner_list(path)
}

/// Mark case `id` as `refused` with `refused_why` in `path`, write atomically, and return the
/// fresh disk-read [`OwnerSummary`].
pub fn refuse_case(path: &Path, id: &str, refused_why: &str) -> Result<OwnerSummary, String> {
    let id = id.trim();
    let refused_why = refused_why.trim();
    if id.is_empty() {
        return Err("case id must be non-empty".to_string());
    }
    if !is_answered(refused_why) {
        return Err("--why must state the reason for refusing the case".to_string());
    }
    let mut cases = parse_cases_file(path)?;
    let Some(slot) = cases.iter_mut().find(|c| c.id == id) else {
        return Err(format!("case id {id:?} not found in {}", path.display()));
    };
    slot.state = CaseState::Refused;
    slot.refused_why = Some(refused_why.to_string());
    slot.placed_at = None;
    write_cases_file(path, &cases)?;
    owner_list(path)
}

fn is_seat_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')
}

fn strip_meld_wrapper(text: &str) -> String {
    let mut s = text;
    while let Some(rest) = s.strip_prefix('@') {
        let tok = rest.bytes().take_while(|b| is_seat_byte(*b)).count();
        let ws = rest[tok..].bytes().take_while(u8::is_ascii_whitespace).count();
        if tok == 0 || ws == 0 {
            break;
        }
        s = &rest[tok + ws..];
    }
    if let Some(after) = s.strip_prefix("[MELD e:") {
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 && after[digits..].starts_with(']') {
            let tail = &after[digits + 1..];
            let ws = tail.bytes().take_while(u8::is_ascii_whitespace).count();
            if ws > 0 {
                s = &tail[ws..];
            }
        }
    }
    let trimmed = s.trim_end();
    for mk in ["[YIELD]", "[HOLD]", "[DONE]", "[ABORT]", "[DIAGNOSIS]"] {
        if let Some(prefix) = trimmed
            .strip_suffix(mk)
            .filter(|p| p.ends_with(char::is_whitespace))
        {
            return prefix.trim_end().to_string();
        }
    }
    s.to_string()
}

/// Extract and validate every `CASE: {...}` line from a meld message.
pub(crate) fn extract_case_lines_with_owner_default(
    text: &str,
    default_owner_point: bool,
) -> Result<Vec<CaseLine>, String> {
    const ERR_HINT: &str = "each CASE: line must be one JSON object with non-empty id, insight, part, and state (open|placed|refused)";
    let stripped = strip_meld_wrapper(text);
    let mut out = Vec::new();
    for (idx, raw_line) in stripped.lines().enumerate() {
        let trimmed = raw_line.trim();
        let Some(payload) = trimmed.strip_prefix(CASE_PREFIX) else {
            continue;
        };
        if payload.trim().is_empty() {
            return Err(format!("CASE: line {} is empty; {ERR_HINT}", idx + 1));
        }
        let mut val: Value = serde_json::from_str(payload.trim())
            .map_err(|e| format!("CASE: line {} is malformed JSON ({e}); {ERR_HINT}", idx + 1))?;
        let Some(obj) = val.as_object_mut() else {
            return Err(format!("CASE: line {} must be a JSON object; {ERR_HINT}", idx + 1));
        };
        if default_owner_point && !obj.contains_key("owner_point") {
            obj.insert("owner_point".into(), Value::Bool(true));
        }
        let case: CaseLine = serde_json::from_value(val)
            .map_err(|e| format!("CASE: line {} is invalid ({e}); {ERR_HINT}", idx + 1))?;
        validate_case_line(&case, idx + 1)?;
        out.push(case);
    }
    Ok(out)
}

/// Extract and validate every `CASE: {...}` line from a meld message.
pub fn extract_case_lines(text: &str) -> Result<Vec<CaseLine>, String> {
    extract_case_lines_with_owner_default(text, false)
}
