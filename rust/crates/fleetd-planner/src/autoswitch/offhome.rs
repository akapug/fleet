use super::*;

impl Pass<'_> {
    pub(super) fn off_home(&mut self, threshold: Option<f64>, onto: Result<Option<(String, f64)>, String>) -> Vec<String> {
        let cap = OFF_HOME_GAUGE_MAX;
        let Some(alias) = self.alias() else { return vec![] };
        let census = self.pass_census();
        let mut lines = Vec::new();
        if let Ok(procs) = &census {
            lines.extend(self.prove_moves(&alias, procs));
            lines.extend(self.release_unknown(&alias, procs));
        }
        let pinned = self.pins(&alias, &census, &mut lines);
        let procs = match census {
            Ok(p) => p,
            Err(e) => {
                lines.push(format!("off home gauge UNKNOWN (the census is {e}): no off-home seat was read this pass"));
                return lines;
            }
        };
        let skip: Vec<PathBuf> = [real(&alias), self.alias_target()].into_iter().flatten().collect();
        let mut dirs: BTreeMap<PathBuf, OffHome> = BTreeMap::new();
        for p in procs.iter().filter(|p| p.claude && !p.child && !p.headless && !p.seat.as_ref().is_some_and(|s| pinned.contains(s))) {
            let Some(r) = p.home.as_deref().and_then(|h| real(Path::new(h))).filter(|r| !skip.contains(r) && r.is_dir()) else { continue };
            let e = dirs.entry(r).or_default();
            if let Some(seat) = p.seat.clone().filter(|s| !e.0.contains(s)) {
                e.0.push(seat);
            }
            if let Some(s) = p.session.clone().filter(|s| !s.is_empty()) {
                e.1.insert(s, p.seat.clone());
            }
        }
        if dirs.is_empty() {
            return lines;
        }
        let order: Vec<PathBuf> = dirs.keys().cloned().collect();
        let start = order.iter().position(|d| self.get("off_home_cursor").as_str() == Some(&d.display().to_string())).map_or(0, |i| i + 1);
        let picked: Vec<PathBuf> = (0..cap.min(order.len())).map(|i| order[(start + i) % order.len()].clone()).collect();
        if picked.len() < order.len() {
            lines.push(format!("off home: {} of {} account dirs gauged this pass (gauge cap {cap}); the rest follow on later passes", picked.len(), order.len()));
        }
        if let Some(last) = picked.last() {
            self.set("off_home_cursor", json!(last.display().to_string()));
        }
        let mv = self.s.get("autoswitch.off_home_move").as_bool() == Some(true);
        let records: BTreeMap<String, Value> = self.pass_records().unwrap_or_default().into_iter().collect();
        let mut notified = self.get("off_home_notified").as_object().cloned().unwrap_or_default();
        let (max, margin, window) = (self.bytes("autoswitch.claude_json_max_bytes"), self.num("autoswitch.token_margin_s"), REFUSAL_WINDOW_S);
        for dir in picked {
            let (seats, sessions) = dirs[&dir].clone();
            let label = if seats.is_empty() { "unnamed Claude".into() } else { seats.join(", ") };
            let Some(email) = email_of(&dir, max) else {
                lines.push(format!("off home {label} ({}): its config dir names no account: UNKNOWN, nothing moved or paged", dir.display()));
                continue;
            };
            let l = login(&dir, self.now, margin, max);
            let (reading, basis, err) = match if l.as_ref().is_some_and(|l| l.live) { self.usage(&email).0 } else { Err("no live access token".into()) } {
                Ok(r) => (Some(r), MEASURED, None),
                Err(err) => match self.remembered(&email, false) {
                    Some(h) => (Some(rule::held_reading(&self.rule, &h, &mut Row::default(), self.now)),
                                if matches!(h, Held::Reset { .. }) { "reset-since" } else { "remembered" }, None),
                    None => (None, "", Some(err)),
                },
            };
            let (mut problems, mut got) = (Vec::new(), Vec::new());
            if window > 0.0 {
                let new = self.session_refusals(&dir, &sessions, self.now - window, &mut problems);
                if sessions.is_empty() {
                    problems.extend(seats.iter().map(|s| format!("{s}: no hook session")));
                }
                got = self.cached(&email, new, self.now - window);
            }
            let (refusal_why, refusal_note) = self.refusal_wall(&got, "off the fleet home");
            let unknown = if problems.is_empty() { String::new() } else { format!("; refusals UNKNOWN ({})", problems.join("; ")) };
            if reading.is_none() && got.is_empty() {
                lines.push(format!("off home {label} on {email}: gauge unavailable ({}): UNKNOWN, nothing moved or paged{unknown}", err.unwrap_or_default()));
                continue;
            }
            if let Some(r) = &reading {
                if basis == MEASURED {
                    self.remember(&email, r);
                }
            }
            let account_excluded = self.rule.excluded(&email);
            let homed: BTreeMap<String, (String, String)> = seats.iter().filter_map(|s| {
                let rec = records.get(s).and_then(Value::as_object).filter(|m| m.get("error").is_none())?;
                self.held_on(rec, &dir).map(|held| (s.clone(), held))
            }).collect();
            let excluded = account_excluded || (!seats.is_empty() && homed.len() == seats.len());
            let why = refusal_why.clone().or_else(|| reading.as_ref().and_then(|r| self.rule.wall(r, threshold.map(|t| t * 100.0))));
            let pool = l.as_ref().is_some_and(|l| !l.plan.is_empty() && !self.rule.pool_plan.is_empty() && l.plan.starts_with(&self.rule.pool_plan));
            let order = if why.is_some() || excluded || !pool || basis != MEASURED { None } else {
                let resort = |e: &str| self.rule.last_resort(e);
                match (&onto, reading.as_ref().and_then(|r| r.resets_at)) {
                    (Ok(Some((home_email, _))), _) if *home_email != email && resort(home_email) && !resort(&email) => None,
                    (Ok(Some((home_email, _))), _) if *home_email != email && resort(&email) && !resort(home_email) => Some(format!(
                        "last resort: {email} is in switchrule.last_resort_homes and the fleet home's account {home_email} has room")),
                    (Ok(Some((home_email, home))), Some(own)) if *home_email != email && own > *home + ORDER_MARGIN_S => Some(format!(
                        "reset order: it resets {} and the fleet home's account {home_email} resets sooner ({}) with room", rule::short(Some(own)), rule::short(Some(*home)))),
                    _ => None,
                }
            };
            let mut reset = reading.as_ref().and_then(|r| r.resets_at);
            if refusal_why.is_some() && !self.dry {
                reset = self.remember_refused(&email, &got);
            }
            let gauge = reading.as_ref().map_or_else(|| format!("gauge unavailable ({})", err.clone().unwrap_or_default()),
                |r| format!("weekly_all {}% resets {} ({basis})", r.percent.map_or("None".into(), rule::g), rule::short(r.resets_at)));
            lines.push(format!("off home {label} on {email}: {gauge}{} -> {}{unknown}", if account_excluded { ", project-homed (excluded by owner), never moved".into() } else if excluded {
                                   format!(", {}, never moved", homed.values().map(|(label, _)| label.as_str()).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join("; "))
                               } else { String::new() },
                               match (&why, &order) {
                                   (Some(w), _) => format!("FIRE: {w}"),
                                   (None, Some(o)) => format!("MOVE: {o}"),
                                   (None, None) => refusal_note.clone().unwrap_or_else(|| "hold".into()),
                               }));
            let (why, turn_end) = match (why, order) {
                (Some(w), _) => (w, false),
                (None, Some(o)) => (o, true),
                (None, None) => continue,
            };
            let names: Vec<Option<String>> = if seats.is_empty() { vec![None] } else { seats.iter().cloned().map(Some).collect() };
            for seat in names {
                let subject = seat.clone().unwrap_or_else(|| dir.display().to_string());
                let key = self.rule.notice_key(seat.as_deref(), &email, &why, reset);
                let session = seat.as_deref().and_then(|s| self.record(s).ok().flatten()).and_then(|r| r["session"].as_str().map(str::to_owned));
                let seat_homed = seat.as_ref().and_then(|s| homed.get(s));
                let page = if let (false, Some((label, w))) = (account_excluded, seat_homed) {
                    Some((label.as_str(), format!("fleet-autoswitch RED: {subject} runs on {email}, which is at its {why}, and {w}. \
Nothing was switched: it needs a relaunch onto a home the fleet may use, or the owner's word.")))
                } else if excluded {
                    Some(("project-homed account", format!("fleet-autoswitch RED: {subject} runs on the project-homed account {email}, which is at its {why}. \
The owner's exclusion forbids moving it, so nothing was switched: it needs a relaunch onto a home the fleet may use, or the owner's word.")))
                } else if !pool {
                    lines.push(format!("off home {label} on {email}: not a switchable pool account, so it cannot be switched; nothing moved"));
                    continue;
                } else if seat.is_some() && session.as_deref().is_none_or(|s| Self::session_files(&alias, s, false).is_empty()) {
                    Some(("no transcript on the fleet home", format!("fleet-autoswitch RED: {subject} runs on {email}, which is at its {why}, and the fleet home \
does not hold its session {}'s transcript, so moving it would start a fresh conversation. Nothing was moved; it needs a seat move that carries the transcript.",
                        session.as_deref().unwrap_or("(none)"))))
                } else if let Err(cannot) = &onto {
                    Some(("the fleet home cannot take it", format!("fleet-autoswitch RED: {subject} runs on {email}, which is at its {why}, and the fleet home cannot \
take it this pass ({cannot}), so nothing was moved.")))
                } else if !mv {
                    Some(("autoswitch.off_home_move is off", format!("fleet-autoswitch RED: {subject} runs on its own home {}, whose account {email} is at its {why}. \
The move onto the fleet home is off (autoswitch.off_home_move), so nothing was switched.", dir.display())))
                } else {
                    None
                };
                if let Some((what, body)) = page {
                    if turn_end {
                        // Nothing is walled: a seat the reset order cannot move holds where it is, and no lead is paged.
                        lines.push(format!("off home {subject}: holds ({what}); nothing moved"));
                        continue;
                    }
                    if self.dry {
                        lines.push(format!("off home {label}: WOULD page its lead ({what})"));
                    } else if notified.contains_key(&key) {
                        lines.push(format!("off home {label}: paged already for this wall"));
                    } else {
                        lines.push(self.page_lead(seat.as_deref(), &body, &key));
                        notified.insert(key, json!(self.now));
                    }
                    continue;
                }
                if seat.as_ref().is_some_and(|s| self.get("off_home_pending").get(s.as_str()).is_some()) {
                    lines.push(format!("off home {subject}: its move is PENDING (above); nothing asked again"));
                    continue;
                }
                if self.dry {
                    lines.push(format!("off home {subject}: WOULD move it onto the fleet home {} and relaunch its session{}", alias.display(),
                                       if turn_end { " at its turn end" } else { "" }));
                    continue;
                }
                if !self.moves {
                    lines.push(format!("off home {subject}: WAITS: this pass's caller holds no autoswitch.run, so it moves no seat; nothing was written"));
                    let key = format!("{key}|no-grant");
                    if !turn_end && !notified.contains_key(&key) {
                        lines.push(self.page_lead(seat.as_deref(), &format!("fleet-autoswitch RED: {subject} runs on {email}, which is at its {why}; the move onto the fleet \
home waits on the timer's autoswitch.run grant, so it still burns that account."), &key));
                        notified.insert(key, json!(self.now));
                    }
                    continue;
                }
                // A reset-order move duty 2 refused (background work, a hold, no pane) is not asked again for ORDER_RETRY_S:
                // nothing is walled, and each ask writes the record and seeds the home's trust.
                let refused_at = seat.as_ref().and_then(|s| self.get("off_home_order_refused").get(s.as_str()).and_then(Value::as_f64));
                if turn_end && refused_at.is_some_and(|at| self.now - at < ORDER_RETRY_S) {
                    lines.push(format!("off home {subject}: its reset-order move was refused {}s ago; asked again after {}s", rule::g((self.now - refused_at.unwrap_or(self.now)).round()), rule::g(ORDER_RETRY_S)));
                    continue;
                }
                let mut held = self.get("off_home_unknown").as_object().cloned().unwrap_or_default();
                if seat.as_ref().is_some_and(|s| held.contains_key(s)) {
                    lines.push(format!("off home {subject}: a move whose stop is UNKNOWN is held across wall changes; read its liveness before any start"));
                    continue;
                }
                let (how, detail) = match &seat {
                    Some(s) => {
                        let live: Vec<&Proc> = procs.iter().filter(|p| p.claude && !p.child && !p.headless && p.seat.as_deref() == Some(s.as_str())).collect();
                        match live.as_slice() {
                            [p] if p.session.as_deref().is_some_and(|x| !x.is_empty()) =>
                                self.move_seat(s, p.session.as_deref().unwrap_or_default(), &dir, &alias,
                                    &if turn_end { format!("off-home {why} ({email})") } else { format!("off-home wall: {email} hit its {why}") }, turn_end),
                            [_] => (Moved::Refused, "its live process names no session; nothing was written".into()),
                            more => (Moved::Refused, format!("{} live processes name it, not exactly one; nothing was written", more.len())),
                        }
                    }
                    None => (Moved::Refused, "no seat names this process".into()),
                };
                if let (Moved::Unknown, Some(s)) = (&how, &seat) {
                    held.insert(s.clone(), json!(key));
                    self.set("off_home_unknown", Value::Object(held));
                }
                let ok = matches!(&how, Moved::Done(_));
                lines.push(format!("off home {subject}: {} ({detail})", match &how {
                    Moved::Done(_) => "moved onto the fleet home",
                    Moved::Kept => "move INCOMPLETE: its old process was stopped and the new one did not start",
                    Moved::Unknown => "move UNKNOWN: the new process did not start, and whether its old process ended did not read; nothing is started or retried",
                    Moved::Refused => "move REFUSED",
                }));
                if turn_end {
                    if let (Some(s), false) = (&seat, ok) {
                        if how == Moved::Refused {
                            let mut refused = self.get("off_home_order_refused").as_object().cloned().unwrap_or_default();
                            refused.insert(s.clone(), json!(self.now));
                            self.set("off_home_order_refused", Value::Object(refused));
                            continue;
                        }
                    }
                }
                lines.push(if let Moved::Done(session) = &how {
                    if let Some(s) = &seat {
                        let mut pending = self.get("off_home_pending").as_object().cloned().unwrap_or_default();
                        pending.insert(s.clone(), json!({"at": self.now, "session": session, "email": email, "why": why, "key": key,
                                                         "from": dir.display().to_string(), "turn_end": turn_end}));
                        self.set("off_home_pending", Value::Object(pending));
                    }
                    format!("off home {subject}: PENDING until its process is seen on the fleet home holding its session")
                } else {
                    self.page_lead(seat.as_deref(), &format!("fleet-autoswitch RED: {subject} ran on {email} at its {why}; {}", match how {
                        Moved::Kept => format!("its old process was stopped for the move onto the fleet home, and the new one did not start ({detail}); it needs a start on the fleet home."),
                        Moved::Unknown => format!("the move onto the fleet home did not start its new process, and whether its old process ended is UNKNOWN ({detail}). Nothing was started and the move is held across wall changes: read its liveness (`fleet seat where {subject}`) before any start."),
                        _ => format!("the move onto the fleet home failed ({detail}), so it still burns that account."),
                    }), &format!("{key}|move-refused"))
                });
                if ok {
                    self.set("off_home_last_switch", json!(self.now));
                    self.set("off_home_seat", json!(seat));
                    self.set("off_home_from", json!(email));
                }
            }
        }
        self.set("off_home_notified", Value::Object(notified));
        lines
    }
}
