use super::*;

impl Pass<'_> {
    // -- the candidates ----------------------------------------------------------------------------------------------
    pub(super) fn candidates(&mut self, accounts: &[HostAccount], retiring: &str, leaving: Option<&login_end::Leaving>) -> Vec<Row> {
        let floor = leaving.map_or(self.now + self.leave_s(), |l| l.until.max(self.now));
        let on = self.alias_target();
        let (max, margin) = (self.bytes("autoswitch.claude_json_max_bytes"), self.num("autoswitch.token_margin_s"));
        // A login chain two copies hold has two refreshers: a refresh of one breaks the other.
        let mut chains: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
        let homes = accounts.iter().map(|a| PathBuf::from(&a.home)).chain(self.alias_target());
        for home in homes.filter_map(|h| real(&h)) {
            if let Some(key) = login(&home, self.now, margin, max).and_then(|l| l.refresh_digest) {
                chains.entry(key).or_default().insert(home);
            }
        }
        // Group managed ids by email so duplicate entries of one address take only a copy that reads ok.
        let any_host_reading = accounts.iter().any(|a| !a.reading.is_unread());
        let mut by_email: BTreeMap<String, Vec<&HostAccount>> = BTreeMap::new();
        for a in accounts {
            if !a.email.is_empty() {
                by_email.entry(a.email.to_lowercase()).or_default().push(a);
            }
        }
        let mut rows = Vec::new();
        for a in accounts {
            let mut row = Row {
                id: a.id.clone(),
                email: a.email.clone(),
                home: a.home.clone(),
                pool: true,
                reading_at: a.reading.updated_at(),
                host_active: a.active,
                ..Row::default()
            };
            let home = Path::new(&a.home);
            let l = (!a.home.is_empty() && home.is_dir()).then(|| login(home, self.now, margin, max)).flatten();
            let peers = by_email.get(&a.email.to_lowercase()).map(Vec::as_slice).unwrap_or(&[]);
            let host_why = host_reading_why(a, peers, any_host_reading);
            row.why = Some(if a.email == retiring && (real(home) == on || leaving.is_none_or(|l| !l.alone)) {
                RETIRING.into()
            } else if self.rule.excluded(&a.email) {
                row.excluded = true;
                "project-homed team account (excluded by owner)".into()
            } else if let Some(l) = l.as_ref().filter(|l| !l.plan.starts_with(&self.rule.pool_plan)) {
                row.pool = false;
                format!("not a {} account ({})", self.rule.pool_plan, l.plan)
            } else if let Some(why) = host_why {
                if !peers.iter().any(|p| p.reading.is_ok()) && l.is_some() && !a.email.is_empty() {
                    let mut probe = Row { pool: true, switchable: true, ..Row::default() };
                    let reading = self.usage(&a.email).0.ok().or_else(|| {
                        self.remembered(&a.email, self.rule.blind)
                            .map(|h| rule::held_reading(&self.rule, &h, &mut probe, self.now))
                    });
                    probe.w = reading.filter(|r| r.percent.is_some());
                    row.login_blocks_room = probe.w.is_some() && self.rule.verdict(&probe, false).0;
                }
                why
            } else if a.home.is_empty() || !home.is_dir() {
                "the host names no home for it".into()
            } else if l.as_ref().is_none_or(|l| l.refresh_digest.is_none() || l.refresh_until <= floor) {
                // This observation is for the owner alert only. It never makes a login-blocked row eligible.
                // An absent/unreadable login cannot establish the pool plan: do not guess which account to fix.
                if l.is_some() && !a.email.is_empty() {
                    let mut probe = Row { pool: true, switchable: true, ..Row::default() };
                    let reading = self.usage(&a.email).0.ok().or_else(|| {
                        self.remembered(&a.email, self.rule.blind)
                            .map(|h| rule::held_reading(&self.rule, &h, &mut probe, self.now))
                    });
                    probe.w = reading.filter(|r| r.percent.is_some());
                    row.login_blocks_room = probe.w.is_some() && self.rule.verdict(&probe, false).0;
                }
                match &l {
                    None => "its host home holds no login".into(),
                    Some(l) if l.refresh_digest.is_some() && l.refresh_until > self.now => format!("its own login ends {}, {}", rule::short(Some(l.refresh_until)),
                        if leaving.is_some() { "no later than the fleet home's" } else { "inside autoswitch.login_end_leave_s" }),
                    Some(_) => "its host copy has no live refresh chain".into(),
                }
            } else if let Some(others) = l.as_ref().and_then(|l| l.refresh_digest.as_ref()).and_then(|key| chains.get(key)).filter(|c| c.len() > 1) {
                format!("its chain may be shared with {} (two refreshers)", others.iter().filter(|o| real(home).as_ref() != Some(*o))
                    .map(|o| o.display().to_string()).collect::<Vec<_>>().join(", "))
            } else {
                String::new()
            });
            if row.why.as_deref() != Some("") {
                rows.push(row);
                continue;
            }
            let l = l.expect("checked above");
            row.why = None;
            row.switchable = true;
            row.switch_until = Some(l.refresh_until);
            match if l.live { self.usage(&a.email).0 } else { Err("its short sign-in token has run out (no live access token)".into()) } {
                Ok(r) => {
                    row.basis = Some(MEASURED.into());
                    self.remember(&a.email, &r);
                    row.w = Some(r);
                }
                Err(err) => match self.remembered(&a.email, false) {
                    None => {
                        row.basis = Some(UNMEASURED.into());
                        row.unmeasured = true;
                        row.why = Some(format!("unmeasured: no live token and no reading ({err})"));
                    }
                    Some(h) => {
                        row.unread = Some(err);
                        row.w = Some(rule::held_reading(&self.rule, &h, &mut row, self.now));
                    }
                },
            }
            rows.push(row);
        }
        rows
    }

    pub(super) fn with_observed(&self, rows: &mut [Row]) {
        for row in rows.iter_mut().filter(|r| r.switchable && (r.unmeasured || r.basis.as_deref().is_some_and(|b| b != MEASURED))) {
            if let Some(h @ Held::Observed(_)) = self.remembered(&row.email, true) {
                row.unmeasured = false;
                row.reading_until = None;
                row.w = Some(rule::held_reading(&self.rule, &h, row, self.now));
            }
        }
    }

    pub(super) fn prove_rows(&mut self, rows: &mut [Row], hard: bool, run: bool) -> Vec<String> {
        let models = self.rule.models.clone();
        let mut held = self.get("proofs").as_object().cloned().unwrap_or_default();
        let (mut lines, mut wrote) = (Vec::new(), false);
        for row in rows.iter_mut() {
            if !row.switchable || row.basis.as_deref() == Some(MEASURED) || models.is_empty()
                || row.w.is_some() && !self.rule.verdict(row, hard).0 || row.w.is_none() && !(hard && row.unmeasured) {
                continue;
            }
            let key = rule::measured_key(&row.email);
            let mut mine = held.get(&key).and_then(Value::as_object).cloned().unwrap_or_default();
            let mut answers: BTreeMap<String, Value> = BTreeMap::new();
            let held_r = self.newest_held(&row.email);
            if let Some(o) = rule::observed(&self.s.words("capacity.observed_readings"), &row.email, held_r.map(|h| h.2), held_r.and_then(|h| h.1), self.now) {
                for m in &models {
                    let pct = if o.week_pct >= self.rule.hard_wall { Some(("week", o.week_pct)) } else {
                        o.subs.get(&format!("7d-{}", m.to_lowercase())).filter(|p| **p >= self.rule.hard_wall).map(|p| (m.as_str(), *p))
                    };
                    if let Some((what, p)) = pct {
                        answers.insert(m.clone(), json!({"ok": false, "why": format!("{what} {}% used by the owner's reading ({})", rule::g(p), o.says), "at": self.now}));
                    }
                }
            }
            let mut todo = Vec::new();
            for m in &models {
                if answers.contains_key(m) {
                    continue;
                }
                let old = &mine.get(m).cloned().unwrap_or(Value::Null);
                let fresh = old["at"].as_f64().is_some_and(|at| (0.0..=self.rule.proof_fresh_s).contains(&(self.now - at)));
                let served: Vec<String> = old["served"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
                if fresh && (old["ok"] == false || run && (old["ok"].is_null() || old["ok"] == true && rule::model_evidence(m, &served) == Some(true))) {
                    answers.insert(m.clone(), old.clone());
                } else {
                    todo.push(m.clone());
                }
            }
            let refused = models.iter().any(|m| answers.get(m).is_some_and(|a| a["ok"] == false));
            if !run && !refused {
                continue;
            }
            if !todo.is_empty() && !refused && self.dry {
                row.proof = Some(PENDING.into());
                row.proof_why = Some(format!("WOULD prove {} with one request each", todo.join(", ")));
                lines.push(format!("  proof {}: {}", row.email, row.proof_why.as_deref().unwrap_or_default()));
                continue;
            }
            for m in todo.iter().filter(|_| run && !refused) {
                let got = self.seams.prove(&row.home, m);
                let a = json!({"ok": got.ok, "why": got.why, "at": self.now, "served": got.served});
                answers.insert(m.clone(), a.clone());
                mine.insert(m.clone(), a);
                wrote = true;
                if got.ok == Some(false) {
                    break;
                }
            }
            let word = |a: Option<&Value>| match a.map(|a| &a["ok"]) { Some(Value::Bool(true)) => "served", Some(Value::Bool(false)) => "REFUSED", _ => "unproven" };
            let said: Vec<String> = models.iter().map(|m| format!("{m} {} ({})", word(answers.get(m)),
                answers.get(m).and_then(|a| a["why"].as_str()).unwrap_or("not run"))).collect();
            if let Some(first) = models.iter().find(|m| answers.get(*m).is_some_and(|a| a["ok"] == false)) {
                row.takeable = Some(false);
                row.proof = Some("refused".into());
                row.proof_why = Some(format!("cannot take seats on {first}: {}", answers[first]["why"].as_str().unwrap_or_default()));
            } else if models.iter().all(|m| answers.get(m).is_some_and(|a| a["ok"] == true)) {
                row.proven = true;
                row.proof = Some("proven".into());
                row.proof_why = Some(format!("proven: {}", said.join(", ")));
            } else {
                row.proof = Some("unproven".into());
                row.proof_why = Some(format!("unproven: {}", said.join(", ")));
            }
            lines.push(format!("  proof {}: {}", row.email, said.join(", ")));
            held.insert(key, Value::Object(mine));
        }
        if wrote {
            self.set("proofs", Value::Object(held));
        }
        lines
    }

    /// (target, rows, proof lines) of one pick: `blind` lets the owner's readings stand in and runs the proofs.
    pub(super) fn pick_plan(&mut self, mut rows: Vec<Row>, hard: bool, blind: bool) -> (Option<usize>, Vec<Row>, Vec<String>) {
        if blind {
            self.with_observed(&mut rows);
        }
        let proofs = self.prove_rows(&mut rows, hard, blind);
        let target = rule::choose(&self.rule, &mut rows, hard, self.now);
        (target, rows, proofs)
    }

    /// Opaque keys and the switch's own reasons only, bound to the active account and the settings stamp. The host can list
    /// one account twice: its answer is the copy a switch would take, never a dead copy listed beside a living one.
    pub(super) fn evidence(&self, rows: &[Row], retiring: &str) -> (Value, Value) {
        let ok: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].ok && rows[i].switchable).collect();
        let mut order: Vec<String> = Vec::new();
        for key in self.rule.rank(&ok, rows, self.now).iter().map(|&i| rule::measured_key(&rows[i].email)) {
            if !order.contains(&key) { order.push(key); }
        }
        let mut answers: BTreeMap<String, &Row> = BTreeMap::new();
        for r in rows.iter().filter(|r| !r.email.is_empty()) {
            let held = answers.entry(rule::measured_key(&r.email)).or_insert(r);
            if (r.switchable, r.ok) > (held.switchable, held.ok) { *held = r; }
        }
        let mut ends = vec![self.now + self.rule.max_age_s];
        for r in rows {
            let w = r.w.clone().unwrap_or_default();
            ends.extend([r.switch_until, w.resets_at, w.session_resets_at, w.next_reset_at].into_iter().flatten().filter(|at| *at > self.now));
            ends.extend(r.reading_until.filter(|_| r.ok));
        }
        let config = evidence::config_stamp(&self.s);
        let reasons: Map<String, Value> = answers.iter().map(|(key, r)| (key.clone(), json!(r.why))).collect();
        let evidence = json!({"v": 1, "at": self.now, "until": ends.iter().copied().fold(f64::INFINITY, f64::min), "current": rule::measured_key(retiring),
                              "config": config, "order": order, "reasons": reasons});
        let mut proven = self.get("switch_proven").as_object().cloned().unwrap_or_default();
        for (key, r) in answers.into_iter().filter(|(_, r)| r.email != retiring) {
            proven.insert(key, json!({"switchable": r.switchable, "why": if r.switchable { None } else { r.why.clone() },
                                     "at": self.now, "until": r.switch_until.filter(|_| r.switchable)}));
        }
        (evidence, Value::Object(proven))
    }

    pub(super) fn row_lines(rows: &[Row]) -> Vec<String> {
        rows.iter().map(|r| {
            let w = r.w.as_ref().map(|w| format!(" weekly_all {}% resets {}", w.percent.map_or("None".into(), rule::g), rule::short(w.resets_at))).unwrap_or_default();
            format!("  {:<28} {}{w}{}", r.email, if r.ok { format!("ELIGIBLE ({}){}", r.basis.as_deref().unwrap_or("?"), r.why.as_deref().filter(|w| w.contains("last_resort_homes")).map(|w| format!(": {w}")).unwrap_or_default()) } else { format!("skip: {}", r.why.as_deref().unwrap_or("None")) },
                    r.observed.as_ref().map(|o| format!("; {o}")).unwrap_or_default())
        }).collect()
    }

    /// What the pick did with switchrule.last_resort_homes, for the switch's lines and notice: the target taken as a last
    /// resort, or the last resorts passed over for it; empty when no last resort was eligible.
    pub(super) fn last_resort_said(&self, rows: &[Row], t: &Row) -> String {
        if self.rule.last_resort(&t.email) {
            return format!(" {} is a last resort (switchrule.last_resort_homes), taken because no other account has room.", t.email);
        }
        let passed: Vec<&str> = rows.iter().filter(|r| r.ok && r.email != t.email && self.rule.last_resort(&r.email)).map(|r| r.email.as_str()).collect();
        if passed.is_empty() { String::new() } else { format!(" It passed over {} (switchrule.last_resort_homes): {} has room.", passed.join(", "), t.email) }
    }

    pub(super) fn pick_said(r: &Row) -> String {
        let w = r.w.clone().unwrap_or_default();
        format!("{} ({}; weekly_all {}%, resets {})", r.email, r.basis.as_deref().unwrap_or("?"), w.percent.map_or("None".into(), rule::g), rule::short(w.resets_at))
    }

    pub(super) fn blind_answer(t: Option<&Row>) -> String {
        match t {
            None => "no account would be taken: nothing would switch".into(),
            Some(r) if r.proof.as_deref() == Some(PENDING) => format!("WOULD {}, then select {} if every one is served (else the next in reset order)",
                r.proof_why.as_deref().unwrap_or("WOULD prove it").trim_start_matches("WOULD "), Self::pick_said(r)),
            Some(r) => format!("WOULD select {}", Self::pick_said(r)),
        }
    }
}
