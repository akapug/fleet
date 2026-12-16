//! `contests` (gen3 parts/contest_projection.py, read by parts/meld.py's verb): converge's replay over the signed rows, per
//! typed round from explicit CONTEST lines, never prose. A query only: nothing is written. The answer carries the projection
//! gen3's transport carries (contests, aggregates, scope, unreadable_rooms), each object in gen3's key order, since
//! `contests --json` prints the raw answer. Landed comes only from a typed land receipt; that read (contest_projection.landed
//! over land/reads.py) is duty 04's (ledger row py_file:land/reads.py), so every contest here reads its landed sha as UNKNOWN
//! (null) until that duty answers it, as gen3 does for a caller with no checkout.

use super::*;

const UNKNOWN: &str = "UNKNOWN";

/// What a round's facts say of one seat: (seat, family, model), by casefolded seat.
type Facts = BTreeMap<String, (String, String, String)>;
type RoundEntry = (String, PyJson);

fn fam_or_unknown(s: &str) -> &str { if s.is_empty() { UNKNOWN } else { s } }

fn family_in(facts: &Facts, seat: &str) -> String {
    facts.get(&cf(seat)).map_or(UNKNOWN, |f| fam_or_unknown(&f.1)).into()
}

fn model_in(facts: &Facts, seat: &str) -> String {
    facts.get(&cf(seat)).map_or_else(|| UNKNOWN.into(), |f| f.2.clone())
}

fn texts(items: &[String]) -> PyJson { PyJson::Array(items.iter().map(|s| PyJson::str(s)).collect()) }
fn count(n: usize) -> PyJson { PyJson::int(n as i64) }
fn text_of(doc: &PyJson, key: &str) -> String { doc.get(key).and_then(PyJson::as_str).unwrap_or("").to_string() }
fn dump_field(doc: &PyJson, key: &str) -> String { doc.get(key).map(pyjson::dumps).unwrap_or_default() }
fn canon(seats: &[String], name: &str) -> String { seats.iter().find(|s| cf(s) == cf(name)).cloned().unwrap_or_else(|| UNKNOWN.into()) }

fn in_seat_order(seats: &[String], mut values: Vec<String>) -> Vec<String> {
    values.sort_by_key(|v| seats.iter().position(|s| cf(s) == cf(v)).unwrap_or(usize::MAX));
    values
}

fn sole_unique(pairs: &[(String, String)]) -> Option<&str> {
    let first = pairs.first()?.1.as_str();
    pairs.iter().all(|(_, v)| v == first).then_some(first)
}

/// `_round_card`: one round of one tip.
struct Round {
    round: i64,
    tip: String,
    best: String,
    best_family: String,
    judges: usize,
    readers: Vec<(String, String)>,
    reader_set_complete: bool,
    judge_set_complete: bool,
    findings: Vec<(String, String)>,
    reader_sums: (usize, usize),
    doc: PyJson,
}

impl Round {
    fn reads(&self, seat: &str) -> bool { self.readers.iter().any(|(s, _)| s == seat) }
    fn found_by(&self, seat: &str) -> bool { self.findings.iter().any(|(r, _)| r == seat) }
}

fn round_card(number: i64, tip: &str, claims: &[RoundEntry], facts: &Facts, seats: &[String]) -> Round {
    let (mut best_by_judge, mut built) = (Vec::<(String, String)>::new(), Vec::<(String, String)>::new());
    let (mut findings, mut finding_docs, mut readers) = (Vec::new(), Vec::new(), Vec::<String>::new());
    for (seat, fact) in claims {
        match text_of(fact, "kind").as_str() {
            "best" => match best_by_judge.iter_mut().find(|(j, _)| j == seat) {
                Some(slot) => slot.1 = text_of(fact, "seat"),
                None => best_by_judge.push((seat.clone(), text_of(fact, "seat"))),
            },
            "built" => built.push((seat.clone(), text_of(fact, "seat"))),
            "finding" => {
                let mut doc = fact.clone();
                doc.set("reader", PyJson::str(seat));
                doc.set("family", PyJson::str(&family_in(facts, seat)));
                findings.push((seat.clone(), dump_field(fact, "id")));
                finding_docs.push(doc);
                if !readers.contains(seat) { readers.push(seat.clone()); }
            }
            "review" if !readers.contains(seat) => readers.push(seat.clone()),
            _ => {}
        }
    }
    let best = sole_unique(&best_by_judge).filter(|_| best_by_judge.len() == seats.len()).map_or_else(|| UNKNOWN.into(), |c| canon(seats, c));
    let mut votes: Vec<(String, i64)> = Vec::new();
    for (_, chosen) in &best_by_judge {
        let seat = canon(seats, chosen);
        match votes.iter_mut().find(|(s, _)| *s == seat) {
            Some(slot) => slot.1 += 1,
            None => votes.push((seat, 1)),
        }
    }
    let mut ranked = votes.clone();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| cf(&a.0).cmp(&cf(&b.0))));
    let (pl_seat, pl_votes) = match ranked.as_slice() {
        [first, rest @ ..] if rest.first().is_none_or(|second| first.1 > second.1) && first.0 != UNKNOWN => first.clone(),
        _ => (UNKNOWN.to_string(), 0),
    };
    let builder = sole_unique(&built).map_or_else(|| UNKNOWN.into(), |b| canon(seats, b));
    let readers: Vec<(String, String)> = in_seat_order(seats, readers).into_iter().map(|s| { let f = family_in(facts, &s); (s, f) }).collect();
    let judges = in_seat_order(seats, best_by_judge.iter().map(|(j, _)| j.clone()).collect());
    let (best_family, reader_set_complete, judge_set_complete) = (family_in(facts, &best), readers.len() == seats.len(), best_by_judge.len() == seats.len());
    let readers_obj = readers.iter().map(|(seat, fam)| {
        let ids: Vec<PyJson> = findings.iter().zip(&finding_docs).filter(|((r, _), _)| r == seat).filter_map(|(_, d)| d.get("id").cloned()).collect();
        let found = findings.iter().any(|(r, _)| r == seat);
        (seat.clone(), PyJson::obj([("family", PyJson::str(fam)), ("found", PyJson::Bool(found)), ("found_ids", PyJson::Array(ids))]))
    }).collect();
    let doc = PyJson::obj([
        ("round", PyJson::int(number)),
        ("tip", PyJson::str(tip)),
        ("best", PyJson::obj([("seat", PyJson::str(&best)), ("judges", texts(&judges)), ("family", PyJson::str(&best_family))])),
        ("votes", PyJson::Object(votes.iter().map(|(s, n)| (s.clone(), PyJson::int(*n))).collect())),
        ("plurality", PyJson::obj([("seat", PyJson::str(&pl_seat)), ("family", PyJson::str(&family_in(facts, &pl_seat))), ("votes", PyJson::int(pl_votes)), ("of", count(best_by_judge.len()))])),
        ("builder_claims", PyJson::Array(built.iter().map(|(j, s)| PyJson::obj([("judge", PyJson::str(j)), ("seat", PyJson::str(s))])).collect())),
        ("built", PyJson::obj([("seat", PyJson::str(&builder)), ("family", PyJson::str(&family_in(facts, &builder)))])),
        ("readers", PyJson::Object(readers_obj)),
        ("reader_set_complete", PyJson::Bool(reader_set_complete)),
        ("judge_set_complete", PyJson::Bool(judge_set_complete)),
        ("findings", PyJson::Array(finding_docs)),
        ("reader_findings", PyJson::Array(Vec::new())),
    ]);
    Round {
        round: number, tip: tip.to_string(), best, best_family, judges: judges.len(), readers,
        reader_set_complete, judge_set_complete, findings, reader_sums: (0, 0), doc,
    }
}

/// `_one_epoch`: one converge epoch's record.
struct Contest {
    room: String,
    epoch: i64,
    topic: &'static str,
    participants: Vec<(String, String)>,
    rounds: Vec<Round>,
    outcome: &'static str,
    doc: PyJson,
}

/// `aggregates`: comparable observed winner/reader rates per round; no silent partial-judge or zero-reading denominator.
fn aggregates(contests: &[Contest], family: Option<&str>, topic: Option<&str>) -> Vec<PyJson> {
    let groups: BTreeSet<(&str, &str)> = contests.iter().flat_map(|c| c.participants.iter().map(move |p| (fam_or_unknown(&p.1), c.topic))).collect();
    let ratio = |a: usize, b: usize| if b > 0 { PyJson::Float(a as f64 / b as f64) } else { PyJson::Null };
    let mut cards = Vec::new();
    for (name, group_topic) in groups {
        if family.is_some_and(|f| !f.is_empty() && cf(f) != cf(name)) || topic.is_some_and(|t| !t.is_empty() && t != group_topic) {
            continue;
        }
        let (mut wins, mut wins_complete, mut findings_complete) = (0, 0, 0);
        let (mut readers, mut readers_found) = (BTreeSet::new(), BTreeSet::new());
        for c in contests.iter().filter(|c| c.topic == group_topic && c.participants.iter().any(|p| fam_or_unknown(&p.1) == name)) {
            for r in &c.rounds {
                if r.best_family == name && r.best != UNKNOWN && r.judges == c.participants.len() { wins += 1; }
                wins_complete += usize::from(r.judge_set_complete);
                findings_complete += usize::from(r.reader_set_complete);
                for (seat, fam) in &r.readers {
                    if fam == name {
                        let id = (&c.room, c.epoch, r.round, &r.tip, seat);
                        if r.found_by(seat) { readers_found.insert(id); }
                        readers.insert(id);
                    }
                }
            }
        }
        cards.push(PyJson::obj([
            ("family", PyJson::str(name)),
            ("topic", PyJson::str(group_topic)),
            ("complete_judged_rounds", count(wins_complete)),
            ("unanimous_best_rounds", count(wins)),
            ("win_rate_all_judges_unanimous", ratio(wins, wins_complete)),
            ("reader_rounds_observed", count(readers.len())),
            ("reader_rounds_with_finding", count(readers_found.len())),
            ("finding_rate_observed", ratio(readers_found.len(), readers.len())),
            ("complete_even_reader_denominator_rounds", count(findings_complete)),
            ("missing_unknown_excluded_from_rate", PyJson::str("incomplete judge/read sets; a partial rate here would compare invented samples, not objective quality")),
        ]));
    }
    cards
}

impl Door<'_> {
    /// `_one_epoch`: one converge epoch's typed rounds.
    fn one_epoch(&self, room: &str, epoch: i64, seed: &str, held: &Room, family: Option<&str>) -> Contest {
        let parties: Vec<String> = conveners(seed).pop().into_iter().chain(invited(seed)).filter(|p| !p.is_empty()).collect();
        let mut participants: Facts = converge::participants(seed).into_iter().map(|p| (cf(&p.seat), (p.seat, p.family, p.model))).collect();
        let mut by_round: BTreeMap<String, Vec<RoundEntry>> = BTreeMap::new();
        let mut metadata: BTreeMap<String, Facts> = BTreeMap::new();
        let (mut closes, mut aborted) = (Vec::new(), false);
        for said in held.said() {
            if said.epoch != Some(epoch) { continue; }
            let Some(seat) = parties.iter().find(|p| cf(p) == cf(&said.from)) else { continue; };
            if said.marker == Some("ABORT") { aborted = true; }
            if said.marker == Some("DONE") {
                if let Some(out) = meldblock::reported_outcome(&said.text) {
                    let field = |k: &str| PyJson::opt(out.get(k).map(String::as_str).filter(|v| k != "tip" || !v.is_empty()));
                    closes.push(PyJson::obj([
                        ("seat", PyJson::str(seat)), ("outcome", field("outcome")), ("tip", field("tip")),
                        ("bar", field("bar")), ("findings", field("findings")), ("next", field("next")),
                    ]));
                }
            }
            for claim in converge::contest_docs(&said.text).unwrap_or_default() {
                let key = format!("{}:{}", dump_field(&claim, "round"), text_of(&claim, "tip"));
                let label = |k: &str| claim.get(k).and_then(PyJson::as_str).filter(|v| !v.is_empty() && *v != UNKNOWN);
                let (fam, mdl, snapshot) = (label("family"), label("model"), participants.clone());
                for facts in [&mut participants, metadata.entry(key.clone()).or_insert(snapshot)] {
                    let e = facts.entry(cf(seat)).or_insert_with(|| (seat.clone(), UNKNOWN.into(), UNKNOWN.into()));
                    e.0.clone_from(seat);
                    if let Some(f) = fam { e.1 = f.to_string(); }
                    if let Some(m) = mdl { e.2 = m.to_string(); }
                }
                by_round.entry(key).or_default().push((seat.clone(), claim));
            }
        }
        let mut rounds: Vec<Round> = by_round.iter().map(|(key, claims)| {
            let (number, tip) = key.split_once(':').unwrap_or((key, ""));
            let mut unique: Vec<RoundEntry> = Vec::new();
            let mut seen = BTreeMap::new();
            for (seat, claim) in claims {
                if text_of(claim, "kind") == "finding" {
                    let k = (cf(seat), dump_field(claim, "id"));
                    if let Some(&at) = seen.get(&k) { unique[at] = (seat.clone(), claim.clone()); continue; }
                    seen.insert(k, unique.len());
                }
                unique.push((seat.clone(), claim.clone()));
            }
            round_card(number.parse().unwrap_or(0), tip, &unique, &metadata[key], &parties)
        }).collect();
        let complete = !rounds.is_empty() && rounds.iter().all(|r| r.reader_set_complete);
        let cards: Vec<(String, usize, PyJson)> = parties.iter().filter_map(|seat| {
            let fam = family_in(&participants, seat);
            if family.is_some_and(|f| cf(&fam) != cf(f)) { return None; }
            let chair = canon(&parties, seat);
            let chair_cf = cf(&chair);
            let mut ids: BTreeSet<(i64, &str, &str)> = BTreeSet::new();
            for r in &rounds {
                ids.extend(r.findings.iter().filter(|(rd, _)| cf(rd) == chair_cf).map(|(_, id)| (r.round, r.tip.as_str(), id.as_str())));
            }
            let rounds_read = rounds.iter().filter(|r| r.reads(seat)).count();
            let denom = complete.then_some(rounds_read);
            let per = denom.filter(|&d| d > 0).map_or(PyJson::Null, |d| PyJson::Float(ids.len() as f64 / d as f64));
            let doc = PyJson::obj([
                ("chair", PyJson::str(&chair)), ("family", PyJson::str(&fam)),
                ("readers_found", count(rounds.iter().filter(|r| r.found_by(seat)).count())),
                ("rounds_read", count(rounds_read)), ("rounds_total", count(rounds.len())),
                ("model", PyJson::str(&model_in(&participants, seat))),
                ("findings", count(ids.len())), ("findings_denominator", denom.map_or(PyJson::Null, count)),
                ("findings_per_reader_round", per),
            ]);
            Some((chair, rounds_read, doc))
        }).collect();
        for r in &mut rounds {
            let found: Vec<String> = cards.iter().filter(|(c, rr, _)| *rr > 0 && r.found_by(c)).map(|(c, _, _)| c.clone()).collect();
            let total = cards.iter().filter(|(c, _, _)| r.reads(c)).count();
            let mut sum_f = 0usize;
            let rf: Vec<PyJson> = cards.iter().map(|(chair, _, _)| {
                let n = r.findings.iter().filter(|(rd, _)| rd == chair).count();
                sum_f += n;
                PyJson::obj([
                    ("round", PyJson::int(r.round)), ("tip", PyJson::str(&r.tip)),
                    ("findings", count(n)), ("readers_found", texts(&found)), ("readers_total", count(total)),
                ])
            }).collect();
            r.reader_sums = (sum_f, total * cards.len());
            r.doc.set("reader_findings", PyJson::Array(rf));
        }
        let head = seed.split(" | convener=").next().unwrap_or("").replace(&format!("[MELD e:{epoch}] PROBLEM: "), "");
        let topic = converge::topic(seed);
        let outcome = if aborted { "abandon" } else { UNKNOWN };
        let topic_text: String = head.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(800).collect();
        let part_docs = parties.iter().map(|s| PyJson::obj([
            ("seat", PyJson::str(s)), ("family", PyJson::str(&family_in(&participants, s))), ("model", PyJson::str(&model_in(&participants, s))),
        ])).collect();
        let doc = PyJson::obj([
            ("room", PyJson::str(room)), ("epoch", PyJson::int(epoch)), ("topic", PyJson::str(topic)), ("topic_text", PyJson::str(&topic_text)),
            ("participants", PyJson::Array(part_docs)),
            ("family_findings", PyJson::Array(cards.into_iter().map(|(_, _, d)| d).collect())),
            ("rounds", PyJson::Array(rounds.iter().map(|r| r.doc.clone()).collect())),
            ("proposal_closes", PyJson::Array(closes)), ("outcome", PyJson::str(outcome)), ("landed_sha", PyJson::Null),
            ("proof", PyJson::str(if rounds.is_empty() { "no typed rounds" } else { "no native land record matched" })),
        ]);
        Contest {
            room: room.to_string(), epoch, topic, outcome,
            participants: parties.into_iter().map(|s| { let f = family_in(&participants, &s); (s, f) }).collect(),
            rounds, doc,
        }
    }

    /// `contests`: the converge epochs of one room, or of every meld room that moved in the last `hours`; and the rooms
    /// that would not read.
    fn contest_records(&self, room: Option<&str>, hours: i64, topic: Option<&str>, family: Option<&str>) -> (Vec<Contest>, Vec<String>) {
        let cutoff = crate::readop::now_epoch() - hours * 3600;
        let names: Vec<String> = match room {
            Some(r) => vec![r.to_string()],
            None => crate::readop::rooms(self.store, false).unwrap_or_default().into_iter().filter(|r| (is_minted(r) || is_pair(r)) && !r.starts_with("meld-blind-")).collect(),
        };
        let (mut out, mut unreadable) = (Vec::new(), Vec::new());
        for one in names {
            if room.is_none() {
                let Ok(m) = std::fs::metadata(self.store.room_path(&one)).and_then(|m| m.modified()) else {
                    unreadable.push(one);
                    continue;
                };
                if m.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64) < cutoff { continue; }
            }
            let got = read_checked(self.store, &one);
            if got.fault.is_some() { unreadable.push(one); continue; }
            let held = Room::of(got.rows.clone());
            if room.is_none() && !held.rows.iter().any(|r| meeting::row_time(r.get("ts").and_then(Value::as_str)).is_some_and(|t| t >= cutoff)) {
                continue;
            }
            for (epoch, _, seed, _) in held.seeds() {
                if converge::is_converge(&seed) && topic.is_none_or(|t| converge::topic(&seed) == t) {
                    out.push(self.one_epoch(&one, epoch, &seed, &held, family));
                }
            }
        }
        (out, unreadable)
    }

    /// The `contests` verb: `contests [ROOM] [--json] [--hours N] [--topic TAG] [--family F]`. The structured projection is the
    /// transport's answer either way; `--json` is the client's switch to print it.
    pub(super) fn contests(&self, mut args: Vec<String>) -> R<Answer> {
        switch(&mut args, "--json");
        let hours = match flag(&mut args, "--hours").filter(|h| !h.is_empty()) {
            None => 24,
            Some(h) => match h.parse::<i64>().ok().filter(|n| h.bytes().all(|b| b.is_ascii_digit()) && (1..=168).contains(n)) {
                Some(n) => n,
                None => return Err(self.refuse("contest_hours", &[])),
            },
        };
        let (topic, family) = (flag(&mut args, "--topic"), flag(&mut args, "--family"));
        if topic.as_deref().is_some_and(|t| !converge::TOPICS.contains(&t)) {
            return Err(self.refuse("contest_topic", &[kv("topics", converge::TOPICS.join(","))]));
        }
        let room = args[1..].iter().find(|w| !w.is_empty() && !w.starts_with("--")).cloned();
        let (got, unreadable) = self.contest_records(room.as_deref(), hours, topic.as_deref(), family.as_deref());
        let scope_fam = family.as_deref().filter(|f| !f.is_empty()).unwrap_or("ALL");
        let mut lines = Vec::new();
        for c in &got {
            if c.rounds.is_empty() {
                let who = if c.participants.is_empty() { UNKNOWN.to_string() } else { c.participants.iter().map(|(s, f)| format!("{s}({f})")).collect::<Vec<_>>().join(",") };
                lines.push(format!("{} typed=none participants={who} outcome={} sha=UNKNOWN topic={} (scope family={scope_fam})", c.room, c.outcome, c.topic));
                continue;
            }
            for r in &c.rounds {
                lines.push(format!(
                    "{} r{} best={} judges={}/{} findings={} readers={}/{} outcome={} sha=UNKNOWN (scope family={scope_fam})",
                    c.room, r.round, r.best, r.judges, c.participants.len(), r.findings.len(), r.reader_sums.0, r.reader_sums.1, c.outcome
                ));
            }
        }
        let notes = if !unreadable.is_empty() {
            vec![format!("{} unreadable room(s): contest evidence there is UNKNOWN, not zero", unreadable.len())]
        } else if got.is_empty() {
            vec!["no typed converge rounds: unknown data is not zero or no finding".to_string()]
        } else {
            Vec::new()
        };
        let aggregates = aggregates(&got, family.as_deref(), topic.as_deref());
        let scope = PyJson::obj([
            ("room", PyJson::opt(room.as_deref())),
            ("hours", if room.is_none() { PyJson::int(hours) } else { PyJson::Null }),
            ("topic", PyJson::str(topic.as_deref().filter(|t| !t.is_empty()).unwrap_or("ALL"))),
            ("family", PyJson::str(scope_fam)),
            ("model_family_labels", PyJson::str("launch self-report, never alias inference")),
            ("round_binding", PyJson::str("explicit round and full 40-hex tip; quoted/counting prose not parsed")),
            ("landed", PyJson::str("native applied land receipt exact room/epoch binding only; no proof = UNKNOWN")),
        ]);
        let extra = vec![
            ("contests".to_string(), PyJson::Array(got.into_iter().map(|c| c.doc).collect())),
            ("aggregates".to_string(), PyJson::Array(aggregates)),
            ("scope".to_string(), scope),
            ("unreadable_rooms".to_string(), texts(&unreadable)),
        ];
        Ok(Answer { lines, notes, extra, ..Answer::default() })
    }
}
