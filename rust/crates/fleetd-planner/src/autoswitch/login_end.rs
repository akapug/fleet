//! THE FLEET HOME'S OWN LOGIN RUNS OUT. A refresh login ends at a date it carries, and with it every seat on the
//! fleet home; after that the usage read answers "no live access token", which is no wall, so the pass held for
//! good. From `autoswitch.login_end_leave_s` before that date the ending login is a reason to switch, through the
//! same candidates, proofs and pick as a wall. It is never a HARD wall: the home still serves until the end, and a
//! walled account serves nothing, so with nowhere to go the pass holds, says so once and looks again every pass. A
//! login that did not read, or that carries no end date, is UNKNOWN and never a reason.
use super::{login, rule, Pass, Row};
use serde_json::{json, Value};
use std::path::Path;

/// The state key of the one notice: the account whose ending login had nowhere to go.
const TOLD: &str = "login_end_told";

/// The fleet home is being left because its own login ends.
pub(super) struct Leaving {
    pub until: f64,
    /// What the pass says it fired on.
    pub why: String,
    /// No usage wall fired beside it, so the account itself still has room: a healthy copy of the same account will do.
    pub alone: bool,
}

impl Pass<'_> {
    pub(super) fn leave_s(&self) -> f64 {
        self.num("autoswitch.login_end_leave_s").max(0.0)
    }

    /// When the login in `home` ends, or why that is UNKNOWN. One with no refresh token has ended once its access token has.
    pub(super) fn login_ends(&self, home: &Path) -> Result<f64, &'static str> {
        let l = login(home, self.now, self.num("autoswitch.token_margin_s"), self.bytes("autoswitch.claude_json_max_bytes")).ok_or("its login did not read")?;
        match l.refresh_digest {
            Some(_) if l.refresh_until > 0.0 => Ok(l.refresh_until),
            Some(_) => Err("it names no end date"),
            None if l.live => Err("it holds an access token and no refresh login"),
            None if l.refresh_until > 0.0 => Ok(l.refresh_until.min(self.now)),
            None => Ok(self.now),
        }
    }

    /// The fleet home's login inside its leave window, or None; `lines` says what will happen, when and why from
    /// `autoswitch.chain_warn_s` before the window opens.
    pub(super) fn leaving(&self, home: &Path, account: &str, lines: &mut Vec<String>) -> Option<Leaving> {
        let bar = self.leave_s();
        if bar <= 0.0 { return None; }
        let until = match self.login_ends(home) {
            Ok(until) => until,
            Err(why) => {
                lines.push(format!("login end {account}: UNKNOWN ({why}), never a reason to switch"));
                return None;
            }
        };
        let left = until - self.now;
        if left < bar {
            let verb = if left > 0.0 { "ends" } else { "ended" };
            return Some(Leaving { until, why: format!("login end: its own refresh login {verb} {} (autoswitch.login_end_leave_s {})", rule::short(Some(until)), rule::g(bar)), alone: true });
        }
        if left < bar + self.num("autoswitch.chain_warn_s") {
            lines.push(format!("login end {account}: its own refresh login ends {} ({:.1} h left), and every seat on the fleet home stops with it; fleet WILL leave it from {} \
(autoswitch.login_end_leave_s {}) for a pool account with a live login and room, unless it is signed in again first",
                rule::short(Some(until)), left / 3600.0, rule::short(Some(until - bar)), rule::g(bar)));
        }
        None
    }

    /// The fleet home's login reads healthy, or the fleet home moved: the next one that ends is news again.
    pub(super) fn rearm_login_end(&mut self) {
        if !self.get(TOLD).is_null() { self.set(TOLD, Value::Null); }
    }

    /// No account has both a live login and room: the keeper of the accounts (else the lead) and the owner's headroom page are told once for this login.
    pub(super) fn nowhere_to_go(&mut self, account: &str, leaving: &Leaving, rows: &[Row], lines: &mut Vec<String>) {
        lines.push(format!("no account has both a live login and room: nothing switched; looked for again every pass until one has or {account} is signed in again"));
        if self.dry {
            lines.push("WOULD tell the accounts' keeper and the owner once (nothing sent)".into());
            return;
        }
        if !self.state_readable {
            lines.push("login end notice UNKNOWN: the autoswitch state did not read; nothing sent".into());
            return;
        }
        if self.get(TOLD).as_str() != Some(account) {
            let spares: Vec<String> = rows.iter().filter(|r| !r.excluded && r.pool && r.why.as_deref() != Some(super::RETIRING)).map(|r| {
                let reset = r.w.as_ref().and_then(|w| w.resets_at).map(|at| format!(", resets {}", rule::short(Some(at)))).unwrap_or_default();
                format!("{}: {}{reset}", r.email, r.why.as_deref().unwrap_or("not picked"))
            }).collect();
            let body = format!("fleet-autoswitch RED: the fleet home's account {account} is at its {}. No pool account has both a live login and room ({}), so nothing was \
switched; fleet looks again every pass and moves as soon as one has. Sign {account} in again in Orca, or every seat on the fleet home stops when its login ends.",
                leaving.why, if spares.is_empty() { "the pane host lists no other".into() } else { spares.join("; ") });
            let keeper = fleetd_seats::realms::keeper_of(&self.root, None, &["autoswitch", fleetd_seats::here!()]);
            let told = self.page_to(Ok(keeper.or_else(|| Some(self.s.text("seats.integrator_seat")).filter(|l| !l.trim().is_empty()))), &body, &format!("autoswitch/login-end/{}/{}", rule::measured_key(account), rule::g(leaving.until.floor())));
            if told.starts_with("page: ") || told.ends_with("posted") { self.set(TOLD, json!(account)); }
            lines.push(told);
        }
        self.page_headroom(rows, true, lines);
    }
}
