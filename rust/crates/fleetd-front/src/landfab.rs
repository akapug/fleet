//! The front links both duties, so it is the one place that joins them, as it joins the conflict door
//! (crate::landtell).

use fleetd_fab::sqlite_store::read_jobs;
use fleetd_fab::store::{JobRecord, JobState};
use fleetd_gates::land::lander::Settings;
use fleetd_gates::land::ports::LaneReceipts;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const FOLDED: &str = "--modules";
pub(crate) const FAB_SPEC_KEY: &str = "current";
const TEST_KIND: &str = "TEST";

struct FabJobs { fab_home: PathBuf }

pub fn receipts(fab_home: &Path) -> Arc<dyn LaneReceipts> { Arc::new(FabJobs { fab_home: fab_home.to_path_buf() }) }

impl FabJobs {
    fn jobs(&self) -> Option<(Settings, Vec<JobRecord>)> {
        let settings = Settings::read(&self.fab_home);
        let jobs = read_jobs(settings.fabd_root.as_ref()?, settings.fabd_record_max_bytes).ok()?;
        Some((settings, jobs))
    }
}

fn module_word(word: &str) -> bool {
    !word.is_empty() && word.split('.').all(|part| {
        let mut chars = part.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn extra_str<'a>(job: &'a JobRecord, key: &str) -> Option<&'a str> { job.extra.get(key).and_then(Value::as_str) }

fn cover(job: &JobRecord, trees: &[String], runner: &[String]) -> Option<Vec<String>> {
    if extra_str(job, "kind") != Some(TEST_KIND) || job.state != JobState::Succeeded || job.exit_code != Some(0)
        || !extra_str(job, "tree").is_some_and(|t| trees.iter().any(|want| want == t))
        || job.extra.get("isolated_home").and_then(Value::as_bool) != Some(true) || runner.is_empty()
    { return None; }
    let names: Vec<String> = match job.command.strip_prefix(runner)? {
        [flag, folded] if flag == FOLDED => folded.split_whitespace().map(str::to_owned).collect(),
        words => words.to_vec(),
    };
    (!names.is_empty() && names.iter().all(|n| module_word(n))).then_some(names)
}

impl LaneReceipts for FabJobs {
    fn ran(&self, _repo: &Path, trees: &[String]) -> Option<Vec<String>> {
        let (settings, mut jobs) = self.jobs()?;
        jobs.sort_by_key(|job| std::cmp::Reverse(job.created_ms));
        let mut ran: Vec<String> = jobs.iter().take(settings.receipts_scan).filter_map(|job| cover(job, trees, &settings.receipts_runner)).flatten().collect();
        ran.sort();
        ran.dedup();
        Some(ran)
    }

    fn gate_cpu_s(&self, _repo: &Path, head: &str) -> Option<f64> {
        let (_, jobs) = self.jobs()?;
        let served: Vec<&JobRecord> = jobs.iter().filter(|j| j.extra.get("serves").and_then(|s| s.get("land")).and_then(|l| l.get("head")).and_then(Value::as_str) == Some(head)).collect();
        if served.is_empty() || served.iter().any(|job| !job.state.is_terminal()) { return None; }
        let cpus: Option<Vec<f64>> = served.iter().map(|j| j.extra.get("cpu_s").and_then(Value::as_f64).filter(|c| c.is_finite() && *c >= 0.0)).collect();
        let total_ms = cpus?.iter().sum::<f64>() * 1000.0;
        total_ms.is_finite().then(|| total_ms.round() / 1000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    #[test]
    fn a_module_word_is_a_dotted_identifier() {
        assert!(module_word("tests.test_a"));
        assert!(module_word("tests.test_pieces.Case.test_x"));
        assert!(!module_word("tests..a"));
        assert!(!module_word("-k"));
        assert!(!module_word("tests/test_a.py"));
    }

    fn sample_job(command: Vec<String>, extra: BTreeMap<String, Value>) -> JobRecord {
        JobRecord {
            job_id: "job_1".into(),
            project: "proj".into(),
            repo: "repo".into(),
            submitted_by: "seat".into(),
            command,
            workdir: None,
            env: BTreeMap::new(),
            state: JobState::Succeeded,
            min_cores: 1,
            max_cores: 1,
            allocated_cores: 1,
            pin_host: None,
            strict: false,
            exclude_hosts: Vec::new(),
            land_priority: false,
            priority: "normal".into(),
            scratch_bytes: 0,
            assigned_host: Some("node1".into()),
            current_attempt_id: None,
            attempt_count: 1,
            exit_code: Some(0),
            log_path: None,
            artifacts: Vec::new(),
            created_ms: 1_000,
            queued_ms: 1_000,
            deadline_ms: None,
            timeout_secs: 60,
            requeue_count: 0,
            reserved_cpus: Vec::new(),
            updated_ms: 2_000,
            finished_ms: Some(2_000),
            displaced_by: None,
            expected_wall_ms: None,
            revision: 1,
            extra,
        }
    }

    #[test]
    fn hardening_cover_rejects_empty_runner() {
        let mut extra = BTreeMap::new();
        extra.insert("kind".into(), json!(TEST_KIND));
        extra.insert("tree".into(), json!("tree_a"));
        extra.insert("isolated_home".into(), json!(true));
        let job = sample_job(vec!["tests.test_a".into()], extra);
        assert!(
            cover(&job, &["tree_a".into()], &[]).is_none(),
            "empty runner must not fail open and match arbitrary commands"
        );
    }
}
