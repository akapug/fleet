//! Meld epochs are judged from their room rows with the same reads the door's own `life` makes
//! (`meeting::lifecycle` over the epoch's spoken rows; `agreement::room_record_with` is consulted
//! only when a block carries a code tip, the one case `agreed` reads it). Rapid ends come from
//! `<global>/.state/rapid-melds.jsonl`, the records `rapid close` already writes.

use super::*;

const SETTING_DAYS: &str = "meld.dissent_days";
const SETTING_STALE_S: &str = "meld.dissent_stale_s";
const SETTING_TOPIC_CHARS: &str = "meld.dissent_topic_chars";
const SETTING_WHY_CHARS: &str = "meld.dissent_why_chars";

/// One judged meld epoch or rapid end, reduced to what the dissent scan compares.
struct Entry {
    /// The topic's match form: whitespace-normalized, casefolded; empty never matches.
    key: String,
    /// The same topic as a person reads it (whitespace-joined, bounded).
    topic: String,
    /// When the entry was decided, epoch seconds (the epoch's last move, a rapid end's `ended_at`).
    at: i64,
    /// The entry AGREED — the only kind that resolves a dissent.
    agreed: bool,
    /// The entry is itself a dissent: "closed" every side closed without agreement, "aborted" an
    /// ABORT ended it, "expired" the abandon bound passed, "split" the outcome blocks judge SPLIT
    /// while the meeting still runs (a rapid end's own word: split, quiet, expired).
    dissent: Option<&'static str>,
    /// The lifecycle's or the record's own words for the dissent.
    why: String,
    /// How a resolution names itself: `ROOM eN` or `rapid r:ID ROOM`.
    what: String,
    /// The seats the entry names.
    parties: Vec<String>,
    /// "meld" or "rapid" (for --json).
    source: &'static str,
    room: String,
    epoch: Option<i64>,
    /// The rapid record's id, or the epoch number as a string.
    id: String,
}

/// Whitespace-join and bound a topic's display text; the match key is the same text casefolded.
fn topic_pair(text: &str, topic_chars: usize) -> (String, String) {
    let shown: String = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(topic_chars).collect();
    let key = shown.to_lowercase();
    (shown, key)
}

/// `topic_of`: the seed's named topic — its PROBLEM text up to ` | convener=`, read the way
/// `contests`' topic_text reads it.
fn topic_of(seed: &str, epoch: i64, topic_chars: usize) -> (String, String) {
    let head = seed.split(" | convener=").next().unwrap_or("");
    topic_pair(&head.replace(&format!("[MELD e:{epoch}] PROBLEM: "), ""), topic_chars)
}

/// The stale bound as the census line prints it: whole days when the bound is a whole number of
/// days, else whole hours — a 36h bound must not read "1d" while the count uses 36h.
fn stale_label(stale_s: i64) -> String {
    if stale_s > 0 && stale_s % 86_400 == 0 {
        format!("{}d", stale_s / 86_400)
    } else {
        format!("{}h", stale_s.div_euclid(3_600).max(1))
    }
}

/// The epoch's own judgment when it is not already a closed-without-agreement dissent: SPLIT is a
/// dissent voiced while the meeting still runs — the same `agreement::judge` `meeting::agreed` runs
/// over the epoch's outcome blocks. -> the verdict's why when it judged SPLIT.
fn split_judged(blocks: &[agreement::JudgeRow], parties: &[String], style: &str) -> Option<String> {
    if blocks.is_empty() {
        return None;
    }
    let need = if style == "council" { parties.len() } else { 2 };
    let verdict = agreement::judge(blocks, need.max(2), &[]);
    (verdict.outcome == "SPLIT").then_some(verdict.why)
}

/// Every epoch of one meld room, judged, appended to `out`. The agreement record is fetched lazily,
/// once per room, only when an epoch's blocks carry a code tip — the one case `meeting::agreed`
/// consults it; `record` None then means "could not be read", as the door reads it too.
fn room_epochs(store: &ChatStore, team: &meeting::Norms, room: &str, cutoff: i64, now: i64, out: &mut Vec<Entry>, unreadable: &mut Vec<String>) {
    let topic_chars = store.settings().usize(SETTING_TOPIC_CHARS);
    let got = read_checked(store, room);
    if got.fault.is_some() {
        unreadable.push(room.to_string());
        return;
    }
    let held = Room::of(got.rows.clone());
    let seeds = held.seeds();
    if seeds.is_empty() {
        return;
    }
    // Each epoch's last move: when it was decided, and the window's clock.
    let mut last_at: BTreeMap<i64, i64> = BTreeMap::new();
    for (m, said) in held.rows.iter().zip(held.said.iter()) {
        let Some(s) = said.as_ref() else { continue };
        let Some(e) = s.epoch else { continue };
        let Some(t) = meeting::row_time(m.get("ts").and_then(Value::as_str)) else { continue };
        last_at.entry(e).and_modify(|x| *x = (*x).max(t)).or_insert(t);
    }
    let mut record_cache: Option<Option<RoomRecord>> = None;
    for (epoch, convener, seed, _idx) in seeds {
        let at = last_at.get(&epoch).copied().unwrap_or(epoch);
        if at < cutoff {
            continue;
        }
        let parties: Vec<String> = std::iter::once(convener.clone()).chain(invited(&seed)).collect();
        let spoken: Vec<meeting::Spoken> = held
            .rows
            .iter()
            .zip(held.said.iter())
            .filter_map(|(m, s)| {
                let s = s.as_ref().filter(|s| s.epoch == Some(epoch))?;
                Some(meeting::Spoken {
                    from: s.from.clone(),
                    text: s.text.clone(),
                    at: meeting::row_time(m.get("ts").and_then(Value::as_str)),
                    marker: s.marker.map(str::to_string),
                    ready: s.ready.map(i128::from),
                })
            })
            .collect();
        let fallback = if meeting::norms_search(&seed).is_some() { meeting::Norms::default() } else { team.clone() };
        let norms = meeting::read_norms(&seed, &fallback);
        let blocks: Vec<agreement::JudgeRow> = spoken
            .iter()
            .filter_map(|r| {
                meldblock::parse_outcome(&r.text).0.map(|block| {
                    agreement::JudgeRow::new(r.from.clone(), block, None, r.text.contains(SUBMIT))
                })
            })
            .collect();
        let needs_record = blocks
            .iter()
            .any(|b| meldblock::code_tip(b.block.get("tip").map(String::as_str)).is_some());
        let record: Option<&RoomRecord> = if needs_record {
            record_cache
                .get_or_insert_with(|| {
                    agreement::room_record_with(store, &store.global_dir, &agreement::TargetContext::default(), room).ok()
                })
                .as_ref()
        } else {
            None
        };
        let life = meeting::lifecycle(&spoken, &parties, now, &norms, record);
        let agreed = life.state == "agreed";
        // Every terminal non-AGREED end is a dissent — the lifecycle's own words say which: all sides
        // closed with no agreement, an ABORT, or the abandon bound. A meeting still running is a
        // dissent only once its outcome blocks judge SPLIT, the same `agreement::judge` `agreed` runs.
        let (dissent, why) = if agreed {
            (None, life.why)
        } else {
            match life.state.as_str() {
                "abandoned" if life.why.starts_with("every side closed") => (Some("closed"), life.why),
                "abandoned" if life.why == "ended by an ABORT" => (Some("aborted"), life.why),
                "abandoned" => (Some("expired"), life.why),
                _ => match split_judged(&blocks, &parties, norms.style()) {
                    Some(why) => (Some("split"), why),
                    None => (None, life.why),
                },
            }
        };
        let (topic, key) = topic_of(&seed, epoch, topic_chars);
        out.push(Entry {
            key,
            topic,
            at,
            agreed,
            dissent,
            why,
            what: format!("{room} e{epoch}"),
            parties,
            source: "meld",
            room: room.to_string(),
            epoch: Some(epoch),
            id: epoch.to_string(),
        });
    }
}

/// A rapid end's dissent kind: `split` voiced one, `went-quiet`/`timed-out` left the question
/// unresolved after engagement. `nobody-joined` is no dissent — the question never reached a second
/// seat — and `agreed` is the resolution, not a dissent.
fn rapid_kind(outcome: &str) -> Option<&'static str> {
    match outcome {
        "split" => Some("split"),
        "went-quiet" => Some("quiet"),
        "timed-out" => Some("expired"),
        _ => None,
    }
}

/// Each rapid meld's end record -> an entry.
fn rapid_entries(store: &ChatStore, cutoff: i64, out: &mut Vec<Entry>) {
    let topic_chars = store.settings().usize(SETTING_TOPIC_CHARS);
    for rec in super::rapid::records(store) {
        let get = |k: &str| rec.get(k);
        let outcome = get("outcome").and_then(Value::as_str).unwrap_or("");
        let at = get("ended_at")
            .and_then(Value::as_f64)
            .or_else(|| get("opened_at").and_then(Value::as_f64))
            .unwrap_or(0.0) as i64;
        if at < cutoff {
            continue;
        }
        let id = get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let room = get("room").and_then(Value::as_str).unwrap_or("").to_string();
        let (topic, key) = topic_pair(get("question").and_then(Value::as_str).unwrap_or(""), topic_chars);
        let parties: Vec<String> = get("parties")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|p| p.get("party").and_then(Value::as_str).map(str::to_string))
            .collect();
        let said = get("what").and_then(Value::as_str).unwrap_or("");
        let why = if said.is_empty() { outcome.to_string() } else { format!("{outcome} | {said}") };
        out.push(Entry {
            key,
            topic,
            at,
            agreed: outcome == "agreed",
            dissent: rapid_kind(outcome),
            why,
            what: format!("rapid r:{id} {room}"),
            parties,
            source: "rapid",
            room,
            epoch: None,
            id,
        });
    }
}

/// `fleet q dissent [--days N] [--all] [--json]`: the melds that closed without AGREED or judged
/// SPLIT inside the window, each marked OPEN until a later meld on the same named topic AGREES —
/// re-raised without agreement does not resolve it. `--json` prints one object per dissent.
pub fn lines(store: &ChatStore, args: &[String]) -> Vec<String> {
    let settings = store.settings();
    let mut days = settings.int(SETTING_DAYS).max(0);
    let mut all = false;
    let mut want_json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => want_json = true,
            "--all" => all = true,
            "--days" => {
                let Some(n) = args.get(i + 1).and_then(|s| s.parse::<i64>().ok()).filter(|d| *d >= 0) else {
                    return vec!["usage: fleet q dissent [--days N] [--all] [--json]".to_string()];
                };
                days = n;
                i += 1;
            }
            _ => return vec!["usage: fleet q dissent [--days N] [--all] [--json]".to_string()],
        }
        i += 1;
    }
    let now = now_s();
    let cutoff = if all { i64::MIN } else { now.saturating_sub(days.saturating_mul(86_400)) };
    let stale_s = settings.int(SETTING_STALE_S);
    let why_chars = settings.usize(SETTING_WHY_CHARS);
    let team = meeting::Norms {
        style: Some(settings.text(meeting::STYLE)),
        stall_m: Some(settings.int(meeting::STALL)),
        abandon_h: Some(settings.int(meeting::ABANDON)),
        quote: Some(settings.flag(meeting::QUOTE)),
        ..meeting::Norms::default()
    };
    let mut entries = Vec::new();
    let mut unreadable = Vec::new();
    for room in crate::readop::rooms(store, false).unwrap_or_default() {
        if !(is_minted(&room) || is_pair(&room)) {
            continue;
        }
        if !all {
            // The same mtime prefilter `contests` uses: a room untouched since before the window can
            // hold neither a dissent nor a resolution inside it.
            let Ok(m) = std::fs::metadata(store.room_path(&room)).and_then(|m| m.modified()) else {
                unreadable.push(room);
                continue;
            };
            if m.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64) < cutoff {
                continue;
            }
        }
        room_epochs(store, &team, &room, cutoff, now, &mut entries, &mut unreadable);
    }
    rapid_entries(store, cutoff, &mut entries);

    // (entry, earliest later same-topic entry of any kind, earliest later same-topic AGREED entry)
    let mut dissents: Vec<(usize, Option<usize>, Option<usize>)> = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        if e.dissent.is_none() || e.at < cutoff {
            continue;
        }
        let (mut raised, mut agreed_at): (Option<usize>, Option<usize>) = (None, None);
        for (j, o) in entries.iter().enumerate() {
            if j == i || o.key.is_empty() || o.key != e.key || o.at <= e.at {
                continue;
            }
            if raised.is_none_or(|r| o.at < entries[r].at) {
                raised = Some(j);
            }
            if o.agreed && agreed_at.is_none_or(|a| o.at < entries[a].at) {
                agreed_at = Some(j);
            }
        }
        dissents.push((i, raised, agreed_at));
    }
    dissents.sort_by_key(|(i, _, _)| std::cmp::Reverse(entries[*i].at));

    let open = dissents.iter().filter(|(_, _, a)| a.is_none()).count();
    let never = dissents.iter().filter(|(_, r, _)| r.is_none()).count();
    // The census's second number: of the dissents at least `stale_s` old, the share still open.
    let (old, old_open) = dissents.iter().fold((0usize, 0usize), |(n, o), (i, _, a)| {
        if now - entries[*i].at >= stale_s { (n + 1, o + usize::from(a.is_none())) } else { (n, o) }
    });
    let stale = stale_label(stale_s);
    let week = if old == 0 {
        format!("none older than {stale}")
    } else {
        format!("{old_open}/{old} still open after {stale}")
    };
    let window = if all { "all time".to_string() } else { format!("the last {days}d") };

    if want_json {
        let mut out: Vec<String> = dissents
            .iter()
            .map(|(i, raised, agreed)| {
                let e = &entries[*i];
                json!({
                    "source": e.source, "room": e.room, "epoch": e.epoch, "id": e.id,
                    "kind": e.dissent.unwrap_or(""), "why": e.why, "topic": e.topic,
                    "at": e.at, "age_s": (now - e.at).max(0), "parties": e.parties,
                    "open": agreed.is_none(),
                    "reraised": raised.is_some(),
                    "agreed_since": agreed.map(|a| json!({"at": entries[a].at, "what": entries[a].what})),
                    "raised_since": raised.map(|r| json!({"at": entries[r].at, "what": entries[r].what})),
                })
                .to_string()
            })
            .collect();
        if !unreadable.is_empty() {
            out.push(json!({"unreadable_rooms": unreadable}).to_string());
        }
        return out;
    }

    if dissents.is_empty() {
        let mut out = vec![format!("no split or non-AGREED melds in {window}")];
        if !unreadable.is_empty() {
            out.push(format!("unreadable meld rooms: {}", unreadable.join(", ")));
        }
        return out;
    }
    let mut out = vec![format!(
        "dissents in {window}: {} found ({} open, {} resolved since; {} never re-raised; {week}) — a meld that closes without AGREED, or whose blocks judge SPLIT, stays open until a later meld on the same topic AGREES",
        dissents.len(),
        open,
        dissents.len() - open,
        never
    )];
    for (i, raised, agreed) in &dissents {
        let e = &entries[*i];
        let age = (now - e.at).max(0).div_euclid(86_400);
        let status = if agreed.is_some() { "RESOLVED" } else { "OPEN" };
        let mut line = format!("  {status:<8} {age:>3}d  {}  \"{}\"  {}", e.what, e.topic, e.dissent.unwrap_or(""));
        let why: String = e.why.chars().take(why_chars).collect();
        if !why.is_empty() {
            line += &format!("  — {why}");
        }
        if !e.parties.is_empty() {
            line += &format!("  parties: {}", e.parties.join(", "));
        }
        if let Some(a) = agreed {
            let later = (entries[*a].at - e.at).max(0).div_euclid(86_400);
            line += &format!("  -> AGREED {later}d later in {}", entries[*a].what);
        } else if let Some(r) = raised {
            let later = (entries[*r].at - e.at).max(0).div_euclid(86_400);
            line += &format!("  -> re-raised {later}d later in {}, never agreed", entries[*r].what);
        } else {
            line += "  -> never re-raised";
        }
        out.push(line);
    }
    if !unreadable.is_empty() {
        out.push(format!("unreadable meld rooms: {}", unreadable.join(", ")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(secs: i64) -> String { fleetd_infra::time::epoch_ts(secs) }

    fn row(id: &str, from: &str, epoch: i64, text: &str, at: i64, done: bool) -> Value {
        let mut m = json!({"id": id, "from": from, "ts": ts(at), "text": format!("[MELD e:{epoch}] {text}")});
        if done {
            m["meld_marker"] = json!("DONE");
            m["text"] = json!(format!("[MELD e:{epoch}] {text} [DONE]"));
        }
        m
    }

    fn seed(epoch: i64, topic: &str, at: i64) -> Value {
        row("seed", "seat-a", epoch, &format!("PROBLEM: {topic} | convener=seat-a invited=seat-b | NORMS: style=pair stall=30m abandon=4h quote=off | MELD DISCIPLINE: take turns [HOLD]"), at, false)
    }

    fn block(outcome: &str) -> String {
        let fals = if outcome == "AGREED" { " | FALSIFIERS: unit tests" } else { "" };
        format!("MELD OUTCOME: {outcome} | BAR: main no redder{fals} | FINDINGS: none | TIP: design | NEXT: none")
    }

    #[test]
    fn dissent_lists_closed_split_and_rapid_and_marks_open_until_same_topic_agrees() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("dissent-lines-{}-{nanos}", std::process::id()));
        let global = root.join("global");
        let state = global.join("fleetd-front");
        let chat = state.join("chat");
        std::fs::create_dir_all(chat.join("rooms")).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let store = ChatStore::new(&chat, &state).with_settings_root(&global);
        let now = now_s();
        let d = 86_400i64;

        // meld-1-cache-policy: e1 "cache eviction policy" closed without agreement 10d ago; e2 the same
        // topic AGREED 9d ago (resolves e1); e3 "retry backoff jitter" closed 8d ago, never re-raised.
        let room = "meld-1-cache-policy";
        let rows = [
            seed(1, "cache eviction policy", now - 10 * d),
            row("a1", "seat-a", 1, &block("SPLIT"), now - 10 * d + 60, true),
            row("b1", "seat-b", 1, &block("AGREED"), now - 10 * d + 120, true),
            seed(2, "cache eviction policy", now - 9 * d),
            row("a2", "seat-a", 2, &block("AGREED"), now - 9 * d + 60, true),
            row("b2", "seat-b", 2, &block("AGREED"), now - 9 * d + 120, true),
            seed(3, "retry backoff jitter", now - 8 * d),
            row("a3", "seat-a", 3, &block("SPLIT"), now - 8 * d + 60, true),
            row("b3", "seat-b", 3, &block("RESEARCH"), now - 8 * d + 120, true),
        ];
        std::fs::write(store.room_path(room), rows.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();

        // A second room whose epoch is still running (last move 2h ago, inside the 4h abandon bound)
        // but already judged SPLIT -> kind "split".
        let room2 = "meld-2-queue-depth";
        let rows2 = [
            seed(1, "queue depth caps", now - 2 * 3600),
            row("q1", "seat-a", 1, &format!("{} [YIELD]", block("SPLIT")), now - 2 * 3600 + 60, false),
        ];
        std::fs::write(store.room_path(room2), rows2.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();

        // Rapid ends: a split on "which cache?" 5d ago (open), an agreed on "cache eviction policy"
        // 4d ago (a resolution, not a dissent), and a nobody-joined (no dissent at all).
        let recs = [
            json!({"v": 1, "id": "1111aaaa", "room": room, "opener": "seat-a", "question": "which cache?",
                   "opened_at": (now - 5 * d) as f64, "until": (now - 5 * d + 600) as f64,
                   "parties": [{"party": "seat-a", "family": "claude", "lines": 1}, {"party": "seat-b", "family": "codex", "lines": 2}],
                   "lines": 3, "outcome": "split", "what": "two caches",
                   "first_line_at": (now - 5 * d + 5) as f64, "ended_at": (now - 5 * d + 120) as f64,
                   "seconds": 115.0, "longest_gap": null, "silent": []}),
            json!({"v": 1, "id": "2222bbbb", "room": room, "opener": "seat-a", "question": "cache eviction policy",
                   "opened_at": (now - 4 * d) as f64, "until": (now - 4 * d + 600) as f64,
                   "parties": [{"party": "seat-a", "family": "claude", "lines": 2}, {"party": "seat-b", "family": "codex", "lines": 2}],
                   "lines": 4, "outcome": "agreed", "what": "LRU",
                   "first_line_at": (now - 4 * d + 5) as f64, "ended_at": (now - 4 * d + 90) as f64,
                   "seconds": 85.0, "longest_gap": null, "silent": []}),
            json!({"v": 1, "id": "3333cccc", "room": room2, "opener": "seat-a", "question": "unanswered?",
                   "opened_at": (now - 3 * d) as f64, "until": (now - 3 * d + 600) as f64,
                   "parties": [{"party": "seat-a", "family": "claude", "lines": 0}],
                   "lines": 0, "outcome": "nobody-joined", "what": "",
                   "first_line_at": null, "ended_at": (now - 3 * d + 600) as f64,
                   "seconds": null, "longest_gap": null, "silent": ["seat-a"]}),
        ];
        std::fs::write(global.join(".state/rapid-melds.jsonl"), recs.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();

        // Bad flag -> usage.
        assert_eq!(lines(&store, &["--bogus".to_string()]), vec!["usage: fleet q dissent [--days N] [--all] [--json]"]);

        let out = lines(&store, &[]);
        assert_eq!(out.len(), 5, "{out:?}");
        assert!(out[0].starts_with("dissents in the last 30d: 4 found (3 open, 1 resolved since; 3 never re-raised; 1/2 still open after 7d)"), "{}", out[0]);
        // Newest first: the in-flight split (2h), the rapid split (5d), then e3 closed (8d), e1 closed (10d).
        assert!(out[1].contains("OPEN") && out[1].contains("meld-2-queue-depth e1") && out[1].contains("queue depth caps") && out[1].contains("split"), "{}", out[1]);
        assert!(out[2].contains("OPEN") && out[2].contains("rapid r:1111aaaa") && out[2].contains("which cache?") && out[2].contains("never re-raised"), "{}", out[2]);
        assert!(out[3].contains("OPEN") && out[3].contains("meld-1-cache-policy e3") && out[3].contains("retry backoff jitter") && out[3].contains("never re-raised"), "{}", out[3]);
        assert!(out[4].contains("RESOLVED") && out[4].contains("meld-1-cache-policy e1") && out[4].contains("cache eviction policy") && out[4].contains("AGREED"), "{}", out[4]);

        // --json: one object per dissent, open flags and resolution pointers.
        let json_out = lines(&store, &["--json".to_string()]);
        assert_eq!(json_out.len(), 4, "{json_out:?}");
        let parsed: Vec<Value> = json_out.iter().map(|l| serde_json::from_str(l).unwrap()).collect();
        let e1 = parsed.iter().find(|v| v["room"] == "meld-1-cache-policy" && v["epoch"] == json!(1)).unwrap();
        assert_eq!(e1["open"], false);
        assert_eq!(e1["kind"], "closed");
        assert_eq!(e1["reraised"], true);
        assert_eq!(e1["agreed_since"]["what"].as_str().unwrap(), "meld-1-cache-policy e2");
        let rapid = parsed.iter().find(|v| v["source"] == "rapid").unwrap();
        assert_eq!(rapid["open"], true);
        assert_eq!(rapid["kind"], "split");
        assert!(parsed.iter().all(|v| v["topic"].as_str().unwrap().len() <= 800));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dissent_empty_and_all_flags() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("dissent-empty-{}-{nanos}", std::process::id()));
        let global = root.join("global");
        let state = global.join("fleetd-front");
        let chat = state.join("chat");
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let store = ChatStore::new(&chat, &state).with_settings_root(&global);

        assert_eq!(lines(&store, &[]), vec!["no split or non-AGREED melds in the last 30d"]);
        assert_eq!(lines(&store, &["--all".to_string()]), vec!["no split or non-AGREED melds in all time"]);
        assert_eq!(lines(&store, &["--days".to_string()]), vec!["usage: fleet q dissent [--days N] [--all] [--json]"]);
        assert_eq!(lines(&store, &["--days".to_string(), "x".to_string()]), vec!["usage: fleet q dissent [--days N] [--all] [--json]"]);
        // --days 0 keeps only entries stamped in the future edge; empty stays empty.
        assert_eq!(lines(&store, &["--days".to_string(), "0".to_string()]), vec!["no split or non-AGREED melds in the last 0d"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dissent_settings_drive_window_stale_and_display_bounds() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("dissent-settings-{}-{nanos}", std::process::id()));
        let global = root.join("global");
        let state = global.join("fleetd-front");
        let chat = state.join("chat");
        std::fs::create_dir_all(chat.join("rooms")).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let store = ChatStore::new(&chat, &state).with_settings_root(&global);
        let now = now_s();
        let d = 86_400i64;

        // The overrides the catalog admits: a 5-day window, a 3-day stale bound, a 40-char topic
        // bound (the catalog's floor) and a 20-char why bound.
        std::fs::write(
            global.join("settings.json"),
            serde_json::to_string(&json!({
                "meld.dissent_days": 5,
                "meld.dissent_stale_s": 3 * d,
                "meld.dissent_topic_chars": 40,
                "meld.dissent_why_chars": 20,
            }))
            .unwrap(),
        )
        .unwrap();

        // A meld dissent 8d old — outside the 5d window — and a rapid split 4d old: inside the
        // window and past the 3d stale bound. The rapid question and `what` are long on purpose.
        let room = "meld-7-old-news";
        let rows = [
            seed(1, "an old argument about caching layers", now - 8 * d),
            row("a1", "seat-a", 1, &block("SPLIT"), now - 8 * d + 60, true),
            row("b1", "seat-b", 1, &block("RESEARCH"), now - 8 * d + 120, true),
        ];
        std::fs::write(store.room_path(room), rows.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();
        let rec = json!({"v": 1, "id": "4444dddd", "room": room, "opener": "seat-a",
            "question": "which cache eviction policy should the fleet standardize on for every hot path",
            "opened_at": (now - 4 * d) as f64, "until": (now - 4 * d + 600) as f64,
            "parties": [{"party": "seat-a", "family": "claude", "lines": 1}, {"party": "seat-b", "family": "codex", "lines": 1}],
            "lines": 2, "outcome": "split", "what": "y".repeat(100),
            "first_line_at": (now - 4 * d + 5) as f64, "ended_at": (now - 4 * d + 120) as f64,
            "seconds": 115.0, "longest_gap": null, "silent": []});
        std::fs::write(global.join(".state/rapid-melds.jsonl"), format!("{rec}\n")).unwrap();

        // The 5-day setting holds: only the rapid dissent shows, the 8d meld epoch is outside it.
        let out = lines(&store, &[]);
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(out[0].starts_with("dissents in the last 5d: 1 found (1 open, 0 resolved since; 1 never re-raised; 1/1 still open after 3d)"), "{}", out[0]);
        // The 40-char topic bound: "which cache eviction policy should the f" (chars 0..=39).
        assert!(out[1].contains("\"which cache eviction policy should the f\""), "{}", out[1]);
        // The 20-char why bound: "split | " (8) + 12 y's; --json still prints the why whole.
        assert!(out[1].contains("split | yyyyyyyyyyyy"), "{}", out[1]);
        assert!(!out[1].contains(&"y".repeat(13)), "{}", out[1]);

        let json_out = lines(&store, &["--json".to_string()]);
        assert_eq!(json_out.len(), 1, "{json_out:?}");
        let v: Value = serde_json::from_str(&json_out[0]).unwrap();
        assert_eq!(v["topic"].as_str().unwrap(), "which cache eviction policy should the f");
        assert_eq!(v["why"].as_str().unwrap().chars().count(), 8 + 100);

        // --days still wins over the setting: 30d brings the meld dissent back.
        let wide = lines(&store, &["--days".to_string(), "30".to_string()]);
        assert!(wide[0].starts_with("dissents in the last 30d: 2 found (2 open, 0 resolved since; 2 never re-raised; 2/2 still open after 3d)"), "{}", wide[0]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_label_names_whole_days_only_when_the_bound_is_one() {
        assert_eq!(stale_label(604_800), "7d");
        assert_eq!(stale_label(36 * 3_600), "36h");
        assert_eq!(stale_label(25 * 3_600), "25h");
        assert_eq!(stale_label(3_600), "1h");
    }
}
