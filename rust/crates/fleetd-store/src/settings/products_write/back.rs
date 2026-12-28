//! `revert KEY` puts back the value the newest write replaced, when a write of its own had set it (the ledger,
//! [`swings::changes_of`]). It is written as a `set` of that value, so it takes everything a `set` takes.

use fleetd_infra::settings_until::parse_until_str;
use serde_json::Value as Json;

use super::super::swings;
use super::{read_override_pairs, timed, val, Expected, Product, RevertOpts, SetOpts, Value, WriteAdmit, WriteErr, WriteResult};

/// One value a write left standing.
struct Stood {
    value: Value,
    ts: String,
    who: String,
    until: Option<String>,
    /// A `set` at the shipped default dropped the override: what stood after it is no override.
    followed: bool,
}

struct Earlier {
    canon: String,
    standing: Value,
    to: Stood,
    /// What the file held under `to`, for the end of a dose that comes back with it.
    under: Option<Value>,
}

pub(super) enum Back {
    Stepped(WriteResult),
    /// Nothing to step back to; with a line when an earlier value was passed over.
    No(Option<String>),
}

fn passed(stood: &Stood, now: f64) -> bool {
    stood.until.as_deref().and_then(parse_until_str).is_some_and(|end| end <= now)
}

/// The overrides the rows left standing, oldest first; the last is the one that stands now.
fn history(rows: &[Json]) -> Vec<Stood> {
    let text = |row: &Json, a: &str, b: &str| row.get(a).or_else(|| row.get(b)).and_then(Json::as_str).unwrap_or("").to_owned();
    let flag = |row: &Json, name: &str| row.get(name).and_then(Json::as_bool) == Some(true);
    let mut stack: Vec<Stood> = Vec::new();
    // Back to the newest entry holding `value`; none does, so no write of its own set it.
    let down_to = |stack: &mut Vec<Stood>, value: &Value| {
        while stack.last().is_some_and(|top| !val::py_eq(&top.value, value)) {
            stack.pop();
        }
    };
    for row in rows {
        let (was, new) = (val::from_serde(&row["change"][0]), val::from_serde(&row["change"][1]));
        let until = row.get("until").and_then(Json::as_str).map(str::to_owned);
        let set = text(row, "op", "action") == "set";
        if !set && !flag(row, "followed") {
            // A step back, or a dose's end: what stood goes, and the value it went to stands. Any other revert left the default.
            if flag(row, "back") || row.get("ended_until").is_some() || text(row, "op", "action") == "lapse" {
                stack.pop();
                down_to(&mut stack, &new);
            } else {
                stack.clear();
            }
            continue;
        }
        if set && val::py_eq(&was, &new) {
            if let Some(top) = stack.last_mut().filter(|top| val::py_eq(&top.value, &new)) {
                top.until = until;
                continue;
            }
        } else {
            down_to(&mut stack, &was);
        }
        stack.push(Stood { value: new, ts: text(row, "ts", "ts"), who: text(row, "who", "by"), until, followed: !set });
    }
    stack
}

impl Product {
    fn earlier(&self, canon: &str, project: Option<&str>, now: f64) -> Result<(Option<Earlier>, Option<String>), WriteErr> {
        let none = Ok((None, None));
        let Some(path) = project.map_or_else(|| Some(self.own_path.clone()), |p| self.project_override_path(p)) else { return none };
        let pairs = read_override_pairs(&path)?;
        // A live --until dose ends to the value it replaced, as it did.
        if timed::live_restore(&Value::Object(pairs.clone()), canon, now).is_some() {
            return none;
        }
        let Some((standing, _)) = self.lookup_at(canon, project, now) else { return none };
        let mut stack = history(&swings::changes_of(&self.changes_path(), self.name, canon, project));
        while stack.last().is_some_and(|top| !val::py_eq(&top.value, &standing)) {
            stack.pop();
        }
        let Some(top) = stack.pop() else { return none };
        if !top.followed && !pairs.iter().any(|(k, _)| k == canon) {
            return none;
        }
        let mut note = None;
        while let Some(to) = stack.pop() {
            if to.followed {
                break;
            }
            if passed(&to, now) {
                note = Some(format!(
                    "  the value {} set {} by {} had an --until which passed: it was not brought back",
                    val::repr_py(&to.value), to.ts, to.who
                ));
            } else if !val::py_eq(&to.value, &standing) {
                let under = stack.iter().rev().find(|s| !passed(s, now)).filter(|s| !s.followed).map(|s| s.value.clone());
                return Ok((Some(Earlier { canon: canon.to_owned(), standing, to, under }), note));
            }
        }
        Ok((None, note))
    }

    pub(super) fn step_back(
        &self,
        keys: &[String],
        who: &str,
        opts: &RevertOpts<'_>,
        admit: WriteAdmit<'_>,
    ) -> Result<Back, WriteErr> {
        let now = Self::now_secs();
        let (mut found, mut note) = (Vec::new(), None);
        for raw in keys {
            // An old name, a retired or unknown key and a key fabd holds have no value of this file to go back to.
            let Some(canon) = self.cat.resolve_key(raw).filter(|c| *c == raw.as_str() && self.cat.fabd_reads(c).is_none()) else { continue };
            let (earlier, passed_over) = self.earlier(canon, opts.project, now)?;
            found.extend(earlier);
            note = note.or(passed_over);
        }
        let Some(earlier) = found.pop() else { return Ok(Back::No(note)) };
        if keys.len() > 1 {
            return Err(WriteErr::Refused(format!(
                "{} has an earlier value: revert it by itself, or add --default for the shipped defaults; nothing written",
                earlier.canon
            )));
        }
        let scope = match opts.set_as {
            Some(Ok(scope)) => scope,
            Some(Err(why)) => return Err(WriteErr::AdmitDenied(why.to_owned())),
            None => opts.scope,
        };
        let Earlier { canon, standing, to, under } = earlier;
        let set = SetOpts {
            project: opts.project,
            because: opts.because,
            until: to.until.as_deref(),
            expected_version: opts.expected_version,
            held_by: opts.held_by,
            accept_loss: opts.accept_loss,
            other_side: opts.other_side,
            watches: opts.watches,
            scope,
            ..SetOpts::default()
        };
        let expected = Expected::Back { before: &standing, under: under.as_ref() };
        let mut wrote = self.set_key_inner(&canon, to.value.clone(), who, &set, admit, Some(expected))?;
        if let WriteResult::Wrote { out, old_value, new_value, until, .. } = &mut wrote {
            let flag = opts.project.map(|p| format!(" --project {p}")).unwrap_or_default();
            let end = until.as_deref().map(|iso| format!(" until {iso}")).unwrap_or_default();
            out[0] = format!(
                "{} settings revert: {canon} back to the value set {} by {} in {}; for the shipped default: {} settings revert {canon}{flag} --default",
                self.name, to.ts, to.who, self.where_label(opts.project), self.name
            );
            out.insert(1, format!("  {canon} = {} (was {}){end}", val::repr_py(new_value), val::repr_py(old_value)));
            out.extend(note);
        }
        Ok(Back::Stepped(wrote))
    }
}
