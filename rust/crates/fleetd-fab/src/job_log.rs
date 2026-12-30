//! A job's log followed on a `job.wait.mux` stream: a `log` frame is answered once the log holds bytes past its
//! offset or its job ended.
//!
//! The run's own session copies its node's log here as it grows (node_runner `_fab_stream`), so a follower costs its node
//! nothing: what is watched is the copy, and what is asked besides is whether that session still brings it.

use crate::engine::JobEngine;
use crate::store::JobRecord;
use crate::{FabConfig, FabError};
use fleetd_infra::joblog;
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How often a followed log is looked at: a stat of one file here, without the store.
pub(crate) const LOOK: Duration = Duration::from_millis(250);
/// How long a run may stand without a session before its log is called unread: one that just ended is being closed.
const CLOSING: Duration = Duration::from_secs(3);

/// The attempt whose log `job`'s is now, and its file. The job's own log_path is what its last ended attempt left: after a
/// requeue it names the dead attempt, so the attempt that runs now is read by its own name, and one that ended by it
/// wherever that file is here.
pub(crate) fn source(cfg: &FabConfig, job: &JobRecord) -> (Option<String>, Option<PathBuf>) {
    let own = job.current_attempt_id.as_ref()
        .map(|att| (Some(att.clone()), Some(cfg.data_dir.join("results").join(&job.job_id).join(format!("{att}.log")))))
        .filter(|(_, p)| job.state.is_live() || p.as_ref().is_some_and(|p| joblog::exists(p)));
    own.unwrap_or_else(|| {
        let path = job.log_path.as_deref().filter(|p| !p.is_empty()).map(PathBuf::from);
        (path.as_ref().and_then(|p| p.file_stem()).map(|s| s.to_string_lossy().into_owned()), path)
    })
}

/// The log of the attempt `asked` of `job`: one that a restart or a lost node ended is kept beside the newest one's for as long
/// as the job's result is. Another name is refused with the attempts that have a log here.
pub(crate) fn of_attempt(cfg: &FabConfig, job: &JobRecord, asked: &str) -> Result<PathBuf, FabError> {
    let path = crate::path_segment(asked).ok().map(|a| cfg.data_dir.join("results").join(&job.job_id).join(format!("{a}.log")));
    path.filter(|p| joblog::exists(p)).ok_or_else(|| {
        let mut have = earlier(cfg, job, None);
        have.extend(source(cfg, job).0.filter(|a| !have.contains(a)));
        FabError::not_found(format!("no log of attempt {asked:?} of job {} is kept here; it has one of: {}", job.job_id, if have.is_empty() { "none".to_owned() } else { have.join(", ") }))
    })
}

/// The ended attempts of `job` before the one that is `shown`, or with None all, whose logs are here: the oldest first.
pub(crate) fn earlier(cfg: &FabConfig, job: &JobRecord, shown: Option<&str>) -> Vec<String> {
    let dir = cfg.data_dir.join("results").join(&job.job_id);
    job.extra.get(crate::engine::ATTEMPT_HISTORY_KEY).and_then(Value::as_array).into_iter().flatten()
        .filter_map(|row| row.get("attempt").and_then(Value::as_str))
        .take_while(|a| Some(*a) != shown)
        .filter(|a| joblog::exists(&dir.join(format!("{a}.log"))))
        .map(str::to_owned).collect()
}

/// The bytes of the log at `path` from `from` on, at most `most`, and its size; None where there is no file.
fn page(path: &Path, from: u64, most: usize) -> std::io::Result<Option<(Vec<u8>, u64)>> {
    let Some(mut file) = joblog::open(path)? else { return Ok(None) };
    let mut bytes = Vec::new();
    if file.len() > from {
        file.seek(SeekFrom::Start(from))?;
        (&mut file).take(most as u64).read_to_end(&mut bytes)?;
    }
    let size = file.len().max(from.min(file.len()) + bytes.len() as u64);
    Ok(Some((bytes, size)))
}

/// One held read of a log.
pub(crate) struct LogWait {
    offset: u64,
    /// The attempt the caller's offset counts in; None at its first ask.
    attempt: Option<String>,
    /// The caller was told that the log cannot be read, and is not told so again until that changes.
    told: bool,
    unheld: Option<Instant>,
    /// The job as the last turn that took the store read it.
    pub(crate) job: Option<JobRecord>,
}

impl LogWait {
    pub(crate) fn asked(frame: &Value) -> Result<Self, FabError> {
        Ok(Self {
            offset: frame.get("offset").and_then(Value::as_u64).ok_or_else(|| FabError::bad_request("a log frame names the offset it follows from"))?,
            attempt: frame.get("attempt").and_then(Value::as_str).filter(|a| !a.is_empty()).map(str::to_owned),
            told: frame.get("unread").and_then(Value::as_bool) == Some(true),
            unheld: None, job: None,
        })
    }

    /// The answer there is now, or None to wait on. `over`: its time is up, so it is answered as it stands.
    pub(crate) fn look(&mut self, engine: &JobEngine, cfg: &FabConfig, over: bool) -> Option<Result<Value, FabError>> {
        let job = self.job.as_ref()?;
        let ended = job.state.is_terminal();
        let (attempt, path) = source(cfg, job);
        // An offset counts in one attempt's log: the job's next attempt is read from its start.
        let moved = self.attempt.is_some() && attempt.is_some() && self.attempt != attempt;
        let from = if moved { 0 } else { self.offset };
        let most = if cfg.log_page_bytes == 0 { crate::DEFAULT_LOG_PAGE_BYTES } else { cfg.log_page_bytes };
        let (bytes, total, mut unread) = match path.as_deref().map(|p| page(p, from, most)) {
            Some(Ok(Some((bytes, total)))) => (bytes, total, None),
            // An empty end would say that the job printed nothing.
            Some(Ok(None)) if ended => return Some(Err(FabError::not_found(format!("no log of job {} is kept here", job.job_id)))),
            None | Some(Ok(None)) => (Vec::new(), 0, None),
            Some(Err(e)) if ended => return Some(Err(e.into())),
            Some(Err(e)) => (Vec::new(), 0, Some(format!("its copy here: {e}"))),
        };
        let next = from + bytes.len() as u64;
        let whole = ended && unread.is_none() && next >= total;
        if bytes.is_empty() && !ended && unread.is_none() {
            let why = job.current_attempt_id.as_deref().filter(|_| job.state == crate::store::JobState::Running).and_then(|a| engine.log_unread(a));
            match why {
                Some(why) => { if self.unheld.get_or_insert_with(Instant::now).elapsed() >= CLOSING || self.told || over { unread = Some(why); } }
                None => self.unheld = None,
            }
        }
        let unknown = job.state == crate::store::JobState::Unknown; // nobody knows whether it runs: no wait would tell
        if bytes.is_empty() && !whole && !over && !unknown && unread.is_some() == self.told { return None; }
        let mut said = json!({
            "text": crate::base64_encode(&bytes), "offset": from, "next": next, "total": total, "attempt": attempt,
            "state": job.state, "ended": whole,
        });
        if let Some(why) = unread { said["unread"] = json!(why); }
        if whole {
            said["earlier_attempts"] = json!(earlier(cfg, job, said["attempt"].as_str()));
            said["job"] = crate::server::job_doc(job);
        }
        Some(Ok(said))
    }
}
