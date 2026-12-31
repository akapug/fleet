use super::*;

impl Pass<'_> {
    // -- the refusals ------------------------------------------------------------------------------------------------
    /// {session: seat} of every live Claude process whose config dir is `on` (the fleet home: the alias or its target).
    pub(super) fn sessions_on(&self, procs: &[Proc], on: &[PathBuf]) -> BTreeMap<String, Option<String>> {
        procs.iter().filter(|p| p.claude && !p.child)
            .filter(|p| p.home.as_ref().is_some_and(|h| on.iter().any(|o| Path::new(h) == o || real(Path::new(h)).as_ref() == Some(o))))
            .filter_map(|p| p.session.clone().filter(|s| !s.is_empty()).map(|s| (s, p.seat.clone())))
            .collect()
    }

    /// A session's transcripts under one config home: projects/*/<session>.jsonl (or packed `.jsonl.zst`) and its subagents'.
    pub(super) fn session_files(home: &Path, session: &str, subagents: bool) -> Vec<PathBuf> {
        if session.is_empty() || session == "." || session == ".." || session.contains(['/', '\\', '\0']) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for dir in std::fs::read_dir(home.join("projects")).into_iter().flatten().flatten() {
            let p = dir.path();
            if let Some((main, _)) = fleetd_infra::transcript::in_folder(&p, session) {
                out.push(main);
            }
            if subagents {
                let sub_dir = p.join(session).join("subagents");
                let mut stems = BTreeSet::new();
                for f in std::fs::read_dir(&sub_dir).into_iter().flatten().flatten() {
                    if let Some(stem) = f.file_name().to_str().and_then(fleetd_infra::transcript::stem) {
                        stems.insert(stem.to_owned());
                    }
                }
                for stem in stems {
                    if let Some((sub, _)) = fleetd_infra::transcript::in_folder(&sub_dir, &stem) {
                        out.push(sub);
                    }
                }
            }
        }
        out.sort();
        out
    }

    /// Rows whose raw line holds `needle`, past the path's durable cursor ({dev, ino, offset}) or a first-sight tail of
    /// `max` bytes (its first, partial row dropped). The cursor lands after the last COMPLETE row: a row still being
    /// written is read whole next pass. A held cursor reads on to the end of the file, one bounded line at a time, and a
    /// cursor more than the ledger line bound behind starts from the newest tail instead. A window that holds no
    /// complete row starts inside one row longer than `max`: the read widens back to that row's start, or, when the row
    /// itself is past the line bound, skips it. A skipped row is named once in the third answer, never silently dropped.
    pub(super) fn tail_rows(path: &Path, max: u64, needle: &str, cursor: Option<&Value>) -> Result<(Vec<Value>, Value, Option<String>), String> {
        let kind = |e: std::io::Error| format!("{:?}", e.kind());
        let packed = fleetd_infra::transcript::is_packed(path) || fleetd_infra::transcript::partly_packed(path);
        let (mut f, m, dev, ino) = if packed {
            let disk = std::fs::symlink_metadata(path).map_err(kind)?;
            if !disk.file_type().is_file() {
                return Err("InvalidInput".into());
            }
            let f = fleetd_infra::transcript::open_own(path).map_err(kind)?;
            let m = f.metadata().map_err(kind)?;
            (f, m, disk.dev(), disk.ino())
        } else {
            let f = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(kind)?;
            let m = f.metadata().map_err(kind)?;
            if !m.is_file() {
                return Err("InvalidInput".into());
            }
            let (dev, ino) = (m.dev(), m.ino());
            (f, m, dev, ino)
        };
        let line_max = fleetd_infra::lines::line_max() as u64;
        let held = cursor.filter(|c| c["dev"].as_u64() == Some(dev) && c["ino"].as_u64() == Some(ino))
            .and_then(|c| c["offset"].as_u64()).filter(|o| *o <= m.len() && m.len() - *o <= line_max);
        if let Some(from) = held {
            if from == m.len() {
                return Ok((Vec::new(), json!({"dev": dev, "ino": ino, "offset": from}), None));
            }
            // Resume after the last complete row and read on to the end: one pass catches up however far behind it is.
            let (rows, offset, over) = Self::stream_rows(f, from, needle, false)?;
            return Ok((rows, json!({"dev": dev, "ino": ino, "offset": offset}), Self::over_problem(over, line_max)));
        }
        let begin = m.len().saturating_sub(max);
        let mut data = Vec::new();
        f.seek(SeekFrom::Start(begin)).map_err(kind)?;
        (&mut f).take(max).read_to_end(&mut data).map_err(kind)?;
        let start = if begin > 0 { data.iter().position(|b| *b == b'\n').map_or(data.len(), |i| i + 1) } else { 0 };
        let complete = data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1).max(start);
        if start < complete {
            let rows = data[start..complete].split(|b| *b == b'\n').filter(|l| std::str::from_utf8(l).is_ok_and(|s| s.contains(needle)))
                .filter_map(|l| serde_json::from_slice::<Value>(l).ok()).filter(Value::is_object).collect();
            return Ok((rows, json!({"dev": dev, "ino": ino, "offset": begin + complete as u64}), None));
        }
        // No complete row in the window: it starts inside one row longer than `max` (the newest row). Read from that
        // row's start, or, when even that is past the line bound, skip the rest of it and read the rows behind.
        let (from, skip) = if begin == 0 {
            (0, false)
        } else if data.first() == Some(&b'\n') {
            (begin + 1, false)
        } else {
            match Self::line_start(&f, begin, line_max) {
                Ok(from) => (from, false),
                Err(_) => (begin, true),
            }
        };
        let (rows, offset, over) = Self::stream_rows(f, from, needle, skip)?;
        Ok((rows, json!({"dev": dev, "ino": ino, "offset": offset}), Self::over_problem(over, line_max)))
    }

    /// `f`'s rows from `from` to the end of the file, one bounded line at a time -> (rows, offset after the last COMPLETE
    /// row, rows past the line bound skipped). A row past the ledger line bound is consumed and counted, never
    /// held, so it can neither blind the read nor be read again. `skip` first drops the rest of the line at `from`, a
    /// window that began inside it.
    pub(super) fn stream_rows(f: std::fs::File, from: u64, needle: &str, skip: bool) -> Result<(Vec<Value>, u64, u64), String> {
        let kind = |e: std::io::Error| format!("{:?}", e.kind());
        let mut lines = fleetd_infra::lines::Lines::from_offset(f, from).map_err(kind)?;
        let (mut rows, mut offset, mut over) = (Vec::new(), from, 0u64);
        if skip {
            over += 1;
            offset += lines.skip_line().map_err(kind)?;
        }
        while let Some(line) = lines.next_line().map_err(kind)? {
            if line.over_long {
                over += 1;
                offset = line.at + line.len;
                continue;
            }
            if !line.terminated {
                break;
            }
            offset = line.at + line.len;
            if std::str::from_utf8(line.bytes()).is_ok_and(|s| s.contains(needle)) {
                if let Ok(v) = serde_json::from_slice::<Value>(line.bytes()) {
                    if v.is_object() {
                        rows.push(v);
                    }
                }
            }
        }
        Ok((rows, offset, over))
    }

    /// The one problem line for rows past the line bound, or None.
    pub(super) fn over_problem(over: u64, line_max: u64) -> Option<String> {
        (over > 0).then(|| format!("{over} transcript row(s) past ledger line bound ({line_max}) skipped"))
    }

    /// The start of the line holding byte `at`: after the last newline before it, scanned back at most `line_max` bytes.
    /// A line longer than that answers Err, so the caller skips it instead of cutting or dropping it.
    pub(super) fn line_start(f: &std::fs::File, at: u64, line_max: u64) -> Result<u64, String> {
        use std::os::unix::fs::FileExt;
        let mut buf = [0u8; 64 << 10];
        let (mut end, floor) = (at, at.saturating_sub(line_max));
        while end > floor {
            let len = (end - floor).min(buf.len() as u64) as usize;
            let from = end - len as u64;
            f.read_exact_at(&mut buf[..len], from).map_err(|e| format!("{:?}", e.kind()))?;
            if let Some(i) = buf[..len].iter().rposition(|b| *b == b'\n') {
                return Ok(from + i as u64 + 1);
            }
            end = from;
        }
        if floor == 0 { Ok(0) } else { Err(format!("line past ledger line bound ({line_max})")) }
    }

    /// New refusal events of `sessions` under `home` since `floor`; unread transcripts named in `problems`.
    pub(super) fn session_refusals(&mut self, home: &Path, sessions: &BTreeMap<String, Option<String>>, floor: f64, problems: &mut Vec<String>) -> Vec<Event> {
        const REFUSAL_CURSOR_MIN_HOLD_S: f64 = 3600.0;
        const REFUSAL_CURSOR_MAX_ENTRIES: usize = 512;
        let words = refusal_words();
        let refusal_max = self.bytes("autoswitch.refusal_tail_bytes");
        let helper_words: Vec<String> = helpers::HELPER_REFUSAL_WORDS.iter().map(|s| (*s).to_owned()).collect();
        let fused = FusedTailTargets {
            resume_max: self.bytes("autoswitch.resume_tail_bytes"),
            helper_words_key: fleetd_infra::crypto::sha256_hex(helper_words.join("\0").as_bytes()),
            helper_words: &helper_words,
            refusal_max,
        };
        let window = REFUSAL_WINDOW_S;
        let cursor_hold = window.max(REFUSAL_CURSOR_MIN_HOLD_S);
        let mut cursors: Map<String, Value> = self.get("refusal_transcript_offsets").as_object().cloned().unwrap_or_default();
        cursors.retain(|_, c| c["at"].as_f64().is_some_and(|at| self.now - at <= cursor_hold));
        let (mut seen, mut out) = (BTreeSet::new(), Vec::new());
        for (session, seat) in sessions {
            let name = seat.clone().unwrap_or_else(|| session.chars().take(8).collect());
            let paths = Self::session_files(home, session, true);
            if paths.is_empty() {
                problems.push(format!("{name}: no hook-bound transcript"));
            }
            for path in paths {
                if path.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .is_some_and(|d| d.as_secs_f64() < floor) {
                    continue;
                }
                let raw_key = path.display().to_string();
                let key = std::fs::canonicalize(&path).map_or_else(|_| raw_key.clone(), |p| p.display().to_string());
                let held_cursor = cursors.get(&key).or_else(|| cursors.get(&raw_key));
                let rows = match cached_refusal_rows(&path, refusal_max, held_cursor, &fused) {
                    Ok((rows, mut c, problem)) => {
                        if let Some(p) = problem {
                            problems.push(format!("{name}: {p}"));
                        }
                        c["at"] = json!(self.now);
                        if raw_key != key {
                            cursors.remove(&raw_key);
                        }
                        cursors.insert(key.clone(), c);
                        rows
                    }
                    Err(e) => {
                        problems.push(format!("{name}: transcript unreadable ({e})"));
                        continue;
                    }
                };
                for row in rows {
                    let at = row["timestamp"].as_str().and_then(fleetd_infra::time::UtcTimestamp::parse_iso_utc).map(|t| t.as_unix_f64());
                    let Some(at) = at.filter(|a| floor <= *a && *a <= self.now) else { continue };
                    let text = error_text(&row);
                    if row["type"] != "assistant" || row["isApiErrorMessage"] != true
                        || !rule::is_refusal(&words, &text, row["error"].as_str(), row["apiErrorStatus"].as_i64()) {
                        continue;
                    }
                    let id = row["message"]["id"].as_str().or(row["uuid"].as_str()).map_or_else(|| format!("{key}@{at}"), str::to_owned);
                    if seen.insert(id.clone()) {
                        out.push(Event { id, at, session: session.clone(), seat: seat.clone(), reset_at: reset_said(&self.s, &text, self.now) });
                    }
                }
            }
        }
        if cursors.len() > REFUSAL_CURSOR_MAX_ENTRIES {
            let mut by_age: Vec<(String, f64)> = cursors.iter().map(|(k, v)| (k.clone(), v["at"].as_f64().unwrap_or(0.0))).collect();
            by_age.sort_by(|a, b| a.1.total_cmp(&b.1));
            for (old_k, _) in by_age.into_iter().take(cursors.len() - REFUSAL_CURSOR_MAX_ENTRIES) {
                cursors.remove(&old_k);
            }
        }
        self.set("refusal_transcript_offsets", Value::Object(cursors));
        out.sort_by(|a, b| a.at.total_cmp(&b.at));
        out
    }

    /// The limit refusal `session` stands at, as (its id, when): the last message of its own thread is the vendor's refusal, so
    /// no turn runs and the work it broke off is owed a line. A later message, whoever sent it, starts a turn by itself. The
    /// transcript is read without moving the durable refusal cursors.
    pub(super) fn walled_at(&self, home: &Path, session: &str) -> Option<(String, f64)> {
        let (last, at) = self.last_word(home, session)?;
        let refused = last["type"] == "assistant" && last["isApiErrorMessage"] == true
            && rule::is_refusal(&refusal_words(), &error_text(&last), last["error"].as_str(), last["apiErrorStatus"].as_i64());
        let id = last["uuid"].as_str().or(last["message"]["id"].as_str())?;
        refused.then(|| (id.to_owned(), at))
    }

    /// The newest message of `session`'s own thread, by its own time and not by its place: a conversation copied to another
    /// account has older rows written again behind the refusal (Claude Code 2.1.348).
    pub(super) fn last_word(&self, home: &Path, session: &str) -> Option<(Value, f64)> {
        let max = self.bytes("autoswitch.refusal_tail_bytes");
        Self::session_files(home, session, false).iter().filter_map(|path| {
            cached_last_word(path, max).ok()?
        }).max_by(|a, b| a.1.total_cmp(&b.1))
    }

    /// The newest message of `session` is a turn's own work, a reply or a tool's result: it went on since its limit dialog.
    pub(super) fn went_on(&self, home: &Path, session: &str) -> bool {
        self.last_word(home, session).is_some_and(|(row, _)| if row["type"] == "assistant" { row["isApiErrorMessage"] != true } else {
            row["message"]["content"].as_array().is_some_and(|parts| parts.iter().any(|p| p["type"] == "tool_result"))
        })
    }

    pub(super) fn cached(&mut self, account: &str, fresh: Vec<Event>, floor: f64) -> Vec<Event> {
        let window = REFUSAL_WINDOW_S;
        let mut all: Map<String, Value> = Map::new();
        for (which, bucket) in self.get("refusal_events").as_object().into_iter().flatten() {
            let cutoff = if which == account { floor.max(self.now - window) } else { self.now - window };
            let kept: Map<String, Value> = bucket.as_object().into_iter().flatten()
                .filter(|(_, e)| e["at"].as_f64().is_some_and(|at| cutoff <= at && at <= self.now) && e["id"].is_string())
                .map(|(k, e)| (k.clone(), e.clone())).collect();
            if !kept.is_empty() {
                all.insert(which.clone(), Value::Object(kept));
            }
        }
        let mut own = all.remove(account).and_then(|v| v.as_object().cloned()).unwrap_or_default();
        for e in fresh {
            own.entry(e.id.clone()).or_insert_with(|| json!({"id": e.id, "at": e.at, "session": e.session, "seat": e.seat, "reset_at": e.reset_at}));
        }
        let mut got: Vec<Event> = own.values().map(|e| Event { id: e["id"].as_str().unwrap_or_default().into(), at: e["at"].as_f64().unwrap_or_default(),
            session: e["session"].as_str().unwrap_or_default().into(), seat: e["seat"].as_str().map(str::to_owned), reset_at: e["reset_at"].as_f64() }).collect();
        if !own.is_empty() {
            all.insert(account.into(), Value::Object(own));
        }
        self.set("refusal_events", Value::Object(all));
        got.sort_by(|a, b| a.at.total_cmp(&b.at));
        got
    }

    pub(super) fn refusal_wall(&self, got: &[Event], where_: &str) -> (Option<String>, Option<String>) {
        const REFUSAL_MIN: usize = 2;
        let Some(first) = got.first() else { return (None, None) };
        let seats: BTreeSet<String> = got.iter().map(|e| e.seat.clone().unwrap_or_else(|| e.session.chars().take(8).collect())).collect();
        let said = format!("{} weekly-limit refusal(s) {where_} since {} ({})", got.len(), &crate::clock::utc_stamp(first.at)[11..],
                           seats.into_iter().collect::<Vec<_>>().join(", "));
        if got.len() < REFUSAL_MIN {
            return (None, Some(format!("{said}: under refusal_min {REFUSAL_MIN}, not a wall yet")));
        }
        (Some(format!("limit refused: {said}")), None)
    }

    /// Keep the refused account SPENT until the reset its refusal names (unknown: spent at any age).
    pub(super) fn remember_refused(&mut self, email: &str, got: &[Event]) -> Option<f64> {
        let reset = got.last().and_then(|e| e.reset_at);
        self.remember(email, &Reading { percent: Some(100.0), resets_at: reset, ..Reading::default() });
        reset
    }

    pub(super) fn account_of_home(&self, home: &Path) -> String {
        email_of(home, self.bytes("autoswitch.claude_json_max_bytes")).unwrap_or_else(|| real(home).unwrap_or(home.to_path_buf()).display().to_string())
    }
}

pub(super) fn digest(token: &str) -> String {
    fleetd_infra::crypto::sha256_hex(token.as_bytes())[..8].to_owned()
}

/// The subagent a failed task notification names: Agent "<name>" failed (its quotes escaped or not).
pub(super) fn agent_name(text: &str) -> Option<String> {
    let mut rest = text;
    while let Some(i) = rest.find("Agent ") {
        rest = &rest[i + "Agent ".len()..];
        let after = rest.strip_prefix('\\').unwrap_or(rest);
        let Some(body) = after.strip_prefix('"') else { continue };
        let end = body.find(['"', '\\']).unwrap_or(body.len());
        let tail = &body[end..];
        if end > 0 && body[..end].chars().count() <= 120 && tail.strip_prefix('\\').unwrap_or(tail).starts_with("\" failed") {
            return Some(body[..end].to_owned());
        }
    }
    None
}

pub(super) const TRANSCRIPT_CACHE_MAX_ENTRIES: usize = 256;
pub(super) const TRANSCRIPT_CACHE_MAX_NOTIFS_PER_FILE: usize = 2048;
pub(super) const REFUSAL_CACHE_MAX_ENTRIES: usize = 256;
pub(super) const REFUSAL_CACHE_MAX_ROWS_PER_FILE: usize = 2048;
pub(super) const EMAIL_CACHE_MAX_ENTRIES: usize = 256;
pub(super) const TRANSCRIPT_PROBE_BYTES: usize = 4096;

pub(super) type TranscriptStamp = fleetd_infra::filecache::FileStamp;

#[derive(Clone, Debug)]
pub(super) struct CachedEmail {
    pub(super) tick: u64,
    pub(super) stamp: TranscriptStamp,
    pub(super) email: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) struct CachedRefusals {
    pub(super) tick: u64,
    pub(super) stamp: TranscriptStamp,
    pub(super) base_offset: u64,
    pub(super) base_probe: Vec<u8>,
    pub(super) cursor_offset: u64,
    pub(super) tail_probe: Vec<u8>,
    pub(super) window_start: Option<u64>,
    pub(super) widened: bool,
    pub(super) rows: Vec<(u64, Value)>,
    pub(super) over_offsets: Vec<u64>,
}

pub(super) struct FusedTailTargets<'a> {
    pub(super) resume_max: u64,
    pub(super) helper_words: &'a [String],
    pub(super) helper_words_key: String,
    pub(super) refusal_max: u64,
}

#[derive(Clone, Debug)]
pub(super) struct CachedLastWord {
    pub(super) tick: u64,
    pub(super) stamp: TranscriptStamp,
    pub(super) window_start: u64,
    pub(super) head_probe: Vec<u8>,
    pub(super) cursor_offset: u64,
    pub(super) tail_probe: Vec<u8>,
    pub(super) widened: bool,
    pub(super) best: Option<(Value, f64, u64)>,
}

#[derive(Clone, Debug)]
pub(super) struct CachedNotif {
    pub(super) line_start: u64,
    pub(super) at: f64,
    pub(super) id: String,
    pub(super) walled: bool,
    pub(super) name: Option<String>,
    /// The reset a limit failure's own words state.
    pub(super) until: Option<f64>,
}

#[derive(Clone, Debug)]
pub(super) struct CachedWalledNotifs {
    pub(super) tick: u64,
    pub(super) stamp: TranscriptStamp,
    pub(super) window_start: u64,
    pub(super) head_probe: Vec<u8>,
    pub(super) cursor_offset: u64,
    pub(super) tail_probe: Vec<u8>,
    pub(super) widened: bool,
    pub(super) entries: Vec<CachedNotif>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PackedPairStamp {
    pub(super) packed: TranscriptStamp,
    pub(super) plain: Option<TranscriptStamp>,
}

#[derive(Clone, Debug)]
pub(super) struct CachedPackedWalledNotifs {
    pub(super) tick: u64,
    pub(super) pair: PackedPairStamp,
    pub(super) entries: Vec<CachedNotif>,
}

#[derive(Clone, Debug)]
pub(super) struct CachedPackedRefusals {
    pub(super) tick: u64,
    pub(super) pair: PackedPairStamp,
    pub(super) dev: u64,
    pub(super) ino: u64,
    pub(super) decoded_offset: u64,
    pub(super) full_rows: Option<Vec<Value>>,
    pub(super) problem: Option<String>,
}

#[derive(Default)]
pub(super) struct TranscriptTailCache {
    pub(super) tick: u64,
    pub(super) last_word: BTreeMap<(PathBuf, u64), CachedLastWord>,
    pub(super) walled_notifs: BTreeMap<(PathBuf, u64, String), CachedWalledNotifs>,
    pub(super) packed_walled_notifs: BTreeMap<(PathBuf, u64, String), CachedPackedWalledNotifs>,
    pub(super) refusals: BTreeMap<(PathBuf, u64), CachedRefusals>,
    pub(super) packed_refusals: BTreeMap<(PathBuf, u64), CachedPackedRefusals>,
    pub(super) email_of: BTreeMap<(PathBuf, u64), CachedEmail>,
}

impl TranscriptTailCache {
    pub(super) fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.saturating_add(1);
        self.tick
    }

}

/// When a new `key` lands in a full transcript cache, drop the entry of the lowest tick.
pub(super) fn evict_oldest<K: Ord + Clone, V>(map: &mut BTreeMap<K, V>, key: &K, cap: usize, tick: fn(&V) -> u64) {
    if !map.contains_key(key) && map.len() >= cap {
        if let Some(oldest) = map.iter().min_by_key(|(_, v)| tick(v)).map(|(k, _)| k.clone()) {
            map.remove(&oldest);
        }
    }
}

/// A cached tail can ride a grown file: same file, longer now, cursor still inside, not too far behind.
pub(super) fn grown(was: &TranscriptStamp, widened: bool, cursor: u64, now: &TranscriptStamp, max_new: u64) -> bool {
    !widened && was.dev == now.dev && was.ino == now.ino && now.len > was.len && cursor <= now.len && now.len - cursor < max_new
}

pub(super) static TRANSCRIPT_TAIL_CACHE: OnceLock<Mutex<TranscriptTailCache>> = OnceLock::new();

pub(super) fn transcript_tail_cache() -> &'static Mutex<TranscriptTailCache> {
    TRANSCRIPT_TAIL_CACHE.get_or_init(|| {
        Mutex::new(TranscriptTailCache::default())
    })
}

pub(super) fn packed_pair_stamp(path: &Path) -> Result<(PackedPairStamp, u64, u64, bool), String> {
    let kind = |e: std::io::Error| format!("{:?}", e.kind());
    let disk = std::fs::symlink_metadata(path).map_err(kind)?;
    if !disk.file_type().is_file() {
        return Err("InvalidInput".into());
    }
    let plain_path = fleetd_infra::transcript::plain_name(path);
    let mut packed_os = plain_path.as_os_str().to_owned();
    packed_os.push(".zst");
    let packed_path = PathBuf::from(packed_os);
    let packed_meta = std::fs::symlink_metadata(&packed_path).map_err(kind)?;
    if !packed_meta.file_type().is_file() {
        return Err("InvalidInput".into());
    }
    let (packed, packed_settled) = transcript_stamp(&packed_meta);
    let (plain, plain_settled) = match std::fs::symlink_metadata(&plain_path) {
        Ok(m) if m.file_type().is_file() => {
            let (s, settled) = transcript_stamp(&m);
            (Some(s), settled)
        }
        Ok(_) => return Err("InvalidInput".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, true),
        Err(e) => return Err(kind(e)),
    };
    Ok((PackedPairStamp { packed, plain }, disk.dev(), disk.ino(), packed_settled && plain_settled))
}

pub(super) fn parse_tail_slice_rows(data: &[u8], begin: u64, needle: &str) -> Option<(Vec<(u64, Value)>, u64)> {
    let start = if begin > 0 { data.iter().position(|b| *b == b'\n').map_or(data.len(), |i| i + 1) } else { 0 };
    let complete = data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1).max(start);
    if begin > 0 && start >= complete {
        return None;
    }
    let mut rows = Vec::new();
    let mut rel = 0usize;
    for line in data[start..complete].split(|b| *b == b'\n') {
        let line_start = begin + start as u64 + rel as u64;
        rel += line.len() + 1;
        if line.is_empty() {
            continue;
        }
        if std::str::from_utf8(line).is_ok_and(|s| s.contains(needle)) {
            if let Ok(v) = serde_json::from_slice::<Value>(line) {
                if v.is_object() {
                    rows.push((line_start, v));
                }
            }
        }
    }
    Some((rows, begin + complete as u64))
}

pub(super) fn cached_packed_refusal_rows(
    path: &Path,
    max: u64,
    cursor: Option<&Value>,
) -> Result<(Vec<Value>, Value, Option<String>), String> {
    let kind = |e: std::io::Error| format!("{:?}", e.kind());
    let (pair, dev, ino, settled) = packed_pair_stamp(path)?;
    let key = (path.to_path_buf(), max);
    let held_offset = cursor
        .filter(|c| c["dev"].as_u64() == Some(dev) && c["ino"].as_u64() == Some(ino))
        .and_then(|c| c["offset"].as_u64());
    if settled {
        let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        let tick = guard.next_tick();
        if let Some(entry) = guard.packed_refusals.get_mut(&key) {
            if entry.pair == pair && entry.dev == dev && entry.ino == ino {
                if held_offset == Some(entry.decoded_offset) {
                    entry.tick = tick;
                    let off = entry.decoded_offset;
                    return Ok((Vec::new(), json!({"dev": dev, "ino": ino, "offset": off}), None));
                }
                if held_offset.is_none_or(|o| o > entry.decoded_offset) {
                    if let Some(rows) = &entry.full_rows {
                        entry.tick = tick;
                        let off = entry.decoded_offset;
                        return Ok((rows.clone(), json!({"dev": dev, "ino": ino, "offset": off}), entry.problem.clone()));
                    }
                }
            }
        }
    }

    let tail_res = if held_offset.is_none() {
        let (tail_bytes, total_len) = fleetd_infra::transcript::tail_and_length(path, max).map_err(kind)?;
        let begin = total_len.saturating_sub(tail_bytes.len() as u64);
        parse_tail_slice_rows(&tail_bytes, begin, "\"isApiErrorMessage\"").map(|(rows, offset)| {
            let out_rows: Vec<Value> = rows.into_iter().map(|(_, v)| v).collect();
            (out_rows, json!({"dev": dev, "ino": ino, "offset": offset}), None)
        })
    } else {
        None
    };
    let (out_rows, cur_json, problem) = match tail_res {
        Some(done) => done,
        None => Pass::tail_rows(path, max, "\"isApiErrorMessage\"", cursor)?,
    };

    if settled {
        if let Some(decoded_offset) = cur_json["offset"].as_u64() {
            if packed_pair_stamp(path).ok().is_some_and(|(post, d, i, ok)| ok && post == pair && d == dev && i == ino) {
                let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
                let tick = guard.next_tick();
                let prev_full = guard
                    .packed_refusals
                    .get(&key)
                    .filter(|e| e.pair == pair && e.dev == dev && e.ino == ino && e.decoded_offset == decoded_offset)
                    .and_then(|e| e.full_rows.clone());
                let full_rows = if held_offset.is_none() {
                    (out_rows.len() <= REFUSAL_CACHE_MAX_ROWS_PER_FILE).then(|| out_rows.clone())
                } else {
                    prev_full
                };
                evict_oldest(&mut guard.packed_refusals, &key, REFUSAL_CACHE_MAX_ENTRIES, |e| e.tick);
                guard.packed_refusals.insert(
                    key,
                    CachedPackedRefusals { tick, pair, dev, ino, decoded_offset, full_rows, problem: problem.clone() },
                );
            }
        }
    }
    Ok((out_rows, cur_json, problem))
}

pub(super) struct FusedStream {
    pub(super) rows: Vec<(u64, Value)>,
    pub(super) offset: u64,
    pub(super) over_offsets: Vec<u64>,
    pub(super) tail_probe: Option<Vec<u8>>,
}

/// Stream `[from..EOF]` once for `session_refusals`, piggybacking any warm `walled_notifs` or `last_word` entry
/// whose cursor already stands at `from` so steady-state `autoswitch-pass` reads each growing main transcript once.
pub(super) fn stream_rows_fused(
    probe_file: &std::fs::File,
    path: &Path,
    canonical_path: &Path,
    stamp: TranscriptStamp,
    from: u64,
    skip: bool,
    fused: &FusedTailTargets<'_>,
) -> Result<FusedStream, String> {
    let kind = |e: std::io::Error| format!("{:?}", e.kind());
    let wn_keys: Vec<(PathBuf, u64, String)> = if canonical_path != path {
        vec![
            (path.to_path_buf(), fused.resume_max, fused.helper_words_key.clone()),
            (canonical_path.to_path_buf(), fused.resume_max, fused.helper_words_key.clone()),
        ]
    } else {
        vec![(path.to_path_buf(), fused.resume_max, fused.helper_words_key.clone())]
    };
    let lw_keys: Vec<(PathBuf, u64)> = if canonical_path != path {
        vec![(path.to_path_buf(), fused.refusal_max), (canonical_path.to_path_buf(), fused.refusal_max)]
    } else {
        vec![(path.to_path_buf(), fused.refusal_max)]
    };

    let (mut wn_cand, mut lw_cand) = (None, None);
    if !skip {
        let guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        for k in &wn_keys {
            if let Some(entry) = guard.walled_notifs.get(k) {
                if grown(&entry.stamp, entry.widened, from, &stamp, fused.resume_max) && entry.cursor_offset == from {
                    wn_cand = Some((k.clone(), entry.clone()));
                    break;
                }
            }
        }
        for k in &lw_keys {
            if let Some(entry) = guard.last_word.get(k) {
                if grown(&entry.stamp, entry.widened, from, &stamp, fused.refusal_max) && entry.cursor_offset == from {
                    lw_cand = Some((k.clone(), entry.clone()));
                    break;
                }
            }
        }
    }

    if wn_cand.is_some() || lw_cand.is_some() {
        let probe_len = TRANSCRIPT_PROBE_BYTES.min(from as usize);
        let at_from = read_probe_at(probe_file, from - probe_len as u64, probe_len);
        let matches = |expected: &[u8]| {
            if expected.is_empty() {
                from == 0
            } else {
                at_from.as_ref().is_some_and(|actual| actual.ends_with(expected))
            }
        };
        if wn_cand.as_ref().is_some_and(|(_, e)| !matches(&e.tail_probe)) {
            wn_cand = None;
        }
        if lw_cand.as_ref().is_some_and(|(_, e)| !matches(&e.tail_probe)) {
            lw_cand = None;
        }
    }

    let stream_file = probe_file.try_clone().map_err(kind)?;
    let mut lines = fleetd_infra::lines::Lines::from_offset(stream_file, from).map_err(kind)?;
    let (mut ref_rows, mut wn_rows, mut lw_rows, mut over_offsets) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut offset = from;
    if skip {
        over_offsets.push(from);
        offset += lines.skip_line().map_err(kind)?;
    }
    while let Some(line) = lines.next_line().map_err(kind)? {
        if line.over_long {
            over_offsets.push(line.at);
            offset = line.at + line.len;
            continue;
        }
        if !line.terminated {
            break;
        }
        offset = line.at + line.len;
        let Ok(s) = std::str::from_utf8(line.bytes()) else { continue };
        let want_ref = s.contains("\"isApiErrorMessage\"");
        let want_wn = wn_cand.is_some() && s.contains("<task-notification>");
        let want_lw = lw_cand.is_some() && s.contains("\"message\"");
        if !(want_ref || want_wn || want_lw) {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(line.bytes()) else { continue };
        if !v.is_object() {
            continue;
        }
        if want_wn {
            wn_rows.push((line.at, v.clone()));
        }
        if want_lw {
            lw_rows.push((line.at, v.clone()));
        }
        if want_ref {
            ref_rows.push((line.at, v));
        }
    }

    let tail_len = TRANSCRIPT_PROBE_BYTES.min(offset as usize);
    let tail_probe = read_probe_at(probe_file, offset - tail_len as u64, tail_len);

    if let Some((wn_key, wn_entry)) = wn_cand {
        let new_begin = stamp.len.saturating_sub(fused.resume_max);
        let mut merged: Vec<CachedNotif> = wn_entry
            .entries
            .into_iter()
            .filter(|e| new_begin == 0 || e.line_start > new_begin)
            .collect();
        merged.extend(parse_walled_notifs(wn_rows, fused.helper_words));
        let head_len = TRANSCRIPT_PROBE_BYTES.min((stamp.len - new_begin) as usize);
        let head_probe = if new_begin == wn_entry.window_start && wn_entry.head_probe.len() == head_len {
            Some(wn_entry.head_probe)
        } else {
            read_probe_at(probe_file, new_begin, head_len)
        };
        let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        if merged.len() <= TRANSCRIPT_CACHE_MAX_NOTIFS_PER_FILE {
            if let (Some(head_probe), Some(tp)) = (head_probe, tail_probe.clone()) {
                let tick = guard.next_tick();
                guard.walled_notifs.insert(wn_key, CachedWalledNotifs {
                    tick,
                    stamp,
                    window_start: new_begin,
                    head_probe,
                    cursor_offset: offset,
                    tail_probe: tp,
                    widened: false,
                    entries: merged,
                });
            } else {
                guard.walled_notifs.remove(&wn_key);
            }
        } else {
            guard.walled_notifs.remove(&wn_key);
        }
    }

    if let Some((lw_key, lw_entry)) = lw_cand {
        let new_best = pick_best_message(lw_entry.best, lw_rows);
        let new_begin = stamp.len.saturating_sub(fused.refusal_max);
        let window_ok = match &new_best {
            None => true,
            Some((_, _, line_start)) => new_begin == 0 || *line_start > new_begin,
        };
        if window_ok {
            let head_len = TRANSCRIPT_PROBE_BYTES.min((stamp.len - new_begin) as usize);
            let head_probe = if new_begin == lw_entry.window_start && lw_entry.head_probe.len() == head_len {
                Some(lw_entry.head_probe)
            } else {
                read_probe_at(probe_file, new_begin, head_len)
            };
            if let (Some(head_probe), Some(tp)) = (head_probe, tail_probe.clone()) {
                let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
                let tick = guard.next_tick();
                guard.last_word.insert(lw_key, CachedLastWord {
                    tick,
                    stamp,
                    window_start: new_begin,
                    head_probe,
                    cursor_offset: offset,
                    tail_probe: tp,
                    widened: false,
                    best: new_best,
                });
            }
        }
    }

    Ok(FusedStream { rows: ref_rows, offset, over_offsets, tail_probe })
}

pub(super) fn store_refusal_cache(key: (PathBuf, u64), entry: Option<CachedRefusals>) {
    let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
    match entry {
        Some(mut e) if e.rows.len() <= REFUSAL_CACHE_MAX_ROWS_PER_FILE => {
            e.tick = guard.next_tick();
            evict_oldest(&mut guard.refusals, &key, REFUSAL_CACHE_MAX_ENTRIES, |e| e.tick);
            guard.refusals.insert(key, e);
        }
        _ => {
            guard.refusals.remove(&key);
        }
    }
}

/// Stat-and-probe cached equivalent of `Pass::tail_rows(path, max, "\"isApiErrorMessage\"", cursor)` for
/// `Pass::session_refusals`. Reuses incremental in-memory cursors across `--dry-run` passes (which never flush
/// `autoswitch.json`) and fuses warm `walled_notifs` / `last_word` delta updates into the same single read.
pub(super) fn cached_refusal_rows(
    path: &Path,
    max: u64,
    cursor: Option<&Value>,
    fused: &FusedTailTargets<'_>,
) -> Result<(Vec<Value>, Value, Option<String>), String> {
    if fleetd_infra::transcript::is_packed(path) || fleetd_infra::transcript::partly_packed(path) {
        return cached_packed_refusal_rows(path, max, cursor);
    }
    let kind = |e: std::io::Error| format!("{:?}", e.kind());
    let mut file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(kind)?;
    let meta = file.metadata().map_err(kind)?;
    if !meta.is_file() {
        return Err("InvalidInput".into());
    }
    let (dev, ino, len) = (meta.dev(), meta.ino(), meta.len());
    let (stamp, settled) = transcript_stamp(&meta);
    let line_max = fleetd_infra::lines::line_max() as u64;
    let held = cursor
        .filter(|c| c["dev"].as_u64() == Some(dev) && c["ino"].as_u64() == Some(ino))
        .and_then(|c| c["offset"].as_u64())
        .filter(|o| *o <= len && len - *o <= line_max);
    if let Some(from) = held {
        if from == len {
            return Ok((Vec::new(), json!({"dev": dev, "ino": ino, "offset": from}), None));
        }
    }

    let canonical_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let key = (canonical_path.clone(), max);
    let existing = {
        let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        let tick = guard.next_tick();
        guard.refusals.get_mut(&key).map(|entry| {
            entry.tick = tick;
            entry.clone()
        })
    };

    if let Some(entry) = existing {
        if entry.stamp == stamp && !entry.widened {
            let covers = match held {
                Some(from) => entry.base_offset <= from && from <= entry.cursor_offset,
                None => entry.window_start == Some(len.saturating_sub(max)),
            };
            if covers {
                let ok = settled
                    || (verify_probe_at(&file, entry.base_offset, &entry.base_probe)
                        && verify_tail_probe(&file, entry.cursor_offset, &entry.tail_probe));
                if ok {
                    let min_at = held.unwrap_or(0);
                    let rows: Vec<Value> = entry.rows.into_iter().filter(|(at, _)| *at >= min_at).map(|(_, v)| v).collect();
                    let over = entry.over_offsets.iter().filter(|&&at| at >= min_at).count() as u64;
                    return Ok((rows, json!({"dev": dev, "ino": ino, "offset": entry.cursor_offset}), Pass::over_problem(over, line_max)));
                }
            }
        } else if grown(&entry.stamp, entry.widened, entry.cursor_offset, &stamp, line_max + 1) {
            let covers = match held {
                Some(from) => entry.base_offset <= from && from <= entry.cursor_offset,
                None => len - entry.cursor_offset < max && entry.window_start.is_some_and(|ws| ws <= len.saturating_sub(max)),
            };
            if covers && verify_tail_probe(&file, entry.cursor_offset, &entry.tail_probe) {
                let FusedStream { rows: delta_rows, offset: new_offset, over_offsets: delta_over, tail_probe } =
                    stream_rows_fused(&file, path, &canonical_path, stamp, entry.cursor_offset, false, fused)?;
                let mut merged_rows = entry.rows;
                merged_rows.extend(delta_rows);
                let mut merged_over = entry.over_offsets;
                merged_over.extend(delta_over);
                let (new_base, new_window_start) = match held {
                    Some(from) => {
                        merged_rows.retain(|(at, _)| *at >= from);
                        merged_over.retain(|&at| at >= from);
                        (from, None)
                    }
                    None => {
                        let new_begin = len.saturating_sub(max);
                        merged_rows.retain(|(at, _)| new_begin == 0 || *at > new_begin);
                        merged_over.retain(|&at| new_begin == 0 || at > new_begin);
                        (if new_begin == 0 { 0 } else { new_offset }, Some(new_begin))
                    }
                };
                let base_len = TRANSCRIPT_PROBE_BYTES.min(len.saturating_sub(new_base) as usize);
                let base_probe = if new_base == entry.base_offset && entry.base_probe.len() == base_len {
                    Some(entry.base_probe)
                } else {
                    read_probe_at(&file, new_base, base_len)
                };
                let out_rows: Vec<Value> = merged_rows.iter().map(|(_, v)| v.clone()).collect();
                let over_count = merged_over.len() as u64;
                let cached = base_probe.zip(tail_probe).map(|(bp, tp)| CachedRefusals {
                    tick: 0,
                    stamp,
                    base_offset: new_base,
                    base_probe: bp,
                    cursor_offset: new_offset,
                    tail_probe: tp,
                    window_start: new_window_start,
                    widened: false,
                    rows: merged_rows,
                    over_offsets: merged_over,
                });
                store_refusal_cache(key, cached);
                return Ok((out_rows, json!({"dev": dev, "ino": ino, "offset": new_offset}), Pass::over_problem(over_count, line_max)));
            }
        }
    }

    if let Some(from) = held {
        let FusedStream { rows, offset: new_offset, over_offsets, tail_probe } =
            stream_rows_fused(&file, path, &canonical_path, stamp, from, false, fused)?;
        let base_len = TRANSCRIPT_PROBE_BYTES.min(len.saturating_sub(from) as usize);
        let base_probe = read_probe_at(&file, from, base_len);
        let out_rows: Vec<Value> = rows.iter().map(|(_, v)| v.clone()).collect();
        let over_count = over_offsets.len() as u64;
        let cached = base_probe.zip(tail_probe).map(|(bp, tp)| CachedRefusals {
            tick: 0,
            stamp,
            base_offset: from,
            base_probe: bp,
            cursor_offset: new_offset,
            tail_probe: tp,
            window_start: None,
            widened: false,
            rows,
            over_offsets,
        });
        store_refusal_cache(key, cached);
        return Ok((out_rows, json!({"dev": dev, "ino": ino, "offset": new_offset}), Pass::over_problem(over_count, line_max)));
    }

    let begin = len.saturating_sub(max);
    let mut data = Vec::new();
    file.seek(SeekFrom::Start(begin)).map_err(kind)?;
    (&mut file).take(max).read_to_end(&mut data).map_err(kind)?;
    let start = if begin > 0 { data.iter().position(|b| *b == b'\n').map_or(data.len(), |i| i + 1) } else { 0 };
    let complete = data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1).max(start);
    if start < complete {
        let mut rows = Vec::new();
        let mut rel = 0usize;
        for line in data[start..complete].split(|b| *b == b'\n') {
            let line_start = begin + start as u64 + rel as u64;
            rel += line.len() + 1;
            if line.is_empty() {
                continue;
            }
            if std::str::from_utf8(line).is_ok_and(|s| s.contains("\"isApiErrorMessage\"")) {
                if let Ok(v) = serde_json::from_slice::<Value>(line) {
                    if v.is_object() {
                        rows.push((line_start, v));
                    }
                }
            }
        }
        let cursor_offset = begin + complete as u64;
        let first_line_at = begin + start as u64;
        let base_len = TRANSCRIPT_PROBE_BYTES.min(data.len().saturating_sub(start));
        let base_probe = data[start..start + base_len].to_vec();
        let tail_len = TRANSCRIPT_PROBE_BYTES.min(cursor_offset as usize);
        let tail_probe = if complete >= tail_len {
            Some(data[complete - tail_len..complete].to_vec())
        } else {
            read_probe_at(&file, cursor_offset - tail_len as u64, tail_len)
        };
        let out_rows: Vec<Value> = rows.iter().map(|(_, v)| v.clone()).collect();
        let cached = tail_probe.map(|tp| CachedRefusals {
            tick: 0,
            stamp,
            base_offset: first_line_at,
            base_probe,
            cursor_offset,
            tail_probe: tp,
            window_start: Some(begin),
            widened: false,
            rows,
            over_offsets: Vec::new(),
        });
        store_refusal_cache(key, cached);
        return Ok((out_rows, json!({"dev": dev, "ino": ino, "offset": cursor_offset}), None));
    }

    let (from, skip) = if begin == 0 {
        (0, false)
    } else if data.first() == Some(&b'\n') {
        (begin + 1, false)
    } else {
        match Pass::line_start(&file, begin, line_max) {
            Ok(from) => (from, false),
            Err(_) => (begin, true),
        }
    };
    let FusedStream { rows, offset, over_offsets, .. } = stream_rows_fused(&file, path, &canonical_path, stamp, from, skip, fused)?;
    store_refusal_cache(key, None);
    let out_rows: Vec<Value> = rows.into_iter().map(|(_, v)| v).collect();
    Ok((out_rows, json!({"dev": dev, "ino": ino, "offset": offset}), Pass::over_problem(over_offsets.len() as u64, line_max)))
}

pub(super) fn transcript_stamp(meta: &std::fs::Metadata) -> (TranscriptStamp, bool) {
    let stamp = fleetd_infra::filecache::FileStamp::from_meta(meta);
    (stamp, stamp.settled())
}

pub(super) fn read_probe_at(file: &std::fs::File, at: u64, len: usize) -> Option<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    if len == 0 {
        return Some(Vec::new());
    }
    let mut buf = vec![0u8; len];
    file.read_exact_at(&mut buf, at).ok()?;
    Some(buf)
}

pub(super) fn verify_probe_at(file: &std::fs::File, at: u64, expected: &[u8]) -> bool {
    if expected.is_empty() {
        return true;
    }
    read_probe_at(file, at, expected.len()).is_some_and(|actual| actual == expected)
}

pub(super) fn verify_tail_probe(file: &std::fs::File, cursor_offset: u64, expected: &[u8]) -> bool {
    if expected.is_empty() {
        return cursor_offset == 0;
    }
    let Some(at) = cursor_offset.checked_sub(expected.len() as u64) else { return false };
    verify_probe_at(file, at, expected)
}

pub(super) struct TailScan {
    pub(super) window_start: u64,
    pub(super) head_probe: Vec<u8>,
    pub(super) cursor_offset: u64,
    pub(super) tail_probe: Vec<u8>,
    pub(super) widened: bool,
    pub(super) rows: Vec<(u64, Value)>,
}

pub(super) fn stream_rows_with_offsets(file: std::fs::File, from: u64, needle: &str, skip: bool) -> Result<(Vec<(u64, Value)>, u64), String> {
    let kind = |e: std::io::Error| format!("{:?}", e.kind());
    let mut lines = fleetd_infra::lines::Lines::from_offset(file, from).map_err(kind)?;
    let (mut rows, mut offset) = (Vec::new(), from);
    if skip {
        offset += lines.skip_line().map_err(kind)?;
    }
    while let Some(line) = lines.next_line().map_err(kind)? {
        if line.over_long {
            offset = line.at + line.len;
            continue;
        }
        if !line.terminated {
            break;
        }
        offset = line.at + line.len;
        if std::str::from_utf8(line.bytes()).is_ok_and(|s| s.contains(needle)) {
            if let Ok(v) = serde_json::from_slice::<Value>(line.bytes()) {
                if v.is_object() {
                    rows.push((line.at, v));
                }
            }
        }
    }
    Ok((rows, offset))
}

pub(super) fn full_tail_scan(mut file: std::fs::File, len: u64, max: u64, needle: &str) -> Result<TailScan, String> {
    let kind = |e: std::io::Error| format!("{:?}", e.kind());
    let line_max = fleetd_infra::lines::line_max() as u64;
    let begin = len.saturating_sub(max);
    let mut data = Vec::new();
    file.seek(SeekFrom::Start(begin)).map_err(kind)?;
    (&mut file).take(max).read_to_end(&mut data).map_err(kind)?;
    let start = if begin > 0 { data.iter().position(|b| *b == b'\n').map_or(data.len(), |i| i + 1) } else { 0 };
    let complete = data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1).max(start);
    if start < complete {
        let mut rows = Vec::new();
        let mut rel = 0usize;
        for line in data[start..complete].split(|b| *b == b'\n') {
            let line_start = begin + start as u64 + rel as u64;
            rel += line.len() + 1;
            if line.is_empty() {
                continue;
            }
            if std::str::from_utf8(line).is_ok_and(|s| s.contains(needle)) {
                if let Ok(v) = serde_json::from_slice::<Value>(line) {
                    if v.is_object() {
                        rows.push((line_start, v));
                    }
                }
            }
        }
        let cursor_offset = begin + complete as u64;
        let head_len = TRANSCRIPT_PROBE_BYTES.min(data.len());
        let head_probe = data[..head_len].to_vec();
        let tail_len = TRANSCRIPT_PROBE_BYTES.min(cursor_offset as usize);
        let tail_probe = if complete >= tail_len {
            data[complete - tail_len..complete].to_vec()
        } else {
            read_probe_at(&file, cursor_offset - tail_len as u64, tail_len).ok_or_else(|| "probe read failed".to_owned())?
        };
        return Ok(TailScan {
            window_start: begin,
            head_probe,
            cursor_offset,
            tail_probe,
            widened: false,
            rows,
        });
    }
    let (from, skip) = if begin == 0 {
        (0, false)
    } else if data.first() == Some(&b'\n') {
        (begin + 1, false)
    } else {
        match Pass::line_start(&file, begin, line_max) {
            Ok(from) => (from, false),
            Err(_) => (begin, true),
        }
    };
    let head_len = TRANSCRIPT_PROBE_BYTES.min(data.len());
    let head_probe = data[..head_len].to_vec();
    let probe_file = file.try_clone().map_err(kind)?;
    let (rows, cursor_offset) = stream_rows_with_offsets(file, from, needle, skip)?;
    let tail_len = TRANSCRIPT_PROBE_BYTES.min(cursor_offset as usize);
    let tail_probe = read_probe_at(&probe_file, cursor_offset - tail_len as u64, tail_len)
        .ok_or_else(|| "probe read failed".to_owned())?;
    Ok(TailScan {
        window_start: begin,
        head_probe,
        cursor_offset,
        tail_probe,
        widened: true,
        rows,
    })
}

pub(super) fn pick_best_message(initial: Option<(Value, f64, u64)>, rows: Vec<(u64, Value)>) -> Option<(Value, f64, u64)> {
    let mut best = initial;
    for (line_start, r) in rows {
        if !matches!(r["type"].as_str(), Some("user" | "assistant")) || r["isSidechain"] == true || own_note(&r) {
            continue;
        }
        let Some(at) = r["timestamp"].as_str().and_then(fleetd_infra::time::UtcTimestamp::parse_iso_utc).map(|t| t.as_unix_f64()) else {
            continue;
        };
        if best.as_ref().is_none_or(|(_, prev_at, _)| at >= *prev_at) {
            best = Some((r, at, line_start));
        }
    }
    best
}

pub(super) fn cached_last_word(path: &Path, max: u64) -> Result<Option<(Value, f64)>, String> {
    let kind = |e: std::io::Error| format!("{:?}", e.kind());
    let lmeta = std::fs::symlink_metadata(path).map_err(kind)?;
    if !lmeta.file_type().is_file() {
        return Err("InvalidInput".into());
    }
    let key = (path.to_path_buf(), max);
    let (lstamp, lsettled) = transcript_stamp(&lmeta);
    if lsettled {
        let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        let tick = guard.next_tick();
        if let Some(entry) = guard.last_word.get_mut(&key) {
            if entry.stamp == lstamp {
                entry.tick = tick;
                return Ok(entry.best.as_ref().map(|(v, at, _)| (v.clone(), *at)));
            }
        }
    }
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(kind)?;
    let meta = file.metadata().map_err(kind)?;
    if !meta.is_file() {
        return Err("InvalidInput".into());
    }
    let (stamp, settled) = transcript_stamp(&meta);
    let existing = {
        let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        let tick = guard.next_tick();
        guard.last_word.get_mut(&key).map(|entry| {
            entry.tick = tick;
            entry.clone()
        })
    };
    if let Some(entry) = existing {
        if entry.stamp == stamp {
            let ok = settled
                || (verify_probe_at(&file, entry.window_start, &entry.head_probe)
                    && verify_tail_probe(&file, entry.cursor_offset, &entry.tail_probe));
            if ok {
                return Ok(entry.best.map(|(v, at, _)| (v, at)));
            }
        } else if grown(&entry.stamp, entry.widened, entry.cursor_offset, &stamp, max)
            && verify_tail_probe(&file, entry.cursor_offset, &entry.tail_probe)
        {
            if let Ok(stream_file) = file.try_clone() {
                if let Ok((delta_rows, new_offset)) = stream_rows_with_offsets(stream_file, entry.cursor_offset, "\"message\"", false) {
                    let new_best = pick_best_message(entry.best.clone(), delta_rows);
                    let new_begin = stamp.len.saturating_sub(max);
                    let window_ok = match &new_best {
                        None => true,
                        Some((_, _, line_start)) => new_begin == 0 || *line_start > new_begin,
                    };
                    if window_ok {
                        let tail_len = TRANSCRIPT_PROBE_BYTES.min(new_offset as usize);
                        let head_len = TRANSCRIPT_PROBE_BYTES.min((stamp.len - new_begin) as usize);
                        let head_probe = if new_begin == entry.window_start && entry.head_probe.len() == head_len {
                            Some(entry.head_probe)
                        } else {
                            read_probe_at(&file, new_begin, head_len)
                        };
                        let tail_probe = read_probe_at(&file, new_offset - tail_len as u64, tail_len);
                        let ans = new_best.as_ref().map(|(v, at, _)| (v.clone(), *at));
                        if let (Some(head_probe), Some(tail_probe)) = (head_probe, tail_probe) {
                            let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
                            let tick = guard.next_tick();
                            guard.last_word.insert(key, CachedLastWord {
                                tick,
                                stamp,
                                window_start: new_begin,
                                head_probe,
                                cursor_offset: new_offset,
                                tail_probe,
                                widened: false,
                                best: new_best,
                            });
                        }
                        return Ok(ans);
                    }
                }
            }
        }
    }
    let scan = full_tail_scan(file, stamp.len, max, "\"message\"")?;
    let best = pick_best_message(None, scan.rows);
    let ans = best.as_ref().map(|(v, at, _)| (v.clone(), *at));
    let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
    let tick = guard.next_tick();
    evict_oldest(&mut guard.last_word, &key, TRANSCRIPT_CACHE_MAX_ENTRIES, |e| e.tick);
    guard.last_word.insert(key, CachedLastWord {
        tick,
        stamp,
        window_start: scan.window_start,
        head_probe: scan.head_probe,
        cursor_offset: scan.cursor_offset,
        tail_probe: scan.tail_probe,
        widened: scan.widened,
        best,
    });
    Ok(ans)
}

pub(super) fn parse_walled_notifs(rows: Vec<(u64, Value)>, words: &[String]) -> Vec<CachedNotif> {
    let tag = |text: &str, open: &str, close: &str| {
        text.split_once(open).and_then(|(_, r)| r.split_once(close)).map(|(v, _)| v.trim().to_owned())
    };
    let mut out = Vec::new();
    for (line_start, row) in rows {
        let Some(at) = row["timestamp"].as_str().and_then(fleetd_infra::time::UtcTimestamp::parse_iso_utc).map(|t| t.as_unix_f64()) else {
            continue;
        };
        let text = if row["type"] == "queue-operation" { row["content"].as_str().unwrap_or_default().to_owned() } else { error_text(&row) };
        let Some(id) = tag(&text, "<task-id>", "</task-id>") else { continue };
        // Why it ended is the notice's summary; its result is the helper's own words, which may quote a limit.
        let summary = tag(&text, "<summary>", "</summary>");
        let summary = summary.as_deref().unwrap_or(&text);
        let walled = tag(&text, "<status>", "</status>").as_deref() == Some("failed")
            && rule::is_refusal(words, summary, Some("rate_limit"), None);
        let until = if walled { fleetd_seats::health::dated_wait(summary, at, None).0 } else { None };
        let name = agent_name(&text);
        out.push(CachedNotif { line_start, at, id, walled, name, until });
    }
    out
}

pub(super) fn cached_walled_notifs(path: &Path, max: u64, words: &[String]) -> Result<Vec<CachedNotif>, String> {
    let kind = |e: std::io::Error| format!("{:?}", e.kind());
    if fleetd_infra::transcript::is_packed(path) || fleetd_infra::transcript::partly_packed(path) {
        let (pair, _, _, settled) = packed_pair_stamp(path)?;
        let words_key = fleetd_infra::crypto::sha256_hex(words.join("\0").as_bytes());
        let key = (path.to_path_buf(), max, words_key);
        if settled {
            let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
            let tick = guard.next_tick();
            if let Some(entry) = guard.packed_walled_notifs.get_mut(&key) {
                if entry.pair == pair {
                    entry.tick = tick;
                    return Ok(entry.entries.clone());
                }
            }
        }
        let (tail_bytes, total_len) = fleetd_infra::transcript::tail_and_length(path, max).map_err(kind)?;
        let begin = total_len.saturating_sub(tail_bytes.len() as u64);
        let rows = match parse_tail_slice_rows(&tail_bytes, begin, "<task-notification>") {
            Some((rows, _)) => rows,
            None => {
                let file = fleetd_infra::transcript::open_own(path).map_err(kind)?;
                let len = file.metadata().map_err(kind)?.len();
                full_tail_scan(file, len, max, "<task-notification>")?.rows
            }
        };
        let entries = parse_walled_notifs(rows, words);
        if settled && packed_pair_stamp(path).ok().is_some_and(|(post, _, _, ok)| ok && post == pair) {
            let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
            let tick = guard.next_tick();
            evict_oldest(&mut guard.packed_walled_notifs, &key, TRANSCRIPT_CACHE_MAX_ENTRIES, |e| e.tick);
            guard.packed_walled_notifs.insert(key, CachedPackedWalledNotifs { tick, pair, entries: entries.clone() });
        }
        return Ok(entries);
    }
    let lmeta = std::fs::symlink_metadata(path).map_err(kind)?;
    if !lmeta.file_type().is_file() {
        return Err("InvalidInput".into());
    }
    let words_key = fleetd_infra::crypto::sha256_hex(words.join("\0").as_bytes());
    let key = (path.to_path_buf(), max, words_key);
    let (lstamp, lsettled) = transcript_stamp(&lmeta);
    if lsettled {
        let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        let tick = guard.next_tick();
        if let Some(entry) = guard.walled_notifs.get_mut(&key) {
            if entry.stamp == lstamp {
                entry.tick = tick;
                return Ok(entry.entries.clone());
            }
        }
    }
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(kind)?;
    let meta = file.metadata().map_err(kind)?;
    if !meta.is_file() {
        return Err("InvalidInput".into());
    }
    let (stamp, settled) = transcript_stamp(&meta);
    let existing = {
        let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        let tick = guard.next_tick();
        guard.walled_notifs.get_mut(&key).map(|entry| {
            entry.tick = tick;
            entry.clone()
        })
    };
    if let Some(entry) = existing {
        if entry.stamp == stamp {
            let ok = settled
                || (verify_probe_at(&file, entry.window_start, &entry.head_probe)
                    && verify_tail_probe(&file, entry.cursor_offset, &entry.tail_probe));
            if ok {
                return Ok(entry.entries);
            }
        } else if grown(&entry.stamp, entry.widened, entry.cursor_offset, &stamp, max)
            && verify_tail_probe(&file, entry.cursor_offset, &entry.tail_probe)
        {
            if let Ok(stream_file) = file.try_clone() {
                if let Ok((delta_rows, new_offset)) = stream_rows_with_offsets(stream_file, entry.cursor_offset, "<task-notification>", false) {
                    let new_begin = stamp.len.saturating_sub(max);
                    let mut merged: Vec<CachedNotif> = entry
                        .entries
                        .into_iter()
                        .filter(|e| new_begin == 0 || e.line_start > new_begin)
                        .collect();
                    merged.extend(parse_walled_notifs(delta_rows, words));
                    let tail_len = TRANSCRIPT_PROBE_BYTES.min(new_offset as usize);
                    let head_len = TRANSCRIPT_PROBE_BYTES.min((stamp.len - new_begin) as usize);
                    let head_probe = if new_begin == entry.window_start && entry.head_probe.len() == head_len {
                        Some(entry.head_probe)
                    } else {
                        read_probe_at(&file, new_begin, head_len)
                    };
                    let tail_probe = read_probe_at(&file, new_offset - tail_len as u64, tail_len);
                    let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
                    if merged.len() <= TRANSCRIPT_CACHE_MAX_NOTIFS_PER_FILE {
                        if let (Some(head_probe), Some(tail_probe)) = (head_probe, tail_probe) {
                            let tick = guard.next_tick();
                            guard.walled_notifs.insert(key, CachedWalledNotifs {
                                tick,
                                stamp,
                                window_start: new_begin,
                                head_probe,
                                cursor_offset: new_offset,
                                tail_probe,
                                widened: false,
                                entries: merged.clone(),
                            });
                        } else {
                            guard.walled_notifs.remove(&key);
                        }
                    } else {
                        guard.walled_notifs.remove(&key);
                    }
                    return Ok(merged);
                }
            }
        }
    }
    let scan = full_tail_scan(file, stamp.len, max, "<task-notification>")?;
    let entries = parse_walled_notifs(scan.rows, words);
    let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
    if entries.len() <= TRANSCRIPT_CACHE_MAX_NOTIFS_PER_FILE {
        let tick = guard.next_tick();
        evict_oldest(&mut guard.walled_notifs, &key, TRANSCRIPT_CACHE_MAX_ENTRIES, |e| e.tick);
        guard.walled_notifs.insert(key, CachedWalledNotifs {
            tick,
            stamp,
            window_start: scan.window_start,
            head_probe: scan.head_probe,
            cursor_offset: scan.cursor_offset,
            tail_probe: scan.tail_probe,
            widened: scan.widened,
            entries: entries.clone(),
        });
    } else {
        guard.walled_notifs.remove(&key);
    }
    Ok(entries)
}
