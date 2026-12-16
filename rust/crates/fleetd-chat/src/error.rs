//! Error types and Gen3-compatible exit codes (`0` clean, `1` finding/error, `3` unknown).

use std::fmt;

/// Clean verification or operation exit code.
pub const RC_CLEAN: i32 = 0;
/// Measured finding or user-correctable refusal exit code.
pub const RC_FINDING: i32 = 1;
/// Unknown / unreadable storage / unverifiable state exit code (owner ruling 11-07).
pub const RC_UNKNOWN: i32 = 3;

pub type Result<T> = std::result::Result<T, ChatError>;

#[derive(Debug)]
pub enum ChatError {
    Io(std::io::Error),
    Json(serde_json::Error),
    InvalidInput(String),
    Unauthorized(String),
    NotFound(String),
    Conflict(String),
    RedirectLoop(String),
    RedirectDepth(String),
    UnknownStorage(String),
    BadKey(String),
    SigningRequired(String),
    EvidenceRequired(String),
    MeldProtocol(String),
    FlushFault(String),
    KeyReused(String),
}

impl ChatError {
    /// Exit code matching Gen3 semantics (`1` for refusals/findings, `3` for unreadable/unknown storage).
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Io(_) | Self::UnknownStorage(_) | Self::BadKey(_) | Self::RedirectLoop(_) | Self::RedirectDepth(_) | Self::FlushFault(_) => RC_UNKNOWN,
            _ => RC_FINDING,
        }
    }
}

impl fmt::Display for ChatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (label, msg) = match self {
            Self::Io(e) => return write!(f, "io error: {e}"),
            Self::Json(e) => return write!(f, "json error: {e}"),
            Self::InvalidInput(m) => ("invalid input", m),
            Self::Unauthorized(m) => ("unauthorized", m),
            Self::NotFound(m) => ("not found", m),
            Self::Conflict(m) => ("conflict", m),
            Self::RedirectLoop(m) => ("DM redirect cycle", m),
            Self::RedirectDepth(m) => ("DM redirect depth exceeds bounded scan", m),
            Self::UnknownStorage(m) => ("unknown storage state", m),
            Self::BadKey(m) => ("bad key", m),
            Self::SigningRequired(m) => ("signing required", m),
            Self::EvidenceRequired(m) => ("evidence required", m),
            Self::MeldProtocol(m) => ("meld protocol error", m),
            Self::FlushFault(m) => ("flush fault", m),
            Self::KeyReused(m) => ("operation key reused with different payload", m),
        };
        write!(f, "{label}: {msg}")
    }
}

impl std::error::Error for ChatError {}
impl From<std::io::Error> for ChatError { fn from(e: std::io::Error) -> Self { Self::Io(e) } }
impl From<serde_json::Error> for ChatError { fn from(e: serde_json::Error) -> Self { Self::Json(e) } }
