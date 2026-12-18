//! Seat references in raw overrides, not effective defaults, paths or recorded authors.
//! Reuse the settings writer for both directions. Never recreate a timer or overwrite a later edit.
use super::{catalog, products, timed, val, wordgrammar, Expected, Product, SetOpts, Value, WriteErr, WriteResult};
use crate::settings::{ops::WriteGate, CallerGate, SettingsDuty};

pub struct SeatSetting {
    product: Product,
    key: String,
    before: Value,
    after: Value,
    count: usize,
    caller: serde_json::Value,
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
        let mut missing = Vec::new();
        for name in ["fleet", "fab"] {
            let Some(product) = self.fold().get(name) else { continue };
            let (doc, why) = products::read_file_fresh(&product.own_path);
            if let Some(why) = why { return Err(format!("{name} settings: {why}")); }
            let doc = doc.unwrap_or_else(|| Value::Object(Vec::new()));
            let Value::Object(fields) = &doc else { return Err(format!("{name} settings: expected an object")) };
            for key in ["seats.name_families", "capacity.provider_families"] {
                for list in [product.cat.default_of(key), doc.get(key)].into_iter().flatten().filter_map(val::as_list) {
                    if list.iter().filter_map(Value::as_str).flat_map(|w| w.split('=')).any(|w| w.trim().eq_ignore_ascii_case(old)) {
                        return Err(format!("{old} is also a family or provider in {key}; cannot distinguish seat references"));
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
                if !gate.has_cap("settings.set") { missing.push(format!("{name} {key} requires settings.set")); }
                if let Err(why) = gate.admit_key(product, key) { missing.push(format!("{name} {why}")); }
                let entry = product.cat.entry(key).ok_or_else(|| format!("{name} settings {key} is not a canonical key"))?;
                if let Some(why) = catalog::value_error(key, &after, entry, Some(&product.state_root))
                    .or_else(|| catalog::write_error(key, &after, entry))
                    .or_else(|| wordgrammar::refusal(key, Some(entry), before, &after)) {
                    return Err(format!("{name} settings {key}: {why}"));
                }
                changes.push(SeatSetting { product: product.clone(), key: key.clone(), before: before.clone(), after, count, caller: caller.clone() });
            }
        }
        if !missing.is_empty() { return Err(missing.join("; ")); }
        Ok(changes)
    }
}

impl SeatSetting {
    pub fn product_name(&self) -> &'static str { self.product.name }
    pub fn count_line(&self) -> String { format!("{} settings {}: {}", self.product.name, self.key, self.count) }

    /// Return the exact inverse, with the same grant checks and raw-value comparison as the move.
    pub fn apply(mut self, settings: &SettingsDuty) -> Result<Self, String> {
        let gate = CallerGate::from_caller(&self.caller, settings.fold());
        let opts = SetOpts { because: "keep the same seat under its renamed label", pin: true, ..Default::default() };
        let admit = |key: &str| gate.admit_key(&self.product, key);
        match self.product.set_key_inner(&self.key, self.after.clone(), &gate.seat, &opts, &admit, Some(Expected::RawOverride(&self.before))) {
            Ok(WriteResult::Wrote { .. }) => {
                std::mem::swap(&mut self.before, &mut self.after);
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
        let denial = duty.plan_seat_rename("old-seat", "new-seat", &json!({"capabilities":["seats.manage"]})).err().unwrap();
        assert!(denial.contains("mood.lead_seat requires settings.set"));
        assert!(!root.join("settings-changes.jsonl").exists());
        seed(json!({"seats.integrator_seat":"old-seat"}));
        let refusal = plan().err().unwrap();
        assert!(refusal.contains("seats.integrator_seat") && refusal.contains("identity.add"), "{refusal}");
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

    #[test]
    fn only_whole_seat_references_move() {
        let text = "@pond:A=1 cc@pond pond pond=1 pond:2 a+pond/8+b seats/pond/a pond/a pond-x prefix.pond set_by=pond";
        assert_eq!(rewrite(text, "pond", "lake"), ("@lake:A=1 cc@pond lake lake=1 lake:2 a+lake/8+b seats/pond/a pond/a pond-x prefix.pond set_by=pond".to_owned(), 5));
    }
}
