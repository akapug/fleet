//! `fleet models`: the owner's model lifecycle and the ranked reviewer tree (gen3 fleetd/models.py, task/11845), over the
//! fleet settings product, beside `fleet ship mode` (crate::settings::shipmode) and with its reader and writer:
//!
//! ```text
//! fleet models [--json]                                  the table, the ranking, the proposals and the review tree
//! fleet models set NAME ROLE --because TEXT              a model's role (a new model is created by its first role)
//! fleet models promote|demote|drop|trial|unrank NAME --because TEXT
//! fleet models rank NAME N --because TEXT                NAME at position N of the owner's own ranking
//! fleet models approve|reject N --because TEXT           answer the Nth agent proposal; approve applies it
//! fleet models propose NAME ROLE --why TEXT --because TEXT
//! fleet models tree [--json] | tree set WORD... | tree add WORD [N] | tree rm WORD   (each write with --because TEXT)
//! ```
//!
//! The lifecycle lives in `models.roles` (the ordered vocabulary), `models.assign` ({subject: role}), `models.rank` (his
//! ordering) and `models.proposals` (agent rows); the fallback is `models.review_tree`. EVERY WRITE IS ONE SETTINGS
//! CHANGE through the product's own writer (`Product::set_key`: the override's lock, the catalog's law and one
//! settings-changes.jsonl row), so there is no second store; a proposal only ever appends to `models.proposals`, and
//! approving is what applies `models.assign`. `admit(key)` is the caller's existing authority over that key, the same door
//! `fleet ship mode set` takes (shipmode::caller_admit).
//!
//! Not carried here, named: gen3's `pick` (the tree's walk over `fleet chat seats --for`'s eligibility snapshot) and
//! `filter_stopped_route`: their gen3 callers are the chat seats read and the filter-stop router, not this verb.

use fleetd_infra::duty::CliAnswer as Answer;
use fleetd_infra::text::repr;
use fleetd_infra::time::UtcTimestamp;
use serde_json::Value as Json;

use super::products::Product;
use super::products_write::{SetOpts, WriteResult};
use super::shipmode::{caller_admit, flag, flags};
use super::val::Value;

pub const ROLES_KEY: &str = "models.roles";
pub const ASSIGN_KEY: &str = "models.assign";
pub const RANK_KEY: &str = "models.rank";
pub const PROPOSALS_KEY: &str = "models.proposals";
pub const TREE_KEY: &str = "models.review_tree";

/// The two rungs that name no seat; `wait-for-reset` may only be the tree's last word.
const COUNCIL: &str = "council";
const WAIT: &str = "wait-for-reset";
/// The role each move writes regardless of the vocabulary's order; `trial` is the undo of `drop`.
const ROLE_MOVES: [(&str, &str); 2] = [("drop", "dropped"), ("trial", "trial")];
const WRITE_WORDS: [&str; 10] = ["set", "promote", "demote", "drop", "trial", "unrank", "rank", "approve", "reject", "propose"];

pub const USAGE: &str = "usage: fleet models [--json]\n       fleet models set NAME ROLE --because TEXT\n       fleet models promote|demote|drop|trial|unrank NAME --because TEXT\n       fleet models rank NAME N --because TEXT\n       fleet models approve|reject N --because TEXT\n       fleet models propose NAME ROLE --why TEXT --because TEXT\n       fleet models tree [--json] | tree set WORD... | tree add WORD [N] | tree rm WORD  (each write with --because TEXT)";

/// (stdout lines, stderr lines, rc), gen3's `serve` triple.
type Said = (Vec<String>, Vec<String>, i32);

/// gen3 `NAME`: `\A[A-Za-z0-9][A-Za-z0-9._/@+-]{0,127}\Z`, one grammar for a model subject and a seat or family word.
fn is_name(word: &str) -> bool {
    let b = word.as_bytes();
    !b.is_empty() && b.len() <= 128 && b[0].is_ascii_alphanumeric()
        && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'/' | b'@' | b'+' | b'-'))
}

fn name(word: &str) -> Result<&str, String> {
    if is_name(word) { Ok(word) } else { Err(format!("{} is not a model, seat or family name", repr(word))) }
}

fn role<'a>(word: &'a str, roles: &[String]) -> Result<&'a str, String> {
    if roles.iter().any(|r| r == word) { Ok(word) } else { Err(format!("{} is not a role; {ROLES_KEY} ships {}", repr(word), roles.join(", "))) }
}

/// Python `str(value)` for a word a settings list holds.
fn word_of(v: &Value) -> String {
    v.as_str().map_or_else(|| super::val::str_py(v), str::to_owned)
}

/// gen3 `_dump`: `json.dumps(value, sort_keys=True, separators=(",", ":"))`.
fn dump(value: &Value) -> String {
    fn sorted(v: &Value) -> Value {
        match v {
            Value::Object(pairs) => {
                let mut pairs: Vec<(String, Value)> = pairs.iter().map(|(k, v)| (k.clone(), sorted(v))).collect();
                pairs.sort_by(|a, b| a.0.cmp(&b.0));
                Value::Object(pairs)
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    fleetd_infra::pyjson::dumps(&sorted(value))
}

/// `json.dumps(value, indent=n, sort_keys=True)`.
fn pretty(value: &Value) -> String {
    fleetd_infra::pyjson::dumps_value(&super::val::to_serde(value), Some(2), true)
}

fn iso(ts: f64) -> String {
    UtcTimestamp::from_unix_parts(ts.floor() as i64, 0).map_or_else(String::new, UtcTimestamp::format_utc_seconds)
}

/// The one reader over a settings lookup (gen3 `Reader`).
pub struct Reader<'a> {
    pub product: &'a Product,
}

impl Reader<'_> {
    fn get(&self, key: &str) -> Result<Value, String> {
        self.product.lookup(key, None).map(|(v, _)| v).ok_or_else(|| format!("{key} is not a settings key this release ships"))
    }

    /// gen3 `_json_text`: a value `key` holds as JSON text, refused unless it is an object (`object`) or a list.
    fn json_text(&self, key: &str, object: bool) -> Result<Value, String> {
        let value = self.get(key)?;
        let shaped = |v: &Value| if object { matches!(v, Value::Object(_)) } else { matches!(v, Value::Array(_)) };
        if shaped(&value) {
            return Ok(value);
        }
        if let Value::Str(text) = &value {
            let parsed = fleetd_infra::pyjson::loads(text).ok_or_else(|| format!("{key} does not read as JSON; nothing changed"))?;
            if shaped(&parsed) {
                return Ok(parsed);
            }
        }
        Err(format!("{key} is not the {} this verb writes; fix it by hand", if object { "dict" } else { "list" }))
    }

    /// The ordered lifecycle vocabulary. A table that will not read is an error, never an empty vocabulary.
    pub fn roles(&self) -> Result<Vec<String>, String> {
        let value = self.get(ROLES_KEY)?;
        let words: Vec<String> = super::val::as_list(&value).unwrap_or(&[]).iter().map(word_of).filter(|w| !w.trim().is_empty()).collect();
        if words.is_empty() {
            return Err(format!("{ROLES_KEY} names no role; the model table cannot be read"));
        }
        Ok(words)
    }

    pub fn assignments(&self) -> Result<Vec<(String, Value)>, String> {
        match self.json_text(ASSIGN_KEY, true)? {
            Value::Object(pairs) => Ok(pairs),
            _ => Ok(Vec::new()),
        }
    }

    pub fn ranking(&self) -> Result<Vec<String>, String> {
        Ok(super::val::as_list(&self.json_text(RANK_KEY, false)?).unwrap_or(&[]).iter().map(word_of).collect())
    }

    pub fn proposals(&self) -> Result<Vec<Value>, String> {
        Ok(super::val::as_list(&self.json_text(PROPOSALS_KEY, false)?).unwrap_or(&[]).iter().filter(|p| matches!(p, Value::Object(_))).cloned().collect())
    }

    pub fn tree(&self) -> Result<Vec<String>, String> {
        if matches!(self.get(TREE_KEY)?, Value::Null) {
            return Ok(Vec::new());
        }
        Ok(super::val::as_list(&self.json_text(TREE_KEY, false)?).unwrap_or(&[]).iter().map(word_of).collect())
    }

    fn table(&self) -> Result<Value, String> {
        let strs = |w: Vec<String>| Value::Array(w.into_iter().map(Value::Str).collect());
        Ok(Value::Object(vec![
            ("roles".into(), strs(self.roles()?)),
            ("assignments".into(), Value::Object(self.assignments()?)),
            ("ranking".into(), strs(self.ranking()?)),
            ("proposals".into(), Value::Array(self.proposals()?)),
            ("review_tree".into(), strs(self.tree()?)),
        ]))
    }
}

/// gen3 `check_tree`: the tree as written, or the rung that is wrong.
fn check_tree(words: Vec<String>) -> Result<Vec<String>, String> {
    if words.is_empty() {
        return Err("the review tree needs at least one rung".into());
    }
    for (i, word) in words.iter().enumerate() {
        if word != COUNCIL && word != WAIT && !is_name(word) {
            return Err(format!("rung {} is not a seat, a family, {COUNCIL} or {WAIT}", repr(word)));
        }
        if words[..i].contains(word) {
            return Err(format!("rung {} appears twice", repr(word)));
        }
        if word == WAIT && i != words.len() - 1 {
            return Err(format!("{WAIT} is always the last rung; put it at the end"));
        }
    }
    Ok(words)
}

/// What one `models` write needs: the product, who writes and their authority.
struct Writer<'a> {
    reader: Reader<'a>,
    who: &'a str,
    admit: &'a dyn Fn(&str) -> Result<(), String>,
}

impl Writer<'_> {
    /// gen3 `_write`: one settings write through the product's own locked writer and ledger. The reason goes to the
    /// writer as given, so a word like `trial` in the role does not read as a temporary reason. Unchanged is not a failure.
    fn write(&self, key: &str, value: &Value, because: Option<&str>) -> Result<Said, String> {
        let because = because.unwrap_or("");
        if because.trim().is_empty() {
            return Err(format!("{key}: say why with --because"));
        }
        let opts = SetOpts { because, ..SetOpts::default() };
        Ok(match self.reader.product.set_key(key, Value::Str(dump(value)), self.who, &opts, self.admit) {
            WriteResult::Wrote { rc, out, err, .. } => (out, err, rc as i32),
            WriteResult::Unchanged(line) => (vec![line], Vec::new(), 0),
            WriteResult::Refused(why) | WriteResult::AdmitDenied(why) => (Vec::new(), vec![format!("fleet settings set: REFUSED; nothing written: {why}")], 1),
            WriteResult::VersionConflict => (Vec::new(), vec!["fleet settings set: REFUSED; nothing written: version conflict".into()], 1),
            WriteResult::UnknownKey(key) => (Vec::new(), vec![format!("fleet settings set: REFUSED; nothing written: {key} is not a settings key")], 1),
        })
    }

    fn assign(&self, assign: &mut Vec<(String, Value)>, who: &str, role: &str) {
        match assign.iter_mut().find(|(k, _)| k == who) {
            Some((_, v)) => *v = Value::Str(role.into()),
            None => assign.push((who.into(), Value::Str(role.into()))),
        }
    }

    fn set_role(&self, who: &str, role_word: &str, because: Option<&str>) -> Result<Said, String> {
        name(who)?;
        let roles = self.reader.roles()?;
        role(role_word, &roles)?;
        let mut assign = self.reader.assignments()?;
        self.assign(&mut assign, who, role_word);
        let (mut out, err, rc) = self.write(ASSIGN_KEY, &Value::Object(assign), because)?;
        out.push(format!("  {who}: {role_word} (of {})", roles.join(", ")));
        Ok((out, err, rc))
    }

    fn mv(&self, step: &str, who: &str, because: Option<&str>) -> Result<Said, String> {
        name(who)?;
        let roles = self.reader.roles()?;
        let mut assign = self.reader.assignments()?;
        let to = if let Some((_, to)) = ROLE_MOVES.iter().find(|(m, _)| *m == step) {
            role(to, &roles)?.to_owned()
        } else {
            let held = assign.iter().find(|(k, _)| k == who).map(|(_, v)| word_of(v))
                .ok_or_else(|| format!("{who} has no role to {step}; set NAME ROLE first"))?;
            let at = roles.iter().position(|r| *r == held)
                .ok_or_else(|| format!("{who} holds {}, which {ROLES_KEY} does not name; fix one of them first", repr(&held)))?;
            match (step, at) {
                ("promote", 0) => return Err(format!("{who} is already at the top rung ({})", roles[0])),
                ("promote", at) => roles[at - 1].clone(),
                (_, at) if at + 1 >= roles.len() => return Err(format!("{who} is already at the bottom rung ({})", roles[roles.len() - 1])),
                (_, at) => roles[at + 1].clone(),
            }
        };
        self.assign(&mut assign, who, &to);
        let (mut out, err, rc) = self.write(ASSIGN_KEY, &Value::Object(assign), because)?;
        out.push(format!("  {who}: {to}"));
        Ok((out, err, rc))
    }

    fn rank(&self, who: &str, at: i64, because: Option<&str>) -> Result<Said, String> {
        name(who)?;
        let mut ranking = self.reader.ranking()?;
        if at < 1 {
            return Err(format!("a rank is 1 or more, not {at}"));
        }
        ranking.retain(|n| n != who);
        let index = usize::try_from(at - 1).unwrap_or(usize::MAX).min(ranking.len());
        ranking.insert(index, who.to_owned());
        let value = Value::Array(ranking.iter().cloned().map(Value::Str).collect());
        let (mut out, err, rc) = self.write(RANK_KEY, &value, because)?;
        out.push(format!("  #{} {who}", index + 1));
        Ok((out, err, rc))
    }

    fn unrank(&self, who: &str, because: Option<&str>) -> Result<Said, String> {
        name(who)?;
        let ranking: Vec<Value> = self.reader.ranking()?.into_iter().filter(|n| n != who).map(Value::Str).collect();
        self.write(RANK_KEY, &Value::Array(ranking), because)
    }

    fn answer(&self, approve: bool, index: i64, because: Option<&str>) -> Result<Said, String> {
        let proposals = self.reader.proposals()?;
        let Some(at) = usize::try_from(index).ok().filter(|i| *i < proposals.len()) else {
            return Err(format!("proposal {index} does not exist; {} are waiting", proposals.len()));
        };
        let row = &proposals[at];
        let field = |k: &str| row.get(k).map(word_of).unwrap_or_default();
        let kept: Vec<Value> = proposals.iter().enumerate().filter(|(i, _)| *i != at).map(|(_, p)| p.clone()).collect();
        let (mut out, said) = if approve {
            let roles = self.reader.roles()?;
            let (who, role_word) = (field("model"), row.get("role").map(word_of).unwrap_or_else(|| "None".into()));
            name(&who)?;
            role(&role_word, &roles)?;
            let mut assign = self.reader.assignments()?;
            self.assign(&mut assign, &who, &role_word);
            let (out, err, rc) = self.write(ASSIGN_KEY, &Value::Object(assign), because)?;
            if rc != 0 {
                return Ok((out, err, rc));
            }
            let by = Some(field("by")).filter(|b| !b.is_empty()).unwrap_or_else(|| "?".into());
            (out, format!("  {who}: {role_word} (proposal {at}, by {by})"))
        } else {
            let model = Some(field("model")).filter(|m| !m.is_empty()).unwrap_or_else(|| "?".into());
            (Vec::new(), format!("  proposal {at} rejected ({model} {})", field("role")))
        };
        let (more, err, rc) = self.write(PROPOSALS_KEY, &Value::Array(kept), because)?;
        out.extend(more);
        out.push(said);
        Ok((out, err, rc))
    }

    fn propose(&self, who: &str, role_word: &str, why: Option<&str>, because: Option<&str>, now: f64) -> Result<Said, String> {
        name(who)?;
        role(role_word, &self.reader.roles()?)?;
        let why = why.unwrap_or("").trim();
        if why.is_empty() {
            return Err("propose: say what the evidence is with --why".into());
        }
        let mut proposals = self.reader.proposals()?;
        let by = Some(self.who).filter(|w| !w.is_empty()).unwrap_or("unknown");
        proposals.push(Value::Object(vec![
            ("model".into(), Value::Str(who.into())),
            ("role".into(), Value::Str(role_word.into())),
            ("by".into(), Value::Str(by.into())),
            ("why".into(), Value::Str(why.into())),
            ("at".into(), Value::Str(iso(now))),
        ]));
        let n = proposals.len() - 1;
        let (mut out, err, rc) = self.write(PROPOSALS_KEY, &Value::Array(proposals), because)?;
        out.push(format!("  proposal {n}: {who} {role_word} (waiting on the owner)"));
        Ok((out, err, rc))
    }

    fn tree_change(&self, words: Vec<String>, because: Option<&str>) -> Result<Said, String> {
        let tree = check_tree(words)?;
        let (mut out, err, rc) = self.write(TREE_KEY, &Value::Array(tree.iter().cloned().map(Value::Str).collect()), because)?;
        out.push(format!("  {}", tree.join(" -> ")));
        Ok((out, err, rc))
    }
}

/// Whether `fleet models <words>` writes (gen3 `writes`): the bare read, `tree` (and `tree --json`) and any help never
/// do; a tree sub-verb and every lifecycle or proposal word do.
pub fn writes<S: AsRef<str>>(words: &[S]) -> bool {
    let words: Vec<&str> = words.iter().map(AsRef::as_ref).collect();
    if words.is_empty() || words.iter().any(|w| matches!(*w, "-h" | "--help")) {
        return false;
    }
    if matches!(words[0], "tree" | "review-tree") {
        return words.len() > 1 && matches!(words[1], "set" | "add" | "rm");
    }
    WRITE_WORDS.contains(&words[0])
}

fn text(table: &Value) -> Vec<String> {
    let list = |k: &str| table.get(k).and_then(super::val::as_list).unwrap_or(&[]).iter().map(word_of).collect::<Vec<_>>();
    let (roles, tree, ranking) = (list("roles"), list("review_tree"), list("ranking"));
    let or_none = |s: String| if s.is_empty() { "none set".to_owned() } else { s };
    let mut lines = vec![format!("roles (in order): {}", or_none(roles.join(", "))), format!("tree (in order): {}", or_none(tree.join(" -> ")))];
    let mut assign: Vec<(String, String)> = match table.get("assignments") {
        Some(Value::Object(pairs)) => pairs.iter().map(|(k, v)| (k.clone(), word_of(v))).collect(),
        _ => Vec::new(),
    };
    if assign.is_empty() {
        lines.push("no model has a role yet".into());
    }
    assign.sort();
    for (who, role) in assign {
        let rank = ranking.iter().position(|n| *n == who).map(|i| format!("#{}", i + 1)).unwrap_or_default();
        lines.push(format!("  {who:<28} {role:<12} {rank}"));
    }
    if !ranking.is_empty() {
        lines.push(format!("your ranking: {}", ranking.iter().enumerate().map(|(i, n)| format!("{}. {n}", i + 1)).collect::<Vec<_>>().join(", ")));
    }
    let proposals = table.get("proposals").and_then(super::val::as_list).unwrap_or(&[]);
    if !proposals.is_empty() {
        lines.push("proposals waiting on you:".into());
        for (i, row) in proposals.iter().enumerate() {
            let f = |k: &str, dflt: &str| Some(row.get(k).map(word_of).unwrap_or_default()).filter(|s| !s.is_empty()).unwrap_or_else(|| dflt.to_owned());
            lines.push(format!("  {i}. {} {} (by {}: {})", f("model", "?"), f("role", ""), f("by", "?"), f("why", "")));
        }
    }
    lines
}

fn usage_after(head: String) -> Said {
    let mut notes = vec![head];
    notes.extend(USAGE.split('\n').map(str::to_owned));
    (Vec::new(), notes, 2)
}

/// `fleet models <args>` -> (stdout lines, stderr lines, rc) (gen3 `serve`). Every write is one settings write through
/// `product`.
pub fn serve_words(args: &[String], product: &Product, who: Option<&str>, admit: &dyn Fn(&str) -> Result<(), String>) -> Said {
    let reader = Reader { product };
    if args.is_empty() || args == ["--json"] {
        return match reader.table() {
            Ok(table) if args.is_empty() => (text(&table), Vec::new(), 0),
            Ok(table) => (vec![pretty(&table)], Vec::new(), 0),
            Err(why) => (Vec::new(), vec![format!("fleet models: {why}")], 2),
        };
    }
    let sub = args[0].as_str();
    let writer = Writer { reader: Reader { product }, who: who.unwrap_or(""), admit };
    let ran: Result<Said, String> = (|| {
        if sub == "tree" || sub == "review-tree" {
            let rest = &args[1..];
            if !rest.first().is_some_and(|w| matches!(w.as_str(), "set" | "add" | "rm")) {
                let got = match flags(rest, &["--because"], &["--json"]) {
                    Ok((got, pos)) if pos.is_empty() => got,
                    Ok(_) => return Ok(usage_after("fleet models tree: wants no word".into())),
                    Err(why) => return Ok(usage_after(format!("fleet models tree: {why}"))),
                };
                let tree = reader.tree()?;
                let line = if got.iter().any(|(f, _)| *f == "--json") {
                    fleetd_infra::pyjson::dumps_value(&Json::from(tree), Some(2), false)
                } else if tree.is_empty() {
                    "no tree is set".into()
                } else {
                    tree.join(" -> ")
                };
                return Ok((vec![line], Vec::new(), 0));
            }
            let (got, pos) = match flags(&rest[1..], &["--because"], &["--json"]) {
                Ok(parsed) => parsed,
                Err(why) => return Ok(usage_after(format!("fleet models tree {}: {why}", rest[0]))),
            };
            let because = flag(&got, "--because");
            let pos: Vec<String> = pos.into_iter().map(str::to_owned).collect();
            return match rest[0].as_str() {
                "set" => writer.tree_change(pos, because),
                "rm" => {
                    if pos.len() != 1 {
                        return Ok(usage_after("fleet models tree rm: name one rung".into()));
                    }
                    let old = reader.tree()?;
                    let tree: Vec<String> = old.iter().filter(|w| **w != pos[0]).cloned().collect();
                    if tree.len() == old.len() {
                        return Err(format!("rung {} is not in the tree", repr(&pos[0])));
                    }
                    if tree.is_empty() {
                        return Err("the review tree needs at least one rung; set a new one instead".into());
                    }
                    writer.tree_change(tree, because)
                }
                _ => {
                    if !(1..=2).contains(&pos.len()) {
                        return Ok(usage_after("fleet models tree add: WORD [N]".into()));
                    }
                    let mut tree = reader.tree()?;
                    if tree.contains(&pos[0]) {
                        return Err(format!("rung {} is already in the tree", repr(&pos[0])));
                    }
                    let mut at = tree.len();
                    if let Some(n) = pos.get(1) {
                        let n: i64 = n.trim().parse().map_err(|_| format!("{} is not a position", repr(n)))?;
                        at = usize::try_from(n - 1).ok().filter(|a| *a <= tree.len())
                            .ok_or_else(|| format!("position {} is outside 1..{}", pos[1], tree.len() + 1))?;
                    }
                    tree.insert(at, pos[0].clone());
                    writer.tree_change(tree, because)
                }
            };
        }
        let valued: &[&str] = if sub == "propose" { &["--because", "--why"] } else { &["--because"] };
        // gen3: a parse that stops and a wrong count both answer the sub-verb's own usage line.
        let parsed = flags(&args[1..], valued, &["--json"]).ok();
        let parse_failed = parsed.is_none();
        let (got, pos) = parsed.unwrap_or_default();
        let because = flag(&got, "--because");
        match sub {
            "set" => {
                if parse_failed || pos.len() != 2 {
                    return Ok(usage_after("fleet models set: NAME ROLE --because TEXT".into()));
                }
                writer.set_role(pos[0], pos[1], because)
            }
            "promote" | "demote" | "drop" | "trial" | "unrank" => {
                if parse_failed || pos.len() != 1 {
                    return Ok(usage_after(format!("fleet models {sub}: NAME --because TEXT")));
                }
                if sub == "unrank" { writer.unrank(pos[0], because) } else { writer.mv(sub, pos[0], because) }
            }
            "rank" => {
                if parse_failed || pos.len() != 2 {
                    return Ok(usage_after("fleet models rank: NAME N --because TEXT".into()));
                }
                let at: i64 = pos[1].trim().parse().map_err(|_| format!("{} is not a rank", repr(pos[1])))?;
                writer.rank(pos[0], at, because)
            }
            "approve" | "reject" => {
                if parse_failed || pos.len() != 1 {
                    return Ok(usage_after(format!("fleet models {sub}: N --because TEXT")));
                }
                let index: i64 = pos[0].trim().parse().map_err(|_| format!("{} is not a proposal number", repr(pos[0])))?;
                writer.answer(sub == "approve", index, because)
            }
            "propose" => {
                if parse_failed || pos.len() != 2 {
                    return Ok(usage_after("fleet models propose: NAME ROLE --why TEXT --because TEXT".into()));
                }
                writer.propose(pos[0], pos[1], flag(&got, "--why"), because, Product::now_secs())
            }
            _ => Ok(usage_after(format!("fleet models: {} is not a models word", repr(sub)))),
        }
    })();
    ran.unwrap_or_else(|why| (Vec::new(), vec![format!("fleet models {sub}: REFUSED; nothing written: {why}")], 2))
}

/// `fleet models <args>` as the proved `caller` asks it (gen3 fleetd/seats/ops.py `models`): help is the usage; the writer a
/// row records is the caller's key name; a write admits the caller per key as `fleet ship mode set` does.
pub fn serve_caller(args: &[String], product: &Product, caller: Option<&Json>) -> Answer {
    if fleetd_infra::argv::asks_help(args) {
        return Answer::out(0, USAGE.split('\n').map(str::to_owned).collect());
    }
    let admit = caller_admit(product, caller);
    let (lines, notes, rc) = serve_words(args, product, caller.and_then(|c| c.get("name")).and_then(Json::as_str), &admit);
    Answer { lines, notes, rc }
}
