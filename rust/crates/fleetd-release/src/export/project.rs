//! A private JSONL ledger ships as the few fields the public build reads: the manifest names the fields, and the export
//! makes the public file from the ledger itself, so no copy of it is kept in the tree.

use fleetd_infra::{crypto::sha256_hex, json};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

/// One public row, its fields in the manifest's order.
struct Row<'a>(Vec<(&'a str, Value)>);

impl Serialize for Row<'_> {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        to.collect_map(self.0.iter().map(|(field, value)| (field, value)))
    }
}

/// What of a row ships.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RowProjection {
    /// The fields kept, in the order they are written. Every row must hold the first.
    pub keep: Vec<String>,
    #[serde(default)]
    pub marks: Vec<Mark>,
    /// The kept field that holds a person's own words. They stay here: the date and the record's name ship.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub said: Option<Said>,
}

/// Where a person's words stand in a row, and what ships in their place: `{"at": <date>, "record": <name>}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Said {
    pub field: String,
    /// The member of that field that begins with the date, `YYYY-MM-DD`.
    pub at: String,
    /// The field of the row that names the record the words are kept in.
    pub record: String,
}

impl Said {
    fn public(&self, row: &Map<String, Value>, value: &Value) -> Result<Value, String> {
        let shape = |day: &str| day.bytes().enumerate().all(|(i, b)| if i == 4 || i == 7 { b == b'-' } else { b.is_ascii_digit() });
        let day = value[&self.at].as_str().and_then(|at| at.get(..10)).filter(|day| shape(day));
        let day = day.ok_or_else(|| format!("{} has no date in {}", self.field, self.at))?;
        let name = row.get(&self.record).and_then(Value::as_str).filter(|n| !n.is_empty() && !n.contains(char::is_whitespace));
        let name = name.ok_or_else(|| format!("{} has no record's name in {}", self.field, self.record))?;
        Ok(serde_json::json!({"at": day, "record": name}))
    }
}

/// A reviewed substitution, bound to the whole text of one field by its digest: it names neither a line nor the private word.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mark {
    pub field: String,
    pub sha256: String,
    pub start: usize,
    pub end: usize,
    pub put: String,
}

impl RowProjection {
    pub(super) fn valid(&self) -> bool {
        self.keep.first().is_some_and(|f| !f.is_empty())
            && self.said.as_ref().is_none_or(|s| self.keep.contains(&s.field) && !s.at.is_empty() && !s.record.is_empty())
            && self.marks.iter().all(|m| self.keep.contains(&m.field) && super::is_lower_sha256(&m.sha256) && m.start < m.end)
    }

    /// The public rows of `body`. A row that is no object or lacks the first field, and a mark that does not match exactly
    /// one field, is refused: its source changed, and somebody has to look at it before it ships. So is a list or an object
    /// in any field but the one `said` names: nobody said which of its parts may ship.
    pub fn apply(&self, body: &[u8], limit: usize) -> Result<Vec<u8>, String> {
        let text = std::str::from_utf8(body).map_err(|_| "projected rows need UTF-8".to_owned())?;
        let (mut out, mut hits) = (Vec::new(), vec![0usize; self.marks.len()]);
        for (n, line) in text.lines().enumerate() {
            let row: Map<String, Value> = serde_json::from_str(line).map_err(|_| format!("row {} is no JSON object", n + 1))?;
            if !row.contains_key(&self.keep[0]) {
                return Err(format!("row {} has no {}", n + 1, self.keep[0]));
            }
            let mut public = Row(Vec::new());
            for (field, value) in self.keep.iter().filter_map(|f| Some((f, row.get(f)?))) {
                let mut value = match &self.said {
                    Some(said) if said.field == *field && !value.is_null() => said.public(&row, value).map_err(|e| format!("row {}: {e}", n + 1))?,
                    _ if value.is_array() || value.is_object() => return Err(format!("row {}: {field} holds more than one value", n + 1)),
                    _ => value.clone(),
                };
                if let Value::String(text) = &mut value {
                    let digest = self.marks.iter().any(|m| m.field == *field).then(|| sha256_hex(text.as_bytes()));
                    if let Some(at) = self.marks.iter().position(|m| m.field == *field && Some(&m.sha256) == digest.as_ref()) {
                        let mark = &self.marks[at];
                        if text.get(mark.start..mark.end).is_none() {
                            return Err(format!("mark {} does not fit its text", at + 1));
                        }
                        text.replace_range(mark.start..mark.end, &mark.put);
                        hits[at] += 1;
                    }
                }
                public.0.push((field, value));
            }
            out.extend(json::encode(&public).map_err(|e| format!("row {}: {e}", n + 1))?);
            out.push(b'\n');
            if out.len() > limit {
                return Err("the projected rows exceed the file size limit".to_owned());
            }
        }
        if out.is_empty() {
            return Err("there is no row to project".to_owned());
        }
        match hits.iter().position(|n| *n != 1) {
            Some(at) => Err(format!("mark {} matches {} fields, not 1: review its source", at + 1, hits[at])),
            None => Ok(out),
        }
    }
}
