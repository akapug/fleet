//! A spare can lose its refresh login days before the active account runs out. Check the host copies
//! without asking the provider for usage, refreshing anything, or changing switch eligibility.
use super::{login, HostAccount, Pass, HEADROOM_PAGED};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

const NOTICES: &str = "chain_notices";

impl Pass<'_> {
    pub(super) fn chain_life(&mut self, accounts: &[HostAccount], lines: &mut Vec<String>) {
        let max = self.bytes("autoswitch.claude_json_max_bytes");
        let margin = self.num("autoswitch.token_margin_s");
        let warn = self.num("autoswitch.chain_warn_s");
        // Orca can list the same account twice. A healthy copy means the account does not need a login.
        let mut pool = BTreeMap::new();
        for a in accounts {
            if a.email.is_empty() || self.rule.excluded(&a.email) { continue; }
            let Some(l) = (!a.home.is_empty()).then(|| login(Path::new(&a.home), self.now, margin, max)).flatten() else {
                lines.push(format!("chain life {}: UNKNOWN (login metadata unread)", a.email));
                continue;
            };
            if self.rule.pool_plan.is_empty() || !l.plan.starts_with(&self.rule.pool_plan) { continue; }
            let left = l.refresh_until - self.now;
            let live = l.refresh_digest.is_some() && left > 0.0;
            let reading = (live, left);
            let best = pool.entry(a.email.as_str()).or_insert(reading);
            if reading > *best { *best = reading; }
        }

        let mut notices = self.get(NOTICES).as_object().cloned().unwrap_or_default();
        let mut pending = Vec::new();
        for (email, (live, left)) in pool {
            let status = if !live { "dead" } else if left < warn { "expiring" } else { "healthy" };
            lines.push(format!("chain life {email}: remaining_s={} {status}", left.floor() as i64));
            if live && left >= warn {
                notices.remove(email);
                continue;
            }
            if self.dry || !self.state_readable { continue; }
            // Independent receipts: retry a held phone delivery without repeating the private chat row.
            let notice = notices.entry(email).or_insert_with(|| json!({}));
            if !notice.is_object() { *notice = json!({}); }
            // A chain warned as expiring that then dies is a new, worse state: the warning is said again once (12-14:
            // a spare warned "expiring" died silently with its week about to reset). A notice kept from before the
            // status was recorded reads as the expiring one it most likely was.
            let said = notice.get("status").and_then(Value::as_str).unwrap_or("expiring");
            if said != status {
                if status == "dead" { notice["posted"] = json!(false); notice["paged"] = json!(false); }
                notice["status"] = json!(status);
            }
            if notice["posted"] != true {
                let result = self.say(&format!("fleet-autoswitch: {status} refresh login; sign {email} in again in Orca."));
                if result == "posted" { notice["posted"] = json!(true); }
                else { lines.push(format!("chain warning: {result}")); }
            }
            if notice["paged"] != true && self.phone_alarm_enabled("headroom") { pending.push(email); }
        }
        if self.dry { return; }
        if !self.state_readable {
            lines.push("chain warnings UNKNOWN: autoswitch state unread; no notice sent".into());
            return;
        }
        // One generic phone notice for the batch. A just-delivered headroom login page already says this.
        let covered = self.dirty.contains(HEADROOM_PAGED) && self.get(HEADROOM_PAGED)["login_action"] == true;
        if !pending.is_empty() && (covered || self.phone_alarm(
            "Claude pool login needs renewal. Sign in again in Orca for the account(s) named in Fleet alerts.", lines)) {
            for email in pending { notices[email]["paged"] = json!(true); }
        }
        if !notices.is_empty() || self.get(NOTICES).is_object() {
            let updated = Value::Object(notices);
            if &updated != self.get(NOTICES) { self.set(NOTICES, updated); }
        }
    }
}
