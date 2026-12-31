
use crate::sqlite_store::{read_job_rows, JOB_SELECT};
use crate::store::{JobRecord, StoreSnapshot};
use crate::FabError;
use rusqlite::{params, Connection, OpenFlags, Rows, Statement};
use std::collections::BTreeSet;
use std::path::Path;

/// What a page asks for. `since` and the stamp of `after` are seconds, as `finished_jobs.stamp` is: when the job ended,
/// or when it was submitted where no result row says (retention removes those past job.result_retention_min).
pub(crate) struct Ask<'a> {
    pub project: &'a str,
    pub repo: Option<&'a str>,
    pub state: Option<String>,
    pub since: i64,
    pub after: Option<(i64, String)>,
}

fn said(e: impl std::fmt::Display) -> FabError { FabError::internal(format!("read finished jobs: {e}")) }

fn head(rows: &mut Rows<'_>) -> Result<Option<(i64, String)>, FabError> {
    rows.next().map_err(said)?.map(|r| Ok((r.get(0)?, r.get(1)?))).transpose().map_err(|e: rusqlite::Error| said(e))
}

/// Every job of every project that ended on `node` since `since` (seconds), for what fab itself reads of a computer
/// (engine::drive_wear); no page and no grant.
pub(crate) fn on_node_since(db: &Path, root: &Path, node: &str, since: i64, mut visit: impl FnMut(JobRecord)) -> Result<(), FabError> {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(said)?;
    let ids: Vec<(String, String)> = conn.prepare("SELECT project_id, job_id FROM finished_jobs WHERE node=?1 AND stamp>=?2")
        .and_then(|mut st| st.query_map(params![node, since], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()).map_err(said)?;
    let mut one = conn.prepare(&format!("{JOB_SELECT} WHERE j.project_id=?1 AND j.job_id=?2")).map_err(said)?;
    for (project, job_id) in ids {
        let mut snap = StoreSnapshot::new("", 0, String::new());
        read_job_rows(&conn, one.query(params![project, job_id]).map_err(said)?, root, &mut snap).map_err(said)?;
        if let Some(job) = snap.jobs.remove(&job_id) { visit(job); }
    }
    Ok(())
}

/// Hand `visit` every finished job of the ask, newest first (stamp down, job id up), of the repos `may_read` keeps of
/// those the project's rows name, until it answers false. True: it did, and that job is left for the next page.
pub(crate) fn walk(
    db: &Path,
    root: &Path,
    ask: &Ask<'_>,
    may_read: impl FnOnce(&mut BTreeSet<String>) -> Result<(), FabError>,
    mut visit: impl FnMut(i64, JobRecord) -> Result<bool, FabError>,
) -> Result<bool, FabError> {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(said)?;
    conn.execute_batch("BEGIN").map_err(said)?; // one committed state for the whole page
    let groups: Vec<(String, String, String)> = conn
        .prepare("SELECT DISTINCT repo_id, executor_id, node FROM finished_counts WHERE project_id=?1")
        .and_then(|mut st| st.query_map([ask.project], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect())
        .map_err(said)?;
    let mut repos: BTreeSet<String> = groups.iter().map(|g| g.0.clone()).filter(|r| ask.repo.is_none_or(|asked| asked == r)).collect();
    may_read(&mut repos)?;
    let (stamp, id) = ask.after.clone().unwrap_or((i64::MAX, String::new()));
    let groups: Vec<_> = groups.into_iter().filter(|g| repos.contains(&g.0)).collect();
    let mut seeks: Vec<Statement<'_>> = groups.iter()
        .map(|_| conn.prepare("SELECT stamp, job_id FROM finished_jobs INDEXED BY finished_jobs_recent
            WHERE project_id=?1 AND repo_id=?2 AND executor_id=?3 AND node=?4 AND stamp>=?5 AND stamp<=?6
              AND (stamp<?6 OR job_id>?7) AND (?8 IS NULL OR state=?8) ORDER BY stamp DESC, job_id ASC"))
        .collect::<Result<_, _>>()
        .map_err(said)?;
    let mut rows = Vec::new();
    for (seek, (repo, executor, node)) in seeks.iter_mut().zip(&groups) {
        rows.push(seek.query(params![ask.project, repo, executor, node, ask.since, stamp, id, ask.state]).map_err(said)?);
    }
    let mut heads = rows.iter_mut().map(head).collect::<Result<Vec<_>, _>>()?;
    let mut one = conn.prepare(&format!("{JOB_SELECT} WHERE j.project_id=?1 AND j.job_id=?2")).map_err(said)?;
    loop {
        let newest = heads.iter().enumerate()
            .filter_map(|(i, h)| h.as_ref().map(|(stamp, id)| (*stamp, std::cmp::Reverse(id), i)))
            .max();
        let Some((stamp, std::cmp::Reverse(job_id), i)) = newest else { return Ok(false) };
        let job_id = job_id.clone();
        let mut snap = StoreSnapshot::new("", 0, String::new());
        read_job_rows(&conn, one.query(params![ask.project, job_id]).map_err(said)?, root, &mut snap).map_err(said)?;
        let job = snap.jobs.remove(&job_id).ok_or_else(|| said(format!("job {job_id} has a finished row and no job row")))?;
        if !visit(stamp, job)? {
            return Ok(true);
        }
        heads[i] = head(&mut rows[i])?;
    }
}
