//! The map index's output structures: a hit, a source's record, and the three answers (`query`, `regions`, `trailhead`)
//! as they serialize and render.

use serde_json::{Map as JsonMap, Value as JsonValue};

use super::{boxmap, jfloat, jint, BUILDING, SCHEMA, STATE_BUILDING, STATE_NOT_SET_UP, STATE_TIMED_OUT};

// ---------------------------------------------------------------- Output Data Structures

#[derive(Clone)]
pub struct MapHit {
    pub kind: String,
    pub address: String,
    pub gist: String,
    pub source: String,
    pub drill: String,
    pub score: f64,
    pub ts: Option<f64>,
    pub project: Option<String>,
}

impl MapHit {
    pub fn to_json(&self) -> JsonValue {
        let mut m = JsonMap::new();
        m.insert("kind".into(), JsonValue::String(self.kind.clone()));
        m.insert("address".into(), JsonValue::String(self.address.clone()));
        m.insert("gist".into(), JsonValue::String(self.gist.clone()));
        m.insert("source".into(), JsonValue::String(self.source.clone()));
        m.insert("drill".into(), JsonValue::String(self.drill.clone()));
        // Emit integer when score is an exact integer (matching Python's int/float JSON).
        if self.score.fract() == 0.0 && self.score.abs() < (i64::MAX as f64) {
            m.insert("score".into(), jint(self.score as i64));
        } else {
            m.insert("score".into(), jfloat(self.score));
        }
        m.insert(
            "ts".into(),
            match self.ts {
                Some(t) if t.is_finite() => jfloat(t),
                _ => JsonValue::Null,
            },
        );
        m.insert(
            "project".into(),
            match &self.project {
                Some(p) => JsonValue::String(p.clone()),
                None => JsonValue::Null,
            },
        );
        JsonValue::Object(m)
    }
}

#[derive(Clone)]
pub struct SourceRecord {
    pub source: String,
    pub state: String,
    pub readable: bool,
    pub reason: Option<String>,
    pub count: Option<usize>,
    pub count_exact: bool,
    pub shown: usize,
    pub truncated: bool,
    pub elapsed_ms: i64,
    pub as_of: Option<f64>,
    pub hits: Vec<MapHit>,
    pub extra: JsonMap<String, JsonValue>,
}

impl SourceRecord {
    pub(super) fn ok(
        source: &str,
        count: usize,
        count_exact: bool,
        elapsed_ms: i64,
        as_of: Option<f64>,
        hits: Vec<MapHit>,
        reason: Option<String>,
    ) -> Self {
        Self {
            source: source.to_string(),
            state: "ok".to_string(),
            readable: true,
            reason,
            count: Some(count),
            count_exact,
            shown: 0,
            truncated: false,
            elapsed_ms,
            as_of,
            hits,
            extra: JsonMap::new(),
        }
    }

    pub(super) fn unknown(source: &str, state: &str, reason: String, elapsed_ms: i64) -> Self {
        Self {
            source: source.to_string(),
            state: state.to_string(),
            readable: false,
            reason: Some(reason),
            count: None,
            count_exact: true,
            shown: 0,
            truncated: false,
            elapsed_ms,
            as_of: None,
            hits: Vec::new(),
            extra: JsonMap::new(),
        }
    }

    pub(super) fn avail(source: &str, count: usize, elapsed_ms: i64) -> Self {
        Self {
            source: source.to_string(),
            state: "ok".to_string(),
            readable: true,
            reason: None,
            count: Some(count),
            count_exact: true,
            shown: count,
            truncated: false,
            elapsed_ms,
            as_of: None,
            hits: Vec::new(),
            extra: JsonMap::new(),
        }
    }

    pub fn to_json(&self) -> JsonValue {
        let mut m = JsonMap::new();
        m.insert("source".into(), JsonValue::String(self.source.clone()));
        m.insert("state".into(), JsonValue::String(self.state.clone()));
        m.insert("readable".into(), JsonValue::Bool(self.readable));
        m.insert(
            "reason".into(),
            match &self.reason {
                Some(r) => JsonValue::String(r.clone()),
                None => JsonValue::Null,
            },
        );
        m.insert(
            "count".into(),
            match self.count {
                Some(c) => jint(c as i64),
                None => JsonValue::Null,
            },
        );
        m.insert("count_exact".into(), JsonValue::Bool(self.count_exact));
        m.insert("shown".into(), jint(self.shown as i64));
        m.insert("truncated".into(), JsonValue::Bool(self.truncated));
        m.insert("elapsed_ms".into(), jint(self.elapsed_ms));
        m.insert(
            "as_of".into(),
            match self.as_of {
                Some(t) if t.is_finite() => jfloat(t),
                _ => JsonValue::Null,
            },
        );
        m.insert(
            "hits".into(),
            JsonValue::Array(self.hits.iter().map(MapHit::to_json).collect()),
        );
        m.extend(self.extra.clone());
        JsonValue::Object(m)
    }
}

pub fn header(r: &SourceRecord) -> String {
    if !r.readable {
        if r.state == STATE_BUILDING {
            return format!("{} {}", r.source, r.reason.as_deref().unwrap_or(BUILDING));
        }
        if r.state == STATE_NOT_SET_UP {
            return format!("{} not set up: {}", r.source, r.reason.as_deref().unwrap_or("nothing names it"));
        }
        if r.state == STATE_TIMED_OUT {
            return format!(
                "{} did not answer: {}",
                r.source,
                r.reason.as_deref().unwrap_or("out of budget")
            );
        }
        return format!(
            "{} UNKNOWN: {}",
            r.source,
            r.reason.as_deref().unwrap_or("not read")
        );
    }
    let c = r.count.unwrap_or(0);
    let n = format!("{c}{}", if r.count_exact { "" } else { "+" });
    if r.truncated && c > 0 {
        let extra = r
            .reason
            .as_deref()
            .map(|s| format!("; {s}"))
            .unwrap_or_default();
        return format!("{} {} (showing {}{})", r.source, n, r.shown, extra);
    }
    if let Some(reason) = &r.reason {
        return format!("{} {} ({})", r.source, n, reason);
    }
    format!("{} {}", r.source, n)
}

pub struct QueryResult {
    pub query: String,
    pub terms: Vec<String>,
    pub budget: usize,
    pub project: Option<String>,
    pub elapsed_ms: i64,
    pub error: Option<String>,
    pub region: Option<JsonValue>,
    pub sources: Vec<SourceRecord>,
    pub answered: Vec<String>,
    pub unanswered: Vec<(String, String, Option<String>)>,
    pub partial: bool,
}

impl QueryResult {
    pub fn to_json(&self) -> JsonValue {
        let mut m = JsonMap::new();
        m.insert("schema".into(), jint(SCHEMA));
        m.insert("query".into(), JsonValue::String(self.query.clone()));
        m.insert(
            "terms".into(),
            JsonValue::Array(self.terms.iter().cloned().map(JsonValue::String).collect()),
        );
        m.insert("budget".into(), jint(self.budget as i64));
        m.insert(
            "project".into(),
            match &self.project {
                Some(p) => JsonValue::String(p.clone()),
                None => JsonValue::Null,
            },
        );
        m.insert("elapsed_ms".into(), jint(self.elapsed_ms));
        m.insert(
            "error".into(),
            match &self.error {
                Some(e) => JsonValue::String(e.clone()),
                None => JsonValue::Null,
            },
        );
        m.insert(
            "sources".into(),
            JsonValue::Array(self.sources.iter().map(SourceRecord::to_json).collect()),
        );
        m.insert(
            "region".into(),
            self.region.clone().unwrap_or(JsonValue::Null),
        );
        m.insert(
            "answered".into(),
            JsonValue::Array(
                self.answered
                    .iter()
                    .cloned()
                    .map(JsonValue::String)
                    .collect(),
            ),
        );
        m.insert(
            "unanswered".into(),
            JsonValue::Array(
                self.unanswered
                    .iter()
                    .map(|(s, st, r)| {
                        let mut um = JsonMap::new();
                        um.insert("source".into(), JsonValue::String(s.clone()));
                        um.insert("state".into(), JsonValue::String(st.clone()));
                        um.insert(
                            "reason".into(),
                            match r {
                                Some(rs) => JsonValue::String(rs.clone()),
                                None => JsonValue::Null,
                            },
                        );
                        JsonValue::Object(um)
                    })
                    .collect(),
            ),
        );
        m.insert("partial".into(), JsonValue::Bool(self.partial));
        JsonValue::Object(m)
    }

    pub fn render(&self) -> Vec<String> {
        if let Some(err) = &self.error {
            return vec![format!("fleet map: {err}")];
        }
        let mut lines = Vec::new();
        if !self.unanswered.is_empty() {
            let detail = self
                .unanswered
                .iter()
                .map(|(s, st, _)| format!("{s} {st}"))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!(
                "partial: {} of {} sources did not answer ({}); the rest follow",
                self.unanswered.len(),
                self.sources.len(),
                detail
            ));
        }
        for r in &self.sources {
            lines.push(header(r));
            for h in &r.hits {
                lines.push(format!("  {} {} {}", h.kind, h.address, h.gist));
            }
        }
        lines
    }
}

pub struct RegionEntry {
    pub kind: String,
    pub name: String,
    pub address: String,
    pub drill: String,
    pub count: Option<usize>,
    pub gist: String,
    pub project: Option<String>,
    pub source: String,
    /// A region's own fields beside the common ones (a box row's `box` document and the map's `freshness`).
    pub extra: JsonMap<String, JsonValue>,
}

impl RegionEntry {
    fn to_json(&self) -> JsonValue {
        let mut m = JsonMap::new();
        m.insert("kind".into(), JsonValue::String(self.kind.clone()));
        m.insert("name".into(), JsonValue::String(self.name.clone()));
        m.insert("address".into(), JsonValue::String(self.address.clone()));
        m.insert("drill".into(), JsonValue::String(self.drill.clone()));
        m.insert(
            "count".into(),
            match self.count {
                Some(c) => jint(c as i64),
                None => JsonValue::Null,
            },
        );
        m.insert("gist".into(), JsonValue::String(self.gist.clone()));
        m.insert(
            "project".into(),
            match &self.project {
                Some(p) => JsonValue::String(p.clone()),
                None => JsonValue::Null,
            },
        );
        m.insert("source".into(), JsonValue::String(self.source.clone()));
        m.extend(self.extra.clone());
        JsonValue::Object(m)
    }
}

pub struct RegionsResult {
    pub project: Option<String>,
    pub regions: Vec<RegionEntry>,
    pub sources: Vec<SourceRecord>,
    pub elapsed_ms: i64,
}

impl RegionsResult {
    pub fn to_json(&self) -> JsonValue {
        let mut m = JsonMap::new();
        m.insert("schema".into(), jint(SCHEMA));
        m.insert(
            "project".into(),
            match &self.project {
                Some(p) => JsonValue::String(p.clone()),
                None => JsonValue::Null,
            },
        );
        m.insert(
            "regions".into(),
            JsonValue::Array(self.regions.iter().map(RegionEntry::to_json).collect()),
        );
        m.insert(
            "sources".into(),
            JsonValue::Array(self.sources.iter().map(SourceRecord::to_json).collect()),
        );
        m.insert("elapsed_ms".into(), jint(self.elapsed_ms));
        JsonValue::Object(m)
    }

    pub fn render(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .sources
            .iter()
            .map(|r| match boxmap::header_note(r) {
                Some(note) => format!("{} ({note})", header(r)),
                None => header(r),
            })
            .collect();
        for r in &self.regions {
            let mut line = format!("  {} {} {}", r.kind, r.address, r.gist);
            if let Some(note) = boxmap::row_note(r) {
                line.push_str(" · ");
                line.push_str(&note);
            }
            lines.push(line);
        }
        lines
    }
}

pub struct TrailheadResult {
    pub project: String,
    pub lines: Vec<String>,
    pub sources: Vec<SourceRecord>,
    pub elapsed_ms: i64,
}

impl TrailheadResult {
    pub fn to_json(&self) -> JsonValue {
        let mut m = JsonMap::new();
        m.insert("schema".into(), jint(SCHEMA));
        m.insert("project".into(), JsonValue::String(self.project.clone()));
        m.insert(
            "lines".into(),
            JsonValue::Array(self.lines.iter().cloned().map(JsonValue::String).collect()),
        );
        m.insert(
            "sources".into(),
            JsonValue::Array(self.sources.iter().map(SourceRecord::to_json).collect()),
        );
        m.insert("elapsed_ms".into(), jint(self.elapsed_ms));
        JsonValue::Object(m)
    }
}
