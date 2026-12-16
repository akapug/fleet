//! Certified export (rule matcher, fail-closed refusal classes, local bare-repo
//! parentless commit enforcement, `export-follow`), `fleet pieces` DAG
//! uninstall/backup/restore, and `move_seat` hold/unhold/hook-switch.

use crate::{atomic_write_file, CommandOutput, ReleaseError};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::read_regular;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::{fs, io};
use std::path::{Component, Path, PathBuf};

fn read_optional_regular(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match read_regular(path) { Ok(b) => Ok(Some(b)), Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None), Err(e) => Err(e) }
}

/// Configurable limits, refusal patterns, and paths for export, pieces, and `move_seat`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportPiecesSettings {
    pub max_file_size_bytes: u64,
    pub export_branch: String,
    pub export_state_filename: String,
    pub private_names: Vec<String>,
    pub hostnames: Vec<String>,
    pub tailnet_markers: Vec<String>,
    pub secret_markers: Vec<String>,
    pub pieces_state_filename: String,
    pub pieces_backup_dir: String,
    pub backup_manifest_filename: String,
    pub seat_holds_dir: String,
}

impl ExportPiecesSettings {
    pub const DEFAULT_MAX_FILE_SIZE_BYTES: u64 = 1_048_576; // 1 MiB
    pub const DEFAULT_EXPORT_BRANCH: &'static str = "main";
    pub const DEFAULT_EXPORT_STATE_FILENAME: &'static str = "export-follow-state.json";
    pub const DEFAULT_PIECES_STATE_FILENAME: &'static str = "pieces-state.json";
    pub const DEFAULT_PIECES_BACKUP_DIR: &'static str = "pieces-backups";
    pub const DEFAULT_BACKUP_MANIFEST_FILENAME: &'static str = "backup-manifest.json";
    pub const DEFAULT_SEAT_HOLDS_DIR: &'static str = "seat-holds";
}

impl Default for ExportPiecesSettings {
    fn default() -> Self {
        Self {
            max_file_size_bytes: Self::DEFAULT_MAX_FILE_SIZE_BYTES,
            export_branch: Self::DEFAULT_EXPORT_BRANCH.to_owned(),
            export_state_filename: Self::DEFAULT_EXPORT_STATE_FILENAME.to_owned(),
            private_names: vec![
                "private-corp".to_owned(),
                "internal-only".to_owned(),
                "secret-seat".to_owned(),
            ],
            hostnames: vec![concat!("hub", ".internal").to_owned(), concat!("prod-hub", "-01").to_owned()],
            tailnet_markers: vec![concat!(".ts", ".net").to_owned(), concat!("fd7a:115c", ":a1e0:").to_owned()],
            secret_markers: vec![
                "BEGIN PRIVATE KEY".to_owned(),
                "BEGIN OPENSSH PRIVATE KEY".to_owned(),
                "ghp_".to_owned(),
                "sk-ant-".to_owned(),
                "AKIA".to_owned(),
                "FLEET_SECRET=".to_owned(),
            ],
            pieces_state_filename: Self::DEFAULT_PIECES_STATE_FILENAME.to_owned(),
            pieces_backup_dir: Self::DEFAULT_PIECES_BACKUP_DIR.to_owned(),
            backup_manifest_filename: Self::DEFAULT_BACKUP_MANIFEST_FILENAME.to_owned(),
            seat_holds_dir: Self::DEFAULT_SEAT_HOLDS_DIR.to_owned(),
        }
    }
}

// ---------------------------------------------------------------------------
// Certified Export: rule matcher & fail-closed refusal classes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RefusalClass {
    PrivateName,
    TailnetAddress,
    Hostname,
    Secret,
    TooBig,
    DanglingRef,
    HistoryNotParentless,
    RemoteTargetForbidden,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportRefusal {
    pub class: RefusalClass,
    pub path: String,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleAction {
    Allow,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportRule {
    pub pattern: String,
    pub action: RuleAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportPlan {
    pub included_files: Vec<String>,
    pub total_bytes: u64,
    pub parentless: bool,
}

/// Simple deterministic glob/prefix matcher supporting `*` wildcards and trailing `/` dir prefixes.
pub fn rule_matches(pattern: &str, rel_path: &str) -> bool {
    if let Some(dir_prefix) = pattern.strip_suffix('/') {
        return rel_path == dir_prefix || rel_path.starts_with(&format!("{dir_prefix}/"));
    }
    glob_match(pattern.as_bytes(), rel_path.as_bytes())
}

fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while t < text.len() {
        if p < pat.len() && (pat[p] == b'?' || pat[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == b'*' {
            star_p = Some(p);
            star_t = t;
            p += 1;
        } else if let Some(sp) = star_p {
            p = sp + 1;
            star_t += 1;
            t = star_t;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

/// Evaluate ordered allow/deny export rules (last matching rule wins; default deny).
pub fn is_path_included(rel_path: &str, rules: &[ExportRule]) -> bool {
    let mut included = false;
    for rule in rules {
        if rule_matches(&rule.pattern, rel_path) {
            included = rule.action == RuleAction::Allow;
        }
    }
    included
}

/// Verify export destination is a local bare repository path (never a remote URL)
/// and that export history is strictly single parentless commit.
pub fn validate_export_target(
    target_repo: &str,
    parent_count: usize,
) -> Result<(), ReleaseError> {
    let mut refusals = Vec::new();
    let lower = target_repo.trim().to_ascii_lowercase();
    if lower.contains("://")
        || lower.starts_with("git@")
        || lower.starts_with("ext::")
    {
        refusals.push(ExportRefusal {
            class: RefusalClass::RemoteTargetForbidden,
            path: target_repo.to_owned(),
            detail: "certified export writes only to a local bare repo".to_owned(),
        });
    }
    if parent_count != 0 {
        refusals.push(ExportRefusal {
            class: RefusalClass::HistoryNotParentless,
            path: target_repo.to_owned(),
            detail: format!("export commit must be parentless, got {parent_count} parent(s)"),
        });
    }
    if !refusals.is_empty() {
        return Err(ReleaseError::ExportRefused(refusals));
    }
    Ok(())
}

fn collect_export_paths(
    root: &Path,
    cur: &Path,
    out: &mut Vec<PathBuf>,
) -> Result<(), ReleaseError> {
    let mut entries: Vec<PathBuf> = fs::read_dir(cur)?
        .filter_map(|e| e.ok().map(|de| de.path()))
        .collect();
    entries.sort();
    for path in entries {
        let rel = path
            .strip_prefix(root)
            .map_err(|e| ReleaseError::Usage(e.to_string()))?
            .to_path_buf();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_dir() {
            collect_export_paths(root, &path, out)?;
        } else {
            out.push(rel);
        }
    }
    Ok(())
}

/// Scan `source_root` under `rules` and fail-closed on ALL certified export refusal classes:
/// `PRIVATE_NAME`, `TAILNET_ADDRESS`, `HOSTNAME`, `SECRET`, `TOO_BIG`, `DANGLING_REF`.
pub fn scan_export_tree(
    source_root: &Path,
    rules: &[ExportRule],
    settings: &ExportPiecesSettings,
) -> Result<ExportPlan, ReleaseError> {
    if !source_root.is_dir() {
        return Err(ReleaseError::NotFound(format!(
            "export source {}",
            source_root.display()
        )));
    }
    let mut all_paths = Vec::new();
    collect_export_paths(source_root, source_root, &mut all_paths)?;

    let mut included_files = Vec::new();
    let mut total_bytes = 0u64;
    let mut refusals = Vec::new();

    for rel in all_paths {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if !is_path_included(&rel_str, rules) {
            continue;
        }
        let full = source_root.join(&rel);
        let meta = fs::symlink_metadata(&full)?;

        // Check private names in path itself.
        let rel_lower = rel_str.to_ascii_lowercase();
        for pname in &settings.private_names {
            if !pname.is_empty() && rel_lower.contains(&pname.to_ascii_lowercase()) {
                refusals.push(ExportRefusal {
                    class: RefusalClass::PrivateName,
                    path: rel_str.clone(),
                    detail: format!("path matches private name '{pname}'"),
                });
            }
        }

        if meta.file_type().is_symlink() {
            let target = fs::read_link(&full)?;
            let resolved = if target.is_absolute() {
                target.clone()
            } else {
                full.parent().unwrap_or(source_root).join(&target)
            };
            let canon_root = source_root
                .canonicalize()
                .unwrap_or_else(|_| source_root.to_path_buf());
            match resolved.canonicalize() {
                Ok(canon_target) if canon_target.starts_with(&canon_root) => {
                    included_files.push(rel_str);
                }
                _ => {
                    refusals.push(ExportRefusal {
                        class: RefusalClass::DanglingRef,
                        path: rel_str,
                        detail: format!("dangling or escaping symlink -> {}", target.display()),
                    });
                }
            }
            continue;
        }

        let size = meta.len();
        if size > settings.max_file_size_bytes {
            refusals.push(ExportRefusal {
                class: RefusalClass::TooBig,
                path: rel_str.clone(),
                detail: format!("size {size} > max {}", settings.max_file_size_bytes),
            });
            continue;
        }

        let bytes = read_regular(&full)?;
        let text = String::from_utf8_lossy(&bytes);
        let text_lower = text.to_ascii_lowercase();

        for pname in &settings.private_names {
            if !pname.is_empty() && text_lower.contains(&pname.to_ascii_lowercase()) {
                refusals.push(ExportRefusal {
                    class: RefusalClass::PrivateName,
                    path: rel_str.clone(),
                    detail: format!("content matches private name '{pname}'"),
                });
            }
        }

        let tailnet_hit = crate::export::scrub::has_tailnet_hit(&text, &BTreeSet::new())
            || settings
                .tailnet_markers
                .iter()
                .any(|m| !m.is_empty() && text_lower.contains(&m.to_ascii_lowercase()));
        if tailnet_hit {
            refusals.push(ExportRefusal {
                class: RefusalClass::TailnetAddress,
                path: rel_str.clone(),
                detail: "content contains tailnet IP or suffix".to_owned(),
            });
        }

        for host in &settings.hostnames {
            if !host.is_empty() && text_lower.contains(&host.to_ascii_lowercase()) {
                refusals.push(ExportRefusal {
                    class: RefusalClass::Hostname,
                    path: rel_str.clone(),
                    detail: format!("content contains host '{host}'"),
                });
            }
        }

        for marker in &settings.secret_markers {
            if !marker.is_empty() && text.contains(marker) {
                refusals.push(ExportRefusal {
                    class: RefusalClass::Secret,
                    path: rel_str.clone(),
                    detail: format!("content contains secret marker '{marker}'"),
                });
            }
        }

        total_bytes += size;
        included_files.push(rel_str);
    }

    if !refusals.is_empty() {
        return Err(ReleaseError::ExportRefused(refusals));
    }

    Ok(ExportPlan {
        included_files,
        total_bytes,
        parentless: true,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ExportFollowAction {
    Status,
    Run {
        source_root: PathBuf,
        target_bare_repo: String,
        rules: Vec<ExportRule>,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExportFollowState {
    pub last_exported_at: Option<u64>,
    pub last_file_count: usize,
    pub last_target: Option<String>,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

pub fn run_export_follow(
    estate_root: &Path,
    action: ExportFollowAction,
    settings: &ExportPiecesSettings,
    now_secs: u64,
) -> Result<CommandOutput, ReleaseError> {
    let state_path = estate_root.join(&settings.export_state_filename);
    match action {
        ExportFollowAction::Status => {
            let state: ExportFollowState = match read_optional_regular(&state_path)? {
                Some(bytes) => serde_json::from_slice(&bytes)?,
                None => ExportFollowState::default(),
            };
            Ok(CommandOutput::ok(
                format!("export-follow last_file_count={}", state.last_file_count),
                Some(serde_json::to_value(&state)?),
            ))
        }
        ExportFollowAction::Run {
            source_root,
            target_bare_repo,
            rules,
        } => {
            validate_export_target(&target_bare_repo, 0)?;
            let plan = scan_export_tree(&source_root, &rules, settings)?;
            let state = ExportFollowState {
                last_exported_at: Some(now_secs),
                last_file_count: plan.included_files.len(),
                last_target: Some(target_bare_repo),
                extra: BTreeMap::new(),
            };
            atomic_write_file(&state_path, &serde_json::to_vec_pretty(&state)?)?;
            Ok(CommandOutput::ok(
                format!("certified export plan: {} file(s)", plan.included_files.len()),
                Some(serde_json::to_value(&plan)?),
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// `fleet pieces` DAG uninstall / backup / restore
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PieceSpec {
    pub id: String,
    pub description: String,
    pub depends_on: Vec<String>,
    pub files: Vec<String>,
    pub installed: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PiecesRegistry {
    pub pieces: BTreeMap<String, PieceSpec>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PieceBackupManifest {
    pub piece_id: String,
    pub backup_id: String,
    pub created_at: u64,
    pub file_digests: BTreeMap<String, String>,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

fn validate_safe_segment<'a>(label: &str, seg: &'a str) -> Result<&'a str, ReleaseError> {
    if seg.is_empty()
        || seg == "."
        || seg == ".."
        || seg.starts_with('-')
        || seg.contains(['/', '\\', '\0'])
        || seg.contains("..")
    {
        return Err(ReleaseError::Usage(format!("invalid {label} '{seg}'")));
    }
    Ok(seg)
}

fn safe_join_rel(root: &Path, rel: &str) -> Result<PathBuf, ReleaseError> {
    if rel.is_empty() || rel.contains('\0') || rel.contains('\\') {
        return Err(ReleaseError::Usage(format!("invalid relative path '{rel}'")));
    }
    let mut cur = root.to_path_buf();
    let mut count = 0usize;
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => {
                count += 1;
                cur.push(seg);
                if let Ok(meta) = fs::symlink_metadata(&cur) {
                    if meta.file_type().is_symlink() {
                        return Err(ReleaseError::SymlinkEscape {
                            path: rel.to_owned(),
                            target: cur.display().to_string(),
                        });
                    }
                }
            }
            _ => {
                return Err(ReleaseError::Usage(format!(
                    "path '{rel}' escapes target root"
                )));
            }
        }
    }
    if count == 0 {
        return Err(ReleaseError::Usage(format!("invalid relative path '{rel}'")));
    }
    Ok(cur)
}

impl PiecesRegistry {
    pub fn load(estate_root: &Path, settings: &ExportPiecesSettings) -> Result<Self, ReleaseError> {
        let path = estate_root.join(&settings.pieces_state_filename);
        let Some(bytes) = read_optional_regular(&path)? else { return Ok(Self::default()); };
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub fn save(
        &self,
        estate_root: &Path,
        settings: &ExportPiecesSettings,
    ) -> Result<(), ReleaseError> {
        let path = estate_root.join(&settings.pieces_state_filename);
        atomic_write_file(&path, &serde_json::to_vec_pretty(self)?)
    }

    pub fn register(&mut self, spec: PieceSpec) {
        self.pieces.insert(spec.id.clone(), spec);
    }

    pub fn list(&self) -> Vec<&PieceSpec> {
        self.pieces.values().collect()
    }

    pub fn show(&self, id: &str) -> Result<&PieceSpec, ReleaseError> {
        self.pieces
            .get(id)
            .ok_or_else(|| ReleaseError::NotFound(format!("piece '{id}'")))
    }

    /// Uninstall a piece after verifying no other installed piece depends on it in the DAG.
    /// Backs up all owned files with SHA-256 digests before removing them.
    pub fn uninstall(
        &mut self,
        id: &str,
        estate_root: &Path,
        settings: &ExportPiecesSettings,
        now_secs: u64,
    ) -> Result<PieceBackupManifest, ReleaseError> {
        validate_safe_segment("piece id", id)?;
        let files = self.pieces.get(id)
            .ok_or_else(|| ReleaseError::NotFound(format!("piece '{id}'")))?.files.clone();

        // Reverse-dependency DAG check: refuse if any installed piece depends on `id`.
        let mut dependents: Vec<String> = self
            .pieces
            .values()
            .filter(|p| p.id != id && p.installed && p.depends_on.iter().any(|d| d == id))
            .map(|p| p.id.clone())
            .collect();
        dependents.sort();
        if !dependents.is_empty() {
            return Err(ReleaseError::PieceDependencyBlocked {
                piece: id.to_owned(),
                dependents,
            });
        }

        let backup_id = format!("{id}-{now_secs}");
        validate_safe_segment("backup_id", &backup_id)?;
        let mut validated_files = Vec::with_capacity(files.len());
        for rel in &files {
            let src = safe_join_rel(estate_root, rel)?;
            validated_files.push((rel.clone(), src));
        }
        let backup_dir = estate_root
            .join(&settings.pieces_backup_dir)
            .join(&backup_id);
        fs::create_dir_all(&backup_dir)?;

        let mut file_digests = BTreeMap::new();
        for (rel, src) in &validated_files {
            let meta = match fs::symlink_metadata(src) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(ReleaseError::Io(e)),
            };
            if meta.file_type().is_symlink() {
                return Err(ReleaseError::SymlinkEscape {
                    path: rel.clone(),
                    target: src.display().to_string(),
                });
            }
            if meta.is_file() {
                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    meta.permissions().mode() & 0o755
                };
                #[cfg(not(unix))]
                let mode = 0o644;
                let bytes = read_regular(src)?;
                let digest = sha256_hex(&bytes);
                let dst = safe_join_rel(&backup_dir, rel)?;
                crate::atomic_write_file_with_mode(&dst, &bytes, mode)?;
                file_digests.insert(rel.clone(), digest);
            }
        }

        let manifest = PieceBackupManifest {
            piece_id: id.to_owned(),
            backup_id: backup_id.clone(),
            created_at: now_secs,
            file_digests,
            extra: BTreeMap::new(),
        };
        atomic_write_file(
            &backup_dir.join(&settings.backup_manifest_filename),
            &serde_json::to_vec_pretty(&manifest)?,
        )?;

        for (_, src) in &validated_files {
            if fs::symlink_metadata(src).is_ok() {
                fs::remove_file(src)?;
            }
        }

        if let Some(piece) = self.pieces.get_mut(id) {
            piece.installed = false;
        }
        self.save(estate_root, settings)?;
        Ok(manifest)
    }

    /// Restore a previously uninstalled piece from `backup_id` after verifying
    /// all forward dependencies are installed and backup SHA-256 digests match.
    pub fn restore(
        &mut self,
        id: &str,
        backup_id: &str,
        estate_root: &Path,
        settings: &ExportPiecesSettings,
    ) -> Result<Vec<String>, ReleaseError> {
        validate_safe_segment("piece id", id)?;
        validate_safe_segment("backup_id", backup_id)?;
        let piece = self
            .pieces
            .get(id)
            .ok_or_else(|| ReleaseError::NotFound(format!("piece '{id}'")))?;

        let missing_deps: Vec<String> = piece
            .depends_on
            .iter()
            .filter(|dep| !self.pieces.get(*dep).map(|p| p.installed).unwrap_or(false))
            .cloned()
            .collect();
        if !missing_deps.is_empty() {
            return Err(ReleaseError::Blocked(format!(
                "cannot restore '{id}': missing installed dependencies: {}",
                missing_deps.join(", ")
            )));
        }

        let backup_dir = estate_root
            .join(&settings.pieces_backup_dir)
            .join(backup_id);
        let manifest_path = backup_dir.join(&settings.backup_manifest_filename);
        let manifest_bytes = read_optional_regular(&manifest_path)?.ok_or_else(|| {
            ReleaseError::NotFound(format!("backup manifest {}", manifest_path.display()))
        })?;
        let manifest: PieceBackupManifest = serde_json::from_slice(&manifest_bytes)?;
        if manifest.piece_id != id {
            return Err(ReleaseError::Blocked(format!(
                "backup '{backup_id}' belongs to '{}', not '{id}'",
                manifest.piece_id
            )));
        }

        let mut planned = Vec::with_capacity(manifest.file_digests.len());
        for (rel, expected_sha) in &manifest.file_digests {
            let src = safe_join_rel(&backup_dir, rel)?;
            let dst = safe_join_rel(estate_root, rel)?;
            let meta = fs::symlink_metadata(&src)?;
            if meta.file_type().is_symlink() {
                return Err(ReleaseError::SymlinkEscape {
                    path: rel.clone(),
                    target: src.display().to_string(),
                });
            }
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                meta.permissions().mode() & 0o755
            };
            #[cfg(not(unix))]
            let mode = 0o644;
            let bytes = read_regular(&src)?;
            let actual_sha = sha256_hex(&bytes);
            if &actual_sha != expected_sha {
                return Err(ReleaseError::Tampered {
                    path: rel.clone(),
                    detail: "backup file sha256 mismatch".to_owned(),
                });
            }
            planned.push((rel.clone(), dst, bytes, mode));
        }

        let mut restored = Vec::with_capacity(planned.len());
        for (rel, dst, bytes, mode) in planned {
            crate::atomic_write_file_with_mode(&dst, &bytes, mode)?;
            restored.push(rel);
        }

        if let Some(piece_mut) = self.pieces.get_mut(id) {
            piece_mut.installed = true;
        }
        self.save(estate_root, settings)?;
        Ok(restored)
    }

    /// Compute topological uninstall order for a piece and all its transitive dependents.
    pub fn uninstall_order(&self, root_id: &str) -> Result<Vec<String>, ReleaseError> {
        if !self.pieces.contains_key(root_id) {
            return Err(ReleaseError::NotFound(format!("piece '{root_id}'")));
        }
        let mut order = Vec::new();
        let mut visited = BTreeSet::new();
        self.visit_dependents(root_id, &mut visited, &mut order);
        Ok(order)
    }

    fn visit_dependents(&self, id: &str, visited: &mut BTreeSet<String>, order: &mut Vec<String>) {
        if !visited.insert(id.to_owned()) {
            return;
        }
        let mut children: Vec<String> = self
            .pieces
            .values()
            .filter(|p| p.installed && p.depends_on.iter().any(|d| d == id))
            .map(|p| p.id.clone())
            .collect();
        children.sort();
        for child in children {
            self.visit_dependents(&child, visited, order);
        }
        order.push(id.to_owned());
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PiecesAction {
    List,
    Show { id: String },
    Uninstall { id: String },
    Restore { id: String, backup_id: String },
}

pub fn run_pieces_action(
    estate_root: &Path,
    action: PiecesAction,
    settings: &ExportPiecesSettings,
    now_secs: u64,
) -> Result<CommandOutput, ReleaseError> {
    let mut reg = PiecesRegistry::load(estate_root, settings)?;
    match action {
        PiecesAction::List => {
            let list: Vec<PieceSpec> = reg.list().into_iter().cloned().collect();
            Ok(CommandOutput::ok(
                format!("{} piece(s)", list.len()),
                Some(serde_json::to_value(&list)?),
            ))
        }
        PiecesAction::Show { id } => {
            let spec = reg.show(&id)?.clone();
            Ok(CommandOutput::ok(
                format!("piece {} installed={}", spec.id, spec.installed),
                Some(serde_json::to_value(&spec)?),
            ))
        }
        PiecesAction::Uninstall { id } => {
            let manifest = reg.uninstall(&id, estate_root, settings, now_secs)?;
            Ok(CommandOutput::ok(
                format!("uninstalled {id} (backup={})", manifest.backup_id),
                Some(serde_json::to_value(&manifest)?),
            ))
        }
        PiecesAction::Restore { id, backup_id } => {
            let restored = reg.restore(&id, &backup_id, estate_root, settings)?;
            Ok(CommandOutput::ok(
                format!("restored {id} ({} file(s))", restored.len()),
                Some(serde_json::to_value(&restored)?),
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// `move_seat` hold / unhold + hook switch (`RENAME_EXCHANGE` + `chat.wait_carry`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeatMoveState {
    pub seat: String,
    pub held: bool,
    pub wait_carry: bool,
    pub active_hook: Option<String>,
    pub updated_at: u64,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

fn seat_state_path(
    estate_root: &Path,
    seat: &str,
    settings: &ExportPiecesSettings,
) -> Result<PathBuf, ReleaseError> {
    let seg = validate_safe_segment("seat", seat)?;
    Ok(estate_root
        .join(&settings.seat_holds_dir)
        .join(format!("{seg}.json")))
}

pub fn load_seat_move_state(
    estate_root: &Path,
    seat: &str,
    settings: &ExportPiecesSettings,
) -> Result<SeatMoveState, ReleaseError> {
    let p = seat_state_path(estate_root, seat, settings)?;
    let Some(bytes) = read_optional_regular(&p)? else {
        return Ok(SeatMoveState {
            seat: seat.to_owned(),
            held: false,
            wait_carry: false,
            active_hook: None,
            updated_at: 0,
            extra: BTreeMap::new(),
        });
    };
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn hold_seat(
    estate_root: &Path,
    seat: &str,
    wait_carry: bool,
    settings: &ExportPiecesSettings,
    now_secs: u64,
) -> Result<SeatMoveState, ReleaseError> {
    let mut state = load_seat_move_state(estate_root, seat, settings)?;
    state.held = true;
    state.wait_carry = wait_carry;
    state.updated_at = now_secs;
    atomic_write_file(
        &seat_state_path(estate_root, seat, settings)?,
        &serde_json::to_vec_pretty(&state)?,
    )?;
    Ok(state)
}

pub fn unhold_seat(
    estate_root: &Path,
    seat: &str,
    settings: &ExportPiecesSettings,
    now_secs: u64,
) -> Result<SeatMoveState, ReleaseError> {
    let mut state = load_seat_move_state(estate_root, seat, settings)?;
    state.held = false;
    state.wait_carry = false;
    state.updated_at = now_secs;
    atomic_write_file(
        &seat_state_path(estate_root, seat, settings)?,
        &serde_json::to_vec_pretty(&state)?,
    )?;
    Ok(state)
}

/// Switch a seat's active hook file while the seat is held (refuses if not held).
pub fn switch_seat_hook(
    estate_root: &Path,
    seat: &str,
    new_hook: &str,
    settings: &ExportPiecesSettings,
    now_secs: u64,
) -> Result<SeatMoveState, ReleaseError> {
    let mut state = load_seat_move_state(estate_root, seat, settings)?;
    if !state.held {
        return Err(ReleaseError::Blocked(format!(
            "cannot switch hook for seat '{seat}': seat is not held"
        )));
    }
    state.active_hook = Some(new_hook.to_owned());
    state.updated_at = now_secs;
    atomic_write_file(
        &seat_state_path(estate_root, seat, settings)?,
        &serde_json::to_vec_pretty(&state)?,
    )?;
    Ok(state)
}

#[cfg(test)]
mod fail_closed_read_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("g5-exp-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn state_and_piece_readers_refuse_symlinks_and_preserve_not_found() {
        let tmp = Tmp::new("sym");
        let s = ExportPiecesSettings::default();
        // Absent files still return defaults / NotFound.
        assert!(run_export_follow(&tmp.0, ExportFollowAction::Status, &s, 1).is_ok());
        assert!(PiecesRegistry::load(&tmp.0, &s).unwrap().pieces.is_empty());
        assert!(!load_seat_move_state(&tmp.0, "s1", &s).unwrap().held);

        let real = tmp.0.join("real.json");
        fs::write(&real, br#"{"last_file_count": 3}"#).unwrap();
        symlink(&real, tmp.0.join(&s.export_state_filename)).unwrap();
        assert!(
            run_export_follow(&tmp.0, ExportFollowAction::Status, &s, 1).is_err(),
            "export-follow status must refuse symlinked state"
        );

        let real_pieces = tmp.0.join("real-pieces.json");
        fs::write(&real_pieces, br#"{"pieces":{}}"#).unwrap();
        symlink(&real_pieces, tmp.0.join(&s.pieces_state_filename)).unwrap();
        assert!(
            PiecesRegistry::load(&tmp.0, &s).is_err(),
            "PiecesRegistry::load must refuse symlinked state"
        );

        let holds = tmp.0.join(&s.seat_holds_dir);
        fs::create_dir_all(&holds).unwrap();
        let real_seat = tmp.0.join("real-seat.json");
        fs::write(
            &real_seat,
            br#"{"seat":"s1","held":true,"wait_carry":false,"active_hook":null,"updated_at":1}"#,
        )
        .unwrap();
        symlink(&real_seat, holds.join("s1.json")).unwrap();
        assert!(
            load_seat_move_state(&tmp.0, "s1", &s).is_err(),
            "load_seat_move_state must refuse symlinked state"
        );

        // Backup manifest and backup payload symlink refusal in restore.
        let mut reg = PiecesRegistry::default();
        reg.register(PieceSpec {
            id: "p1".into(),
            description: "d".into(),
            depends_on: vec![],
            files: vec!["f.txt".into()],
            installed: false,
        });
        let bdir = tmp.0.join(&s.pieces_backup_dir).join("b1");
        fs::create_dir_all(&bdir).unwrap();
        assert!(matches!(
            reg.restore("p1", "b1", &tmp.0, &s),
            Err(ReleaseError::NotFound(_))
        ));
        let real_man = tmp.0.join("real-man.json");
        let payload = tmp.0.join("real-payload.txt");
        fs::write(&payload, b"hello").unwrap();
        let digest = sha256_hex(b"hello");
        let manifest = PieceBackupManifest {
            piece_id: "p1".into(),
            backup_id: "b1".into(),
            created_at: 1,
            file_digests: BTreeMap::from([("f.txt".into(), digest)]),
            extra: BTreeMap::new(),
        };
        fs::write(&real_man, serde_json::to_vec(&manifest).unwrap()).unwrap();
        symlink(&real_man, bdir.join(&s.backup_manifest_filename)).unwrap();
        assert!(
            reg.restore("p1", "b1", &tmp.0, &s).is_err(),
            "restore must refuse symlinked backup manifest"
        );
        fs::remove_file(bdir.join(&s.backup_manifest_filename)).unwrap();
        fs::copy(&real_man, bdir.join(&s.backup_manifest_filename)).unwrap();
        symlink(&payload, bdir.join("f.txt")).unwrap();
        assert!(
            reg.restore("p1", "b1", &tmp.0, &s).is_err(),
            "restore must refuse symlinked backup payload"
        );
    }
}
