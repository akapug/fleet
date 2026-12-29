
use crate::argv::{self, task_usage, TASK_FLAGS};
use crate::clock;
use crate::duetruth;
use crate::legacy;
use crate::record::{closed, f, s, Record, Row};
use crate::text::repr;
use crate::union::Rows;
use crate::verbs::{flag, leg_flags, switch, tagged_project, Say};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// One scope's burn figures over a span: the counts `fab task burn` answers.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct Figures {
    open: u64,
    opened: u64,
    ended: u64,
    self_closes: u64,
    expert_closes: u64,
    closes_waiting_on_lead: u64,
    closes_look_first: u64,
    ends_look_owed: u64,
    ends_waiting_for_event: u64,
    ends_reopened: u64,
    /// Ended rows by the seat that ended them, most first, then by name.
    by: Vec<(String, u64)>,
}

impl Figures {
    fn ended_by(&mut self, who: &str) {
        for (name, n) in self.by.iter_mut() {
            if name == who {
                *n += 1;
                return;
            }
        }
        self.by.push((who.to_owned(), 1));
    }

    pub fn open(&self) -> u64 {
        self.open
    }

    /// Rows filed inside the span, open or ended.
    pub fn opened(&self) -> u64 {
        self.opened
    }

    /// Rows ended inside the span, by the close instant this count reads.
    pub fn ended(&self) -> u64 {
        self.ended
    }
}

/// Fold native task rows once into burn figures over `[now - span, now]`.
pub fn snapshot_rows<'a>(
    rows: impl Iterator<Item = &'a Row>,
    now: f64,
    span: f64,
    scope: Option<&str>,
    owners: &[String],
    root: Option<&std::path::Path>,
) -> Figures {
    let mut fig = Figures::default();
    for row in rows {
        if let Some(name) = scope {
            if project_of(row) != name {
                continue;
            }
        }
        count(row, now, span, owners, root, &mut fig);
    }
    fig.by.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    fig
}

/// One-pass burn figures over the native rows that speak for their id and the routed ones, as `fab task list` reads
/// them — the same population `health::snapshot_record` reads, so the open count is the task list's and the console
/// page's own.
///
/// A closed native row is slimmed in the fold (`record::slim_closed_row` keeps `closed.at` but strips `closed.by`
/// and `closed.self_close`); the by-whom and self-close counts need the full row, so the closed ones among the rows
/// this pass will count are rehydrated in ONE cold read (`Record::full_batch`), not per row.
pub(crate) fn snapshot_record(record: &Record, routed: &Rows, now: f64, span: f64, scope: Option<&str>) -> Figures {
    let owners = crate::owner::owner_names(&record.settings);
    snapshot_rows(prepared(record, routed, now, span).iter(), now, span, scope, &owners, Some(record.root()))
}

/// The rows ONE pass of this count reads: the native rows that speak for their id, and the routed ones beside them.
/// The native rows closed inside the span are rehydrated in ONE cold read (`Record::full_batch`), not per row, because
/// the slim fold keeps `closed.at` but strips `closed.by` and `closed.self_close`. [`count`] reads those two for no
/// older close, so the older rows stay on disk: reading them all kept 36 MB in the cold-row cache. A cold read that fails leaves the slim row in
/// place (its `at` still counts the end). Goals are in the population (`health::snapshot_rows` counts them), so their
/// closes are rehydrated too.
/// native-only: the burn-down counts the same population health reads: native rows that speak for their id beside the routed ones, over an arbitrary span; the routed rows come from the union's own fold, and the native ones from the record's own scan
fn prepared(record: &Record, routed: &Rows, now: f64, span: f64) -> Vec<Row> {
    let native = record.records().filter(|row| legacy::pick(Some(*row), routed.get(s(row, "id"))) == legacy::Home::Native);
    let beside = legacy::routed(routed, record).map(|(_, row)| row).filter(|row| !legacy::continued(row));
    let mut rows: Vec<Row> = native.chain(beside).cloned().collect();
    // Collect (row index, id) for the cold closed rows, so `full_batch`'s answer (indexed by position in
    // `cold_ids`) lands on the right row — `rows` iterates a HashMap, so its order is not the cold list's.
    let cold: Vec<(usize, String)> = rows.iter().enumerate()
        .filter(|(_, row)| record.is_cold(s(row, "id")) && closed(row) && !s(row, "state").is_empty())
        .filter(|(_, row)| duetruth::closed_at(row).is_some_and(|at| now - at <= span))
        .map(|(i, row)| (i, s(row, "id").to_owned()))
        .collect();
    if !cold.is_empty() {
        let ids: Vec<&str> = cold.iter().map(|(_, id)| id.as_str()).collect();
        if let Ok(full) = record.full_batch(&ids) {
            for (cold_idx, &(row_idx, _)) in cold.iter().enumerate() {
                if let Some(Some(full_row)) = full.get(cold_idx) {
                    if closed(full_row) && !s(full_row, "state").is_empty() {
                        rows[row_idx] = full_row.clone();
                    }
                }
            }
        }
    }
    let today = crate::custodyserve::Today::of(record.root());
    rows.iter_mut().for_each(|row| today.row(row));
    rows
}

pub fn snapshot_by_project(record: &Record, routed: &Rows, now: f64, span: f64) -> BTreeMap<String, Figures> {
    let owners = crate::owner::owner_names(&record.settings);
    let mut out: BTreeMap<String, Figures> = BTreeMap::new();
    for row in prepared(record, routed, now, span).iter() {
        count(row, now, span, &owners, Some(record.root()), out.entry(project_of(row).to_owned()).or_default());
    }
    for fig in out.values_mut() {
        fig.by.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    }
    out
}

/// [`snapshot_by_project`] read through the resident fold `fab task burn` itself reads: the same record refresh, the
/// same routed union, in one lock each, so the watch never opens a second ledger of its own.
pub fn per_project(tasks: &crate::Tasks, now: f64, span: f64) -> Result<BTreeMap<String, Figures>, String> {
    let st = crate::settings::Settings::load(tasks.root())?;
    let routed = tasks.union_rows(&st)?;
    tasks.with_record(|record| {
        record.refresh()?;
        Ok(snapshot_by_project(record, routed.as_ref(), now, span))
    })
}

/// `fab task burn --since TIME [--json]`: the burn-down in one call.
pub(crate) fn command(record: &Record, mut say: Say, args: &[String], union: Option<&Result<std::sync::Arc<Rows>, String>>) -> Say {
    let (fields, words) = match argv::take(args, &TASK_FLAGS) {
        Ok(taken) => taken,
        Err(e) => return say.fail(2, &format!("fab task burn: {e}")),
    };
    let mut foreign: Vec<&String> = fields.keys().filter(|k| !leg_flags("burn").contains(&k.as_str())).collect();
    foreign.sort();
    if !foreign.is_empty() {
        let named: Vec<String> = foreign.iter().map(|k| format!("--{}", k.replace('_', "-"))).collect();
        let be = if foreign.len() == 1 { "is" } else { "are" };
        return say.fail(2, &format!("fab task burn: {} {be} not read by this verb\n{}", named.join(", "), task_usage()));
    }
    if let Some(stray) = words.iter().find(|w| w.starts_with('-')) {
        return say.fail(2, &format!("fab task burn: unknown flag {stray}\n{}", task_usage()));
    }
    if let Some(word) = words.first() {
        return say.fail(2, &format!("fab task burn: unexpected {}\n{}", repr(word), task_usage()));
    }
    let Some(span_text) = crate::verbs::flag(&fields, "since") else {
        return say.fail(2, &format!("fab task burn: --since wants a span (NNs/NNm/NNh/NNd)\n{}", task_usage()));
    };
    let Some(span) = clock::parse_duration(span_text) else {
        return say.fail(2, &format!("fab task burn: --since {span_text} is not a span (want NNs/NNm/NNh/NNd, more than zero)\n{}", task_usage()));
    };
    let routed = match union {
        Some(Ok(rows)) => rows,
        Some(Err(why)) => return say.fail(2, &format!("fab task burn: the canonical task fold is UNKNOWN: {why}")),
        None => return say.fail(2, "fab task burn: this record is not bound to a task fold, so the count is UNKNOWN"),
    };
    let now = clock::now();
    let scope = flag(&fields, "project");
    let today = crate::custodyserve::Today::of(record.root());
    let scope = scope.map(|p| today.name(p));
    let fig = snapshot_record(record, routed, now, span as f64, scope);
    let scope_name = scope.unwrap_or("all projects");
    if switch(&fields, "json") {
        emit(&mut say, json_figures(&fig, span as f64, scope_name));
    } else {
        say.out(&block(scope_name, &fig, span as f64));
    }
    say
}

/// Fold one row into the figures at `now` over a span ending now.
fn count(row: &Row, now: f64, span: f64, owners: &[String], root: Option<&std::path::Path>, fig: &mut Figures) {
    let native = !s(row, "state").is_empty();
    let created = if native { f(row, "created") } else { legacy::filed(row) }.unwrap_or(0.0);
    // Opened: every row's filing falls in the span, open or ended — a row opened and ended inside the span was
    // opened in it.
    if now - created <= span {
        fig.opened += 1;
    }
    if let Some(reopen_at) = row
        .get("reopened_wrong_end")
        .and_then(|r| r.get("at"))
        .and_then(Value::as_f64)
    {
        if now - reopen_at <= span {
            fig.ends_reopened += 1;
        }
    }
    if closed(row) {
        if crate::close_proposal::provisional_look_owed_at(row, now) {
            if crate::close_proposal::look_event_ready(row) {
                fig.ends_look_owed += 1;
            } else {
                fig.ends_waiting_for_event += 1;
            }
        }
        // Ended: the close instant, and who ended it. A native close carries `closed.by`; a routed one `closed_by`.
        let at = if native { duetruth::closed_at(row) } else { legacy::ended(row) };
        if let Some(at) = at.filter(|at| now - *at <= span) {
            let _ = at;
            fig.ended += 1;
            let who = if native {
                row.get("closed").and_then(|c| c.get("by")).and_then(Value::as_str).unwrap_or("").trim()
            } else {
                s(row, "closed_by").trim()
            };
            fig.ended_by(if who.is_empty() { "unknown" } else { who });
            // Self-close: the native record's own marker, stamped when a seat closes its own row in one call.
            if native && row.get("closed").and_then(|c| c.get("self_close")).is_some_and(|v| !v.is_null()) {
                fig.self_closes += 1;
            }
            if native && row.get("closed").and_then(|c| c.get("expert_confirm")).is_some_and(|v| !v.is_null()) {
                fig.expert_closes += 1;
            }
        }
        return;
    }
    // Open now.
    fig.open += 1;
    if crate::close_proposal::proposal_stands(row, now, root) {
        if let Some(proposal) = row.get("close_proposal").and_then(Value::as_object) {
            let at = proposal.get("at").and_then(Value::as_f64).unwrap_or(created);
            if now - at <= span {
                if crate::close_proposal::is_look_first_proposal(row, owners) {
                    fig.closes_look_first += 1;
                } else {
                    fig.closes_waiting_on_lead += 1;
                }
            }
        }
    }
}

/// The JSON of the burn figures. The `project` field names the scope: the project's name, or `null` for every project.
fn json_figures(fig: &Figures, span: f64, scope: &str) -> Value {
    let by: Vec<(String, u64)> = fig.by.clone();
    json!({
        "since_s": span,
        "project": if scope == "all projects" { Value::Null } else { Value::String(scope.to_owned()) },
        "open": fig.open,
        "opened": fig.opened,
        "ended": fig.ended,
        "self_closes": fig.self_closes,
        "expert_closes": fig.expert_closes,
        "closes_waiting_on_lead": fig.closes_waiting_on_lead,
        "closes_look_first": fig.closes_look_first,
        "ends_look_owed": fig.ends_look_owed,
        "ends_waiting_for_event": fig.ends_waiting_for_event,
        "ends_reopened": fig.ends_reopened,
        "ended_by": by.into_iter().map(|(name, n)| json!({"seat": name, "count": n})).collect::<Vec<_>>(),
    })
}

/// The block one call answers.
fn block(scope: &str, fig: &Figures, span: f64) -> String {
    let word = clock::span(span as u64);
    let ev_part = if fig.ends_waiting_for_event > 0 {
        format!(", waiting for event {}", fig.ends_waiting_for_event)
    } else {
        String::new()
    };
    let lf_part = if fig.closes_look_first > 0 {
        format!(", and {} more that must be looked at first", fig.closes_look_first)
    } else {
        String::new()
    };
    let mut out = format!(
        "fab task burn — {scope} — since {word}\nopen {}\nopened {word}: {}\nended {word}: {} (self-closes {}, expert-closes {}, look owed {}{ev_part})\ncloses waiting on lead {word}: {} waiting{lf_part} · ends opened again {word}: {}",
        fig.open,
        fig.opened,
        fig.ended,
        fig.self_closes,
        fig.expert_closes,
        fig.ends_look_owed,
        fig.closes_waiting_on_lead,
        fig.ends_reopened,
    );
    if !fig.by.is_empty() {
        out.push_str("\nended by:");
        for (name, n) in &fig.by {
            out.push_str(&format!("\n  {name}: {n}"));
        }
    }
    out
}

fn emit(say: &mut Say, value: Value) {
    let encoded = fleetd_infra::json::encode(&value).unwrap_or_default();
    say.out(&String::from_utf8_lossy(&encoded));
}

/// The project a row is tagged with, for the scoped reading `--project NAME` takes.
fn project_of(row: &Row) -> &str {
    tagged_project(row).unwrap_or("(no project)")
}