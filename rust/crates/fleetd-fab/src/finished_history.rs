//! Transactional, repo-keyed finished-job status history SQL & normalization (`fabd/finished.py`).
//!
//! Gen3 source: `fabd/finished.py` at `4eb323f0e9` (119 lines).

use crate::store::{classify_failure, FailureClass, FAILURE_CLASS_KEY};
use serde_json::Value;
use std::cmp::Ordering;
use std::fmt::Write;

const SOURCE_SQL: &str = "\
SELECT j.project_id, j.job_id, j.repo_id, j.state, \
COALESCE(e.executor_id,'') AS executor_id, \
COALESCE(j.selected_node_id,'') AS node, e.effect_key, \
r.exit_code, r.reason, r.finished_at, \
COALESCE(r.finished_at,s.created_at) AS stamp, \
COALESCE(CAST(r.exit_code AS TEXT),LOWER(j.state)) AS word \
FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id \
LEFT JOIN effects e ON e.project_id=j.project_id AND e.job_id=j.job_id \
 AND e.effect_key=(SELECT effect_key FROM effects x \
  WHERE x.project_id=j.project_id AND x.job_id=j.job_id \
    AND x.executor_id NOT IN ('forge','forge-land') \
  ORDER BY effect_key LIMIT 1) \
LEFT JOIN job_results r ON r.project_id=j.project_id AND r.job_id=j.job_id \
WHERE j.state IN ('SUCCEEDED','FAILED','CANCELLED')";

const BUCKET_COLS: &str = "project_id,repo_id,executor_id,node,word";
const SOURCE_TABLES: [&str; 4] = ["jobs", "job_specs", "effects", "job_results"];
const ROW_COLUMNS: &[&str] = &[
    "project_id", "job_id", "repo_id", "state", "executor_id", "node",
    "effect_key", "exit_code", "reason", "finished_at", "stamp", "word",
];

pub fn trigger_names() -> Vec<String> {
    ["finished_count_add", "finished_count_drop"].into_iter().map(str::to_owned)
        .chain(SOURCE_TABLES.into_iter().flat_map(|t| ["insert", "delete", "update"].into_iter().map(move |a| format!("finished_{t}_{a}"))))
        .collect()
}

pub fn schema_sql() -> String {
    let match_old = BUCKET_COLS.split(',').map(|k| format!("{k}=OLD.{k}")).collect::<Vec<_>>().join(" AND ");
    let mut sql = String::from(
        "CREATE TABLE finished_jobs (\n\
         project_id TEXT NOT NULL, job_id TEXT NOT NULL, repo_id TEXT NOT NULL,\n\
         state TEXT NOT NULL, executor_id TEXT NOT NULL, node TEXT NOT NULL,\n\
         effect_key TEXT, exit_code INTEGER, reason TEXT, finished_at INTEGER,\n\
         stamp INTEGER NOT NULL, word TEXT NOT NULL,\n\
         PRIMARY KEY(project_id,job_id)\n\
        );\n\
        CREATE INDEX finished_jobs_recent\n\
         ON finished_jobs(project_id,repo_id,executor_id,node,stamp DESC,job_id ASC);\n\
        CREATE TABLE finished_counts (\n\
         project_id TEXT NOT NULL, repo_id TEXT NOT NULL, executor_id TEXT NOT NULL,\n\
         node TEXT NOT NULL, word TEXT NOT NULL, n INTEGER NOT NULL CHECK(n>=0),\n\
         PRIMARY KEY(project_id,repo_id,executor_id,node,word)\n\
        ) WITHOUT ROWID;\n",
    );
    let _ = write!(
        sql,
        "INSERT INTO finished_jobs {SOURCE_SQL};\n\
         INSERT INTO finished_counts SELECT {BUCKET_COLS},COUNT(*) FROM finished_jobs GROUP BY {BUCKET_COLS};\n\
         CREATE TRIGGER finished_count_add AFTER INSERT ON finished_jobs BEGIN\n\
         INSERT INTO finished_counts VALUES (NEW.project_id,NEW.repo_id,NEW.executor_id,NEW.node,NEW.word,1)\n\
         ON CONFLICT({BUCKET_COLS}) DO UPDATE SET n=n+1;\nEND;\n\
         CREATE TRIGGER finished_count_drop AFTER DELETE ON finished_jobs BEGIN\n\
         UPDATE finished_counts SET n=n-1 WHERE {match_old};\n\
         DELETE FROM finished_counts WHERE n=0 AND {match_old};\nEND;\n"
    );
    for table in SOURCE_TABLES {
        for (action, refs) in [("INSERT", &["NEW"][..]), ("DELETE", &["OLD"][..]), ("UPDATE", &["OLD", "NEW"][..])] {
            let name = format!("finished_{table}_{}", action.to_ascii_lowercase());
            let keys = refs.iter().map(|r| format!("({r}.project_id,{r}.job_id)")).collect::<Vec<_>>().join(",");
            let _ = write!(
                sql,
                "CREATE TRIGGER {name} AFTER {action} ON {table} BEGIN\n\
                 DELETE FROM finished_jobs WHERE (project_id,job_id) IN ({keys});\n\
                 INSERT INTO finished_jobs {SOURCE_SQL} AND (j.project_id,j.job_id) IN ({keys});\nEND;\n"
            );
        }
    }
    sql
}

pub fn rollback_sql() -> String {
    let mut lines: Vec<String> = trigger_names().into_iter().rev().map(|n| format!("DROP TRIGGER {n};")).collect();
    lines.push("DROP TABLE finished_counts;".into());
    lines.push("DROP TABLE finished_jobs;".into());
    lines.join("\n") + "\n"
}

pub fn census_query_sql(where_clause: &str) -> String {
    format!(
        "SELECT json_group_array(json_object('executor_id',executor_id,'node',node,'word',word,'n',n)) \
         FROM (SELECT executor_id,node,word,SUM(n) AS n FROM finished_counts f WHERE 1{where_clause} \
         GROUP BY executor_id,node,word)"
    )
}

pub fn rows_query_sql(where_clause: &str) -> String {
    let cols = ROW_COLUMNS.iter().map(|c| format!("'{c}',t.{c}")).collect::<Vec<_>>().join(",");
    let row_json = format!(
        "json_object({cols},'fleet',pf.fleet,'name',pf.name,'failure_class',\
         CASE WHEN t.state='FAILED' AND json_valid(CAST(s.spec AS TEXT)) \
         THEN json_extract(CAST(s.spec AS TEXT),'$.gen5.failure_class') END)"
    );
    format!(
        "SELECT json_group_array({row_json}) FROM (\
         SELECT f.*,ROW_NUMBER() OVER (PARTITION BY f.executor_id,f.node \
         ORDER BY f.stamp DESC,f.project_id,f.job_id) AS rn \
         FROM (SELECT DISTINCT project_id,repo_id,executor_id,node FROM finished_counts f WHERE 1{where_clause}) b \
         JOIN finished_jobs f ON f.rowid IN (SELECT x.rowid FROM finished_jobs x \
         WHERE x.project_id=b.project_id AND x.repo_id=b.repo_id AND x.executor_id=b.executor_id \
         AND x.node=b.node ORDER BY x.stamp DESC,x.job_id ASC LIMIT ?)) t \
         LEFT JOIN jobs j ON j.project_id=t.project_id AND j.job_id=t.job_id \
         LEFT JOIN job_specs s ON s.project_id=t.project_id AND s.job_id=t.job_id \
         LEFT JOIN operations o ON o.project_id=j.project_id AND o.op_id=j.op_id \
         LEFT JOIN principal_fleets pf ON pf.principal_id=o.principal_id \
         WHERE t.rn<=?"
    )
}

fn blank_fields_to_null(rows: &mut [Value]) {
    for row in rows {
        if let Some(m) = row.as_object_mut() {
            for key in ["executor_id", "node"] {
                if m.get(key).and_then(Value::as_str) == Some("") { m.insert(key.into(), Value::Null); }
            }
        }
    }
}
fn str_field<'a>(row: &'a Value, key: &str) -> &'a str { row.get(key).and_then(Value::as_str).unwrap_or("") }

/// gen3 sorts census rows by `repr((executor_id, node, word))`: `None` renders as
/// `None`, which sorts AFTER every quoted string, and strings compare by value.
/// Element-wise with null-last per field reproduces that order for ledger values.
fn cmp_nullable_str(a: &Value, b: &Value, key: &str) -> Ordering {
    match (a.get(key).and_then(Value::as_str), b.get(key).and_then(Value::as_str)) {
        (None, None) => Ordering::Equal, (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less, (Some(x), Some(y)) => x.cmp(y),
    }
}

pub fn normalize_and_sort_census(rows: &mut [Value]) {
    blank_fields_to_null(rows);
    rows.sort_by(|a, b| cmp_nullable_str(a, b, "executor_id").then_with(|| cmp_nullable_str(a, b, "node")).then_with(|| cmp_nullable_str(a, b, "word")));
}

pub fn normalize_and_sort_rows(rows: &mut [Value]) {
    blank_fields_to_null(rows);
    for row in rows.iter_mut() {
        if let Some(m) = row.as_object_mut() {
            if m.get("state").and_then(Value::as_str) == Some("FAILED") {
                let recorded = m
                    .get(FAILURE_CLASS_KEY)
                    .and_then(Value::as_str)
                    .and_then(FailureClass::parse);
                let fc = recorded.unwrap_or_else(|| {
                    let exit_code = m
                        .get("exit_code")
                        .and_then(Value::as_i64)
                        .and_then(|c| i32::try_from(c).ok());
                    let reason = m.get("reason").and_then(Value::as_str);
                    classify_failure(exit_code, reason)
                });
                m.insert(FAILURE_CLASS_KEY.to_owned(), Value::String(fc.as_str().to_owned()));
            } else {
                m.remove(FAILURE_CLASS_KEY);
            }
        }
    }
    rows.sort_by(|a, b| {
        b.get("stamp").and_then(Value::as_i64).unwrap_or(0).cmp(&a.get("stamp").and_then(Value::as_i64).unwrap_or(0))
            .then_with(|| str_field(a, "project_id").cmp(str_field(b, "project_id")))
            .then_with(|| str_field(a, "job_id").cmp(str_field(b, "job_id")))
    });
}
