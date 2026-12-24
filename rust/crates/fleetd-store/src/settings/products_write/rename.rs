//! Seat references in raw overrides, not effective defaults, paths or recorded authors.
//! Reuse the settings writer for both directions. Never recreate a timer or overwrite a later edit.
//! identity.add, the write grant on a key that names a reader or route, is asked only when the write would add one: a
//! write that only relabels the renamed seat ([`relabels`]) passes on settings.set alone. Every other key grant
//! (tool_secrets.grant, seats.manage) is asked, relabel or not.
//! The plan answers each grant ([`SeatSetting::grants`]) with the check the write itself makes, and refuses none: the
//! rename's dry run says what is and is not held, and its apply refuses before the first write while one is not.
use super::{catalog, products, timed, val, wordgrammar, Expected, Product, SetOpts, Value, WriteErr, WriteResult};
use crate::settings::{ops::WriteGate, CallerGate, SettingsDuty};

pub struct SeatSetting {
    product: Product,
    key: String,
    before: Value,
    after: Value,
    count: usize,
    caller: serde_json::Value,
    /// The relabel this write is, `old` to `new`; the undo's are swapped.
    old: String,
    new: String,
    /// Every grant this write asks of the planning caller, as [`SeatSetting::ask`] answered it.
    grants: Vec<Grant>,
}

/// One grant a seat-rename write asks of its caller, answered by the check the write itself makes ([`SeatSetting::apply`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub capability: String,
    /// What it is asked for: `<product> settings <key>`.
    pub what: String,
    pub answer: GrantAnswer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantAnswer {
    Held,
    /// Not held, and not asked: the write only relabels the renamed seat ([`relabels`]).
    Relabel,
    /// Not held: the write refuses with these words.
    Missing(String),
}

/// Whether writing `to` over `from` only relabels seat `old` as `new`: `to` is `from` with every `old` reference
/// renamed (by [`change`]'s whole-reference rule), or `from` is `to` with every `new` renamed back, which is the
/// undo of the first. Either way the words, their count and their order stand, and no third name enters.
/// The one key grant a relabel stands in for ([`SeatSetting::admit`]).
const RELABEL_GRANT: &str = "identity.add";

fn relabels(from: &Value, to: &Value, old: &str, new: &str) -> bool {
    let renamed = |value: &Value, a: &str, b: &str| {
        let mut value = value.clone();
        (change(&mut value, a, b) > 0).then_some(value)
    };
    from != to && (renamed(from, old, new).as_ref() == Some(to) || renamed(to, new, old).as_ref() == Some(from))
}

// Seat names include dots, dashes and underscores. A slash introduces a numeric share only
// at the end of a word; `seats/name/...` and other pathname components are never references.
fn rewrite(text: &str, old: &str, new: &str) -> (String, usize) {
    let mut output = String::new();
    let mut start = 0;
    let mut count = 0;
    for (i, _) in text.match_indices(old) {
        let prefix = &text[..i];
        let suffix = &text[i + old.len()..];
        let boundary = |c: char| c.is_whitespace() || "=:+,;".contains(c);
        // `@seat:NAME=value` (seat.env) names one seat; `user@host` does not.
        let addressed = prefix.strip_suffix('@').unwrap_or(prefix);
        if !addressed.chars().next_back().is_none_or(boundary) { continue; }
        let field = prefix.rsplit([':', '+', ',', ';', ' ']).next().unwrap_or_default();
        if field == "set_by=" { continue; }
        let share = suffix.strip_prefix('/').is_some_and(|rest| {
            let digits = rest.split(boundary).next().unwrap_or_default();
            !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit())
        });
        if !share && !suffix.chars().next().is_none_or(boundary) { continue; }
        output.push_str(&text[start..i]);
        output.push_str(new);
        start = i + old.len();
        count += 1;
    }
    output.push_str(&text[start..]);
    (output, count)
}

fn change(value: &mut Value, old: &str, new: &str) -> usize {
    match value {
        Value::Str(text) => {
            let (after, count) = rewrite(text, old, new);
            *text = after;
            count
        }
        Value::Array(items) => items.iter_mut().map(|item| change(item, old, new)).sum(),
        Value::Object(fields) => fields.iter_mut().filter(|(key, _)| key != "set_by").map(|(_, v)| change(v, old, new)).sum(),
        _ => 0,
    }
}

impl SettingsDuty {
    pub fn plan_seat_rename(&self, old: &str, new: &str, caller: &serde_json::Value) -> Result<Vec<SeatSetting>, String> {
        if old.is_empty() || new.is_empty() { return Err("seat rename needs both names".into()); }
        let gate = CallerGate::from_caller(caller, self.fold());
        let mut changes = Vec::new();
        for name in ["fleet", "fab"] {
            let Some(product) = self.fold().get(name) else { continue };
            let (doc, why) = products::read_file_fresh(&product.own_path);
            if let Some(why) = why { return Err(format!("{name} settings: {why}")); }
            let doc = doc.unwrap_or_else(|| Value::Object(Vec::new()));
            let Value::Object(fields) = &doc else { return Err(format!("{name} settings: expected an object")) };
            // Either name: a reference renamed TO a family word would select the whole family.
            for key in ["seats.name_families", "capacity.provider_families"] {
                for list in [product.cat.default_of(key), doc.get(key)].into_iter().flatten().filter_map(val::as_list) {
                    let words: Vec<&str> = list.iter().filter_map(Value::as_str).flat_map(|w| w.split('=')).map(str::trim).collect();
                    if let Some(seat) = [old, new].into_iter().find(|seat| words.iter().any(|w| w.eq_ignore_ascii_case(seat))) {
                        return Err(format!("{seat} is also a family or provider in {key}; cannot distinguish seat references"));
                    }
                }
            }
            let timers = doc.get(timed::RECORDS);
            if let Some(timers) = timers {
                let Value::Object(records) = timers else { return Err(format!("{name} settings: invalid {}", timed::RECORDS)) };
                for (key, rec) in records {
                    if change(&mut rec.clone(), old, new) != 0 { return Err(format!("{name} settings {key} is timed; resolve its timer before renaming")); }
                }
            }
            for (key, before) in fields {
                if key == timed::RECORDS || key == "set_by" { continue; }
                let mut after = before.clone();
                let count = change(&mut after, old, new);
                if count == 0 { continue; }
                if timers.is_some_and(|t| t.get(key).is_some()) { return Err(format!("{name} settings {key} is timed; resolve its timer before renaming")); }
                let entry = product.cat.entry(key).ok_or_else(|| format!("{name} settings {key} is not a canonical key"))?;
                if let Some(why) = catalog::value_error(key, &after, entry, Some(&product.state_root))
                    .or_else(|| catalog::write_error_against(key, Some(before), &after, entry))
                    .or_else(|| wordgrammar::refusal(key, Some(entry), before, &after)) {
                    return Err(format!("{name} settings {key}: {why}"));
                }
                let mut setting = SeatSetting { product: product.clone(), key: key.clone(), before: before.clone(), after, count, caller: caller.clone(), old: old.into(), new: new.into(), grants: Vec::new() };
                setting.grants = setting.ask(&gate);
                changes.push(setting);
            }
        }
        Ok(changes)
    }
}

impl SeatSetting {
    pub fn product_name(&self) -> &'static str { self.product.name }
    pub fn count_line(&self) -> String { format!("{} settings {}: {}", self.product.name, self.key, self.count) }

    /// The grants this write asked of the planning caller, each answered by the check [`Self::apply`] makes.
    pub fn grants(&self) -> &[Grant] { &self.grants }

    /// THE ONE CHECK, for the plan's answer and the write's admission alike: settings.set, then the key's own write
    /// grant, which a relabel of the renamed seat and nothing more stands in for when that grant is identity.add.
    fn ask(&self, gate: &CallerGate<'_>) -> Vec<Grant> {
        let (name, key) = (self.product.name, self.key.as_str());
        let what = format!("{name} settings {key}");
        let set = if gate.has_cap("settings.set") { GrantAnswer::Held } else { GrantAnswer::Missing(format!("{name} {key} requires settings.set")) };
        let mut grants = vec![Grant { capability: "settings.set".to_owned(), what: what.clone(), answer: set }];
        let own = self.product.cat.authority_of(key).and_then(|auth| auth.get("write")).and_then(Value::as_str).filter(|cap| !cap.is_empty());
        if let Some(cap) = own {
            let answer = match gate.admit_key(&self.product, key) {
                Ok(()) => GrantAnswer::Held,
                Err(_) if cap == RELABEL_GRANT && relabels(&self.before, &self.after, &self.old, &self.new) => GrantAnswer::Relabel,
                Err(why) => GrantAnswer::Missing(format!("{name} {why}")),
            };
            grants.push(Grant { capability: cap.to_owned(), what, answer });
        }
        grants
    }

    /// The write's admission: [`Self::ask`]'s first refusal, for this key only.
    fn admit(&self, gate: &CallerGate<'_>, key: &str) -> Result<(), String> {
        if key != self.key { return Err(format!("{key} is not the key this relabel planned ({})", self.key)); }
        match self.ask(gate).into_iter().find_map(|grant| match grant.answer { GrantAnswer::Missing(why) => Some(why), _ => None }) {
            Some(why) => Err(why),
            None => Ok(()),
        }
    }

    /// Return the exact inverse, with the same grant checks and raw-value comparison as the move.
    pub fn apply(mut self, settings: &SettingsDuty) -> Result<Self, String> {
        let gate = CallerGate::from_caller(&self.caller, settings.fold());
        let because = format!("relabel {} -> {} by seat rename", self.old, self.new);
        let opts = SetOpts { because: &because, pin: true, ..Default::default() };
        let admit = |key: &str| self.admit(&gate, key);
        match self.product.set_key_inner(&self.key, self.after.clone(), &gate.seat, &opts, &admit, Some(Expected::RawOverride(&self.before))) {
            Ok(WriteResult::Wrote { .. }) => {
                std::mem::swap(&mut self.before, &mut self.after);
                std::mem::swap(&mut self.old, &mut self.new);
                Ok(self)
            }
            Err(WriteErr::Refused(why) | WriteErr::AdmitDenied(why)) => Err(format!("{}: {why}", self.key)),
            _ => Err(format!("could not change {} settings {}", self.product.name, self.key)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_preflights_grants_timers_and_ambiguous_words_and_compares_on_undo() {
        use serde_json::json;
        use std::fs;
        let root = std::env::temp_dir().join(format!("g5rename-settings-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let path = root.join("settings.json");
        let duty = SettingsDuty::with_homes(&root, None);
        let caller = json!({"name":"keeper","capabilities":["seats.manage","settings.set"]});
        let plan = || duty.plan_seat_rename("old-seat", "new-seat", &caller);
        let seed = |doc: serde_json::Value| fs::write(&path, doc.to_string()).unwrap();
        seed(json!({"mood.lead_seat":"old-seat"}));
        // A caller without settings.set gets a plan that says so, and its write refuses with the same words.
        let unheld = duty.plan_seat_rename("old-seat", "new-seat", &json!({"capabilities":["seats.manage"]})).unwrap().pop().unwrap();
        let missing = GrantAnswer::Missing("fleet mood.lead_seat requires settings.set".to_owned());
        assert_eq!(unheld.grants(), [Grant { capability: "settings.set".to_owned(), what: "fleet settings mood.lead_seat".to_owned(), answer: missing }]);
        assert!(unheld.apply(&duty).err().unwrap_or_default().contains("mood.lead_seat requires settings.set"));
        assert!(!root.join("settings-changes.jsonl").exists());
        // A key whose writes need identity.add only relabels its seat here, so the rename needs no identity.add for it.
        seed(json!({"seats.integrator_seat":"old-seat"}));
        let relabel = plan().unwrap();
        assert_eq!(relabel.len(), 1);
        let answers: Vec<_> = relabel[0].grants().iter().map(|g| (g.capability.as_str(), g.answer.clone())).collect();
        assert_eq!(answers, [("settings.set", GrantAnswer::Held), ("identity.add", GrantAnswer::Relabel)]);
        assert!(!root.join("settings-changes.jsonl").exists());
        seed(json!({"mood.lead_seat":"old-seat"}));
        let undo = plan().unwrap().pop().unwrap().apply(&duty).unwrap();
        seed(json!({"mood.lead_seat":"another-seat"}));
        assert!(undo.apply(&duty).is_err());
        assert!(fs::read_to_string(&path).unwrap().contains("another-seat"));
        seed(json!({"mood.lead_seat":"different",(timed::RECORDS):{"mood.lead_seat":{"prior":"old-seat"}}}));
        assert!(plan().err().unwrap().contains("mood.lead_seat is timed"));
        seed(json!({"seats.name_families":["old-seat=duck"]}));
        assert!(plan().err().unwrap().contains("family or provider"));
        fs::remove_dir_all(root).unwrap();
    }

    /// The rename door asks for a key's own grant only when the write would add a reader or route: a pure relabel of the
    /// renamed seat moves without identity.add and is recorded as a relabel, and nothing else gets through.
    #[test]
    fn a_relabel_skips_the_keys_own_grant_and_nothing_else_does() {
        use serde_json::json;
        use std::fs;
        let root = std::env::temp_dir().join(format!("g5relabel-door-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        let path = root.join("settings.json");
        let duty = SettingsDuty::with_homes(&root, None);
        let caller = json!({"name":"keeper","capabilities":["seats.manage","settings.set"]});
        let key = "inject.aftlog_model";
        let words = |names: &[&str]| Value::Array(names.iter().map(|w| Value::Str((*w).to_owned())).collect());
        let held = words(&["codex", "seat:old-seat:local-model"]);
        fs::write(&path, json!({(key): ["codex", "seat:old-seat:local-model"]}).to_string()).unwrap();
        let read = || {
            let doc: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            val::from_serde(&doc[key])
        };
        // An ordinary write of the key without identity.add is still refused, even one that reads like a relabel.
        let product = duty.fold().get("fleet").unwrap();
        let gate = CallerGate::from_caller(&caller, duty.fold());
        let opts = SetOpts { because: "point the reader elsewhere", pin: true, ..Default::default() };
        let ordinary = product.set_key(key, words(&["codex", "seat:new-seat:local-model"]), "keeper", &opts, &|k| gate.admit_key(product, k));
        assert!(!matches!(ordinary, WriteResult::Wrote { .. }), "{ordinary:?}");
        assert_eq!(read(), held);
        // A relabel that also adds a word, or that swaps in a third name, is refused.
        for forged in [&["codex", "seat:new-seat:local-model", "router"][..], &["codex", "seat:third-seat:local-model"]] {
            let mut change = duty.plan_seat_rename("old-seat", "new-seat", &caller).unwrap().pop().unwrap();
            change.after = words(forged);
            let refusal = change.apply(&duty).err().unwrap();
            assert!(refusal.contains("identity.add"), "{refusal}");
            assert_eq!(read(), held);
        }
        // The pure relabel moves without identity.add, its undo moves it back, and the ledger names each as a relabel.
        let undo = duty.plan_seat_rename("old-seat", "new-seat", &caller).unwrap().pop().unwrap().apply(&duty).unwrap();
        assert_eq!(read(), words(&["codex", "seat:new-seat:local-model"]));
        undo.apply(&duty).unwrap();
        assert_eq!(read(), held);
        let why: Vec<String> = fs::read_to_string(root.join("settings-changes.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["why"].as_str().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(why, ["relabel old-seat -> new-seat by seat rename", "relabel new-seat -> old-seat by seat rename"]);
        fs::remove_dir_all(root).unwrap();
    }

    /// REVIEW: only identity.add, the grant on adding a reader or route, gives way to a relabel; a key another grant
    /// guards still asks for it. And a rename to a family or provider word is refused, as one from such a word is: a
    /// seat reference renamed to a family word would select the whole family.
    #[test]
    fn a_relabel_skips_identity_add_alone_and_never_renames_to_a_family_word() {
        use serde_json::json;
        use std::fs;
        let root = std::env::temp_dir().join(format!("g5relabel-narrow-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        let path = root.join("settings.json");
        let duty = SettingsDuty::with_homes(&root, None);
        let caller = json!({"name":"keeper","capabilities":["seats.manage","settings.set"]});
        fs::write(&path, json!({"tool_secrets.age_recipients":["old-seat"]}).to_string()).unwrap();
        let change = duty.plan_seat_rename("old-seat", "new-seat", &caller).unwrap().pop().unwrap();
        let grant = change.grants().iter().find(|g| g.capability == "tool_secrets.grant").cloned();
        assert!(matches!(grant.as_ref().map(|g| &g.answer), Some(GrantAnswer::Missing(why)) if why.contains("tool_secrets.age_recipients")), "{grant:?}");
        let refusal = change.apply(&duty).err().unwrap_or_default();
        assert!(refusal.contains("tool_secrets.age_recipients") && refusal.contains("tool_secrets.grant"), "{refusal}");
        fs::write(&path, json!({"mood.lead_seat":"old-seat","seats.name_families":["pond=duck"]}).to_string()).unwrap();
        let refusal = duty.plan_seat_rename("old-seat", "Duck", &caller).err().unwrap_or_default();
        assert!(refusal.contains("Duck") && refusal.contains("family"), "{refusal}");
        assert!(!root.join("settings-changes.jsonl").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_whole_seat_references_move() {
        let text = "@pond:A=1 cc@pond pond pond=1 pond:2 a+pond/8+b seats/pond/a pond/a pond-x prefix.pond set_by=pond";
        assert_eq!(rewrite(text, "pond", "lake"), ("@lake:A=1 cc@pond lake lake=1 lake:2 a+lake/8+b seats/pond/a pond/a pond-x prefix.pond set_by=pond".to_owned(), 5));
    }
}
