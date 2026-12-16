//! Operator approval door for `export/manifest.json`'s `reviewed_name_spans` (`fleetd export approve-spans`).
//!
//! Resolves the exact same operator names-table path as `export::scrub::ScrubLists`, sets only
//! `"export-reviewed-name-spans-sha256"` while keeping every other key byte-identical, writes
//! atomically with the existing file's mode preserved, and never prints or logs any other key,
//! value, or raw file content.

use super::scrub::{resolve_list_file, APPROVED_NAME_SPANS_KEY, NAMES_FILE};
use fleetd_infra::argv::{
    self, Arity, FlagSpec, Grammar, NextValue, Positionals, Repeat, Terminator, UnknownOption,
    ValueForm,
};
use fleetd_infra::fs::{
    capture_no_follow, is_symlink_error, replace_atomic_checked, ReplaceError, ReplaceOptions,
};
use fleetd_infra::json::{encode, replace_object_member, ReplaceMemberError, Value};
use std::fmt;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// CLI usage line for `fleetd export approve-spans`.
pub const USAGE: &str = "usage: fleetd export approve-spans --sha256 <hex>";

const APPROVE_SPANS_GRAMMAR: Grammar<'static> = Grammar {
    flags: &[FlagSpec {
        name: "--sha256",
        aliases: &[],
        arity: Arity::Value(ValueForm::Either(NextValue::NonOption)),
        repeat: Repeat::Reject,
    }],
    positionals: Positionals::Reject,
    unknown: UnknownOption::Reject,
    terminator: Terminator::DoubleDash,
};

/// Prior value of [`APPROVED_NAME_SPANS_KEY`], sanitized so arbitrary or non-digest content is never printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviousDigest {
    None,
    Digest(String),
    Invalid,
    NonString,
}

impl PreviousDigest {
    pub fn display_token(&self) -> &str {
        match self {
            Self::None => "(none)",
            Self::Digest(hex) => hex.as_str(),
            Self::Invalid => "(invalid)",
            Self::NonString => "(non-string)",
        }
    }
}

/// Successful update of [`APPROVED_NAME_SPANS_KEY`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApproveOutcome {
    pub old: PreviousDigest,
    pub new: String,
}

/// Fail-closed refusal reasons for [`approve_name_spans`]. None carry file contents, keys, or values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApproveError {
    InvalidDigest,
    MissingFile,
    NotRegularFile,
    ReadFailed(ErrorKind),
    InvalidJson,
    DuplicateKey,
    NotJsonObject,
    ChangedConcurrently,
    WriteFailed(ErrorKind),
    ParentSyncFailed(ErrorKind),
}

impl fmt::Display for ApproveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDigest => f.write_str("--sha256 must be 64 lowercase hex characters"),
            Self::MissingFile => f.write_str("operator names table is missing"),
            Self::NotRegularFile => {
                f.write_str("operator names table must be a regular file (symlinks refused)")
            }
            Self::ReadFailed(kind) => write!(f, "cannot read operator names table ({kind:?})"),
            Self::InvalidJson => f.write_str("operator names table is not valid JSON"),
            Self::DuplicateKey => f.write_str("operator names table has a duplicate JSON key"),
            Self::NotJsonObject => f.write_str("operator names table is not a JSON object"),
            Self::ChangedConcurrently => {
                f.write_str("operator names table changed concurrently before publication")
            }
            Self::WriteFailed(kind) => {
                write!(f, "failed to write operator names table atomically ({kind:?})")
            }
            Self::ParentSyncFailed(kind) => {
                write!(
                    f,
                    "updated operator names table, but parent directory sync failed ({kind:?})"
                )
            }
        }
    }
}

impl std::error::Error for ApproveError {}

/// Match a scan without an explicit `--names-file` in the selected Fleet home.
pub fn default_names_path(global: Option<&Path>) -> PathBuf {
    resolve_list_file(global, NAMES_FILE)
}

fn file_stamp(meta: &fs::Metadata) -> (u64, u64, u64, i64, i64, i64, i64) {
    (
        meta.dev(),
        meta.ino(),
        meta.size(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    )
}

/// Set [`APPROVED_NAME_SPANS_KEY`] on `names_path` to `digest` (64 lowercase hex chars), preserving
/// every other top-level key byte-for-byte and atomically replacing the file with its mode kept.
pub fn approve_name_spans(names_path: &Path, digest: &str) -> Result<ApproveOutcome, ApproveError> {
    if !super::is_lower_sha256(digest) {
        return Err(ApproveError::InvalidDigest);
    }

    let (raw, meta) = capture_no_follow(names_path).map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            ApproveError::MissingFile
        } else if err.kind() == ErrorKind::InvalidInput || is_symlink_error(&err) {
            ApproveError::NotRegularFile
        } else {
            ApproveError::ReadFailed(err.kind())
        }
    })?;
    let mode = meta.permissions().mode() & 0o777;
    let expected_stamp = file_stamp(&meta);

    let encoded_digest = encode(&digest).map_err(|_| ApproveError::InvalidDigest)?;
    let (updated, prev_value) =
        replace_object_member(&raw, APPROVED_NAME_SPANS_KEY, &encoded_digest).map_err(|err| {
            match err {
                ReplaceMemberError::InvalidJson => ApproveError::InvalidJson,
                ReplaceMemberError::DuplicateMember => ApproveError::DuplicateKey,
                ReplaceMemberError::NotAnObject => ApproveError::NotJsonObject,
                ReplaceMemberError::InvalidReplacement => ApproveError::InvalidDigest,
            }
        })?;

    let old = match prev_value {
        None => PreviousDigest::None,
        Some(Value::String(s)) if super::is_lower_sha256(&s) => PreviousDigest::Digest(s),
        Some(Value::String(_)) => PreviousDigest::Invalid,
        Some(_) => PreviousDigest::NonString,
    };

    let mut changed_concurrently = false;
    replace_atomic_checked(names_path, &updated, ReplaceOptions { mode }, || {
        let named = fs::symlink_metadata(names_path)?;
        if !named.is_file() || file_stamp(&named) != expected_stamp {
            changed_concurrently = true;
            return Err(io::Error::other("operator names table changed before publication"));
        }
        Ok(())
    })
    .map_err(|err| match err {
        ReplaceError::NotPublished(_) if changed_concurrently => ApproveError::ChangedConcurrently,
        ReplaceError::NotPublished(io_err) => ApproveError::WriteFailed(io_err.kind()),
        ReplaceError::PublishedButNotSynced(io_err) => ApproveError::ParentSyncFailed(io_err.kind()),
    })?;

    Ok(ApproveOutcome { old, new: digest.to_owned() })
}

/// CLI implementation with injectable path resolver and output streams for fixture testing.
pub fn cli_with(
    args: &[String],
    resolve_path: impl FnOnce() -> PathBuf,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    if matches!(
        words.as_slice(),
        ["--help"] | ["-h"] | ["help"] | ["approve-spans", "--help"] | ["approve-spans", "-h"]
    ) {
        if writeln!(stdout, "{USAGE}").is_err() {
            let _ = writeln!(stderr, "fleetd export approve-spans: cannot write output");
            return 1;
        }
        return 0;
    }
    let Some((sub, rest)) = args.split_first() else {
        let _ = writeln!(
            stderr,
            "fleetd export approve-spans: expected subcommand 'approve-spans'\n{USAGE}"
        );
        return 2;
    };
    if sub != "approve-spans" {
        let _ = writeln!(
            stderr,
            "fleetd export approve-spans: unknown subcommand {sub:?}\n{USAGE}"
        );
        return 2;
    }

    let parsed = match argv::parse(APPROVE_SPANS_GRAMMAR, rest) {
        Ok(p) => p,
        Err(err) => {
            let _ = writeln!(stderr, "fleetd export approve-spans: {err}\n{USAGE}");
            return 2;
        }
    };
    let Some(digest) = parsed
        .effective("--sha256")
        .next()
        .and_then(|m| m.value.as_ref())
        .map(|t| t.text.as_str())
    else {
        let _ = writeln!(stderr, "fleetd export approve-spans: --sha256 is required\n{USAGE}");
        return 2;
    };
    if !super::is_lower_sha256(digest) {
        let _ = writeln!(stderr, "fleetd export approve-spans: {}", ApproveError::InvalidDigest);
        return 2;
    }

    let names_path = resolve_path();
    match approve_name_spans(&names_path, digest) {
        Ok(outcome) => {
            if writeln!(stdout, "old: {}\nnew: {}", outcome.old.display_token(), outcome.new)
                .is_err()
            {
                let _ = writeln!(stderr, "fleetd export approve-spans: cannot write output");
                return 1;
            }
            0
        }
        Err(err) => {
            let _ = writeln!(stderr, "fleetd export approve-spans: {err}");
            if matches!(err, ApproveError::InvalidDigest) { 2 } else { 1 }
        }
    }
}

/// Standalone CLI entry point for `fleetd export approve-spans --sha256 <hex>`.
pub fn cli(args: &[String], global: Option<&Path>) -> i32 {
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    cli_with(args, || default_names_path(global), &mut stdout, &mut stderr)
}
