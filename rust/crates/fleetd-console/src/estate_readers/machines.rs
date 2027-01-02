//! The machines: the boxes and the queue, the capacity call behind them, the cards, and the disks.
use super::*;
use super::quota::{f64_field, this_machine_node};

/// The boxes and the queue, both from one `fab capacity --json` reply (`stack.fab.capacity_argv`): what fab says now.
pub(crate) fn read_nodes(store: &BackingStore, primary: PathBuf) -> PageData {
    if fab_off(store) {
        let key = store.global_path("settings.json");
        return ready_doc("fab capacity", &key, 0, json!({"nodes": [], "off": NO_FAB, "queue": {"state": "off", "why": NO_FAB}}));
    }
    doc_or(store, "node capacity", primary, |p| {
        let call = PathBuf::from(capacity_call(store).0.join(" "));
        let reply = read_capacity(store);
        // The counts and the readable rows (the page's Queued table) of that reply. Unread rows stay absent.
        let (queue, rows) = queue_facts(&reply);
        let finish = |mut doc: Value| { doc["queue"] = queue; if let Some(rows) = rows { doc["queued"] = rows; } doc };
        let why = match reply {
            Ok((doc, bytes)) => match doc["nodes"].as_array().filter(|a| !a.is_empty()) {
                Some(boxes) => {
                    let nodes: Vec<Value> = boxes.iter().map(live_node).collect();
                    let at = f64_field(&doc, "now").unwrap_or_else(now_unix_f64);
                    return with_vitals(store, ready_doc("fab capacity", &call, bytes, finish(json!({"at": at, "basis": "fab", "nodes": nodes, "drive_wear": doc["drive_wear"]}))));
                }
                None => format!("`{}` named no box", call.display()),
            },
            Err(why) => why,
        };
        let fab = SourceReport::unknown("fab capacity", &call, true, why.clone());
        let upath = store.global_path(".state/utilization.jsonl");
        let mut page = match opt_jsonl(store, &upath) {
            Ok(Some((rows, bytes))) => match rows.last() {
                Some(snap) => {
                    let nodes: Vec<Value> = snap["nodes"].as_array().into_iter().flatten().map(snapshot_node).collect();
                    ready_doc("node capacity", &upath, bytes, finish(json!({"at": snap["at"], "basis": "snapshot", "why": why, "nodes": nodes})))
                }
                None => missing_doc("node capacity", &upath, NO_MACHINES_YET),
            },
            // No root was ever enrolled and the meter never wrote a row: fab was never set up here. A root lost after
            // use has rows, so it takes the arm above.
            Ok(None) if why.contains("no fabd client root") => return ready_doc("fab capacity", p, 0, json!({"nodes": [], "off": NO_ROOT, "queue": {"state": "off", "why": NO_ROOT}})),
            Ok(None) => missing_doc("node capacity", p, NO_MACHINES_YET),
            Err(e) => unknown_doc("node capacity", &upath, &e),
        };
        page.sources.push(fab);
        if page.state == "ok" { with_vitals(store, page) } else { page }
    })
}

/// Each box's memory and graphics cards beside its fab row, from the vitals document `fleet vitals` writes. fab calls
/// this machine `local` where vitals uses its hostname, so that name is kept as `also`. A document that does not read
/// leaves the boxes without `ram` and `gpu_cards`, and its source says why.
fn with_vitals(store: &BackingStore, mut page: PageData) -> PageData {
    let Some(path) = store.user_cache_fleet().map(|d| d.join("vitals.json")) else { return page };
    let (doc, bytes) = match read_json_document(&path, store.limits().max_json_document_bytes) {
        Ok(read) => read,
        Err(e) => { page.sources.push(SourceReport::unknown("vitals", &path, true, e.to_string())); return page; }
    };
    let here = this_machine_node(&doc).cloned();
    let seen = doc["nodes"].as_array().map_or(&[][..], Vec::as_slice);
    let Some(facts) = page.facts.get_mut("document") else { return page };
    for row in facts["nodes"].as_array_mut().into_iter().flatten() {
        let local = sv(row, "executor") == "local" || sv(row, "host") == "local";
        let Some(v) = seen.iter().find(|v| sv(v, "host") == sv(row, "host")).or(here.as_ref().filter(|_| local)) else { continue };
        if sv(v, "host") != sv(row, "host") { row["also"] = v["host"].clone(); }
        // A box vitals could not reach is written with 0 GB and 0 threads; neither is a reading.
        if let Some(total) = f64_field(v, "ram_gb").filter(|t| *t > 0.0) { row["ram"] = json!({"total_gb": total, "free_gb": size_gb(sv(v, "ram_free"))}); }
        if let Some(n) = f64_field(v, "threads").filter(|n| *n > 0.0) { row["threads"] = json!(n); }
        if v["gpu_cards"].is_array() { row["gpu_cards"] = v["gpu_cards"].clone(); }
    }
    facts["vitals_at"] = fleetd_infra::time::UtcTimestamp::parse_rfc3339(sv(&doc, "generated")).map_or(Value::Null, |t| json!(t.as_unix_f64()));
    page.sources.push(SourceReport::ready("vitals", &path, true, bytes));
    page
}

/// "25.3G" as GB; anything else ("?") is no reading.
fn size_gb(s: &str) -> Option<f64> {
    let s = s.trim();
    let unit = match s.chars().last()? { 'T' => 1024.0, 'G' => 1.0, 'M' => 1.0 / 1024.0, _ => return None };
    s[..s.len() - 1].parse::<f64>().ok().filter(|v| v.is_finite()).map(|v| v * unit)
}

/// The budget the free cores are out of. Free beyond it (a quiet-capped box whose physical free exceeds the fleet's
/// claim) has no total to pair with, so it is null: "40 of 28 cores free" cannot be true.
fn budget_for(free: Option<f64>, budget: Option<f64>) -> Value {
    budget.filter(|b| free.is_none_or(|f| f <= *b)).map_or(Value::Null, |b| json!(b))
}

/// One box as fab reports it now, holding only what the page draws.
fn live_node(n: &Value) -> Value {
    let free = f64_field(&n["free"], "cores");
    let keep = |from: &Value, keys: &[&str]| Value::Object(keys.iter().filter_map(|k| from.get(*k).filter(|v| !v.is_null()).map(|v| ((*k).to_owned(), v.clone()))).collect());
    let mut row = keep(n, &[
        "host", "state", "executor", "online_cpus", "probe_error", "roles", "holds", "held",
        "power_bound", "gate_admission", "load_source", "off", "drive_wear",
    ]);
    row["budget_cores"] = budget_for(free, f64_field(n, "budget_cores"));
    row["free"] = json!({"cores": free});
    row["running"] = keep(&n["running"], &["jobs", "claimed_cores", "busy_cores", "busy_unread"]);
    row["probe"] = keep(&n["probe"], &[
        "load", "stale_s", "measured_idle_pct", "cpu_pressure_pct",
        "io_pressure_pct", "memory_pressure_pct", "stalled",
        "sampled_at",
    ]);
    row
}

/// One box of the utilization meter's row: free_cores is the physical free, claim_cores the fleet's claim
/// (min(budget, quiet)), the only total the row carries.
fn snapshot_node(n: &Value) -> Value {
    let free = f64_field(n, "free_cores");
    json!({
        "host": sv(n, "host"), "state": sv(n, "state"),
        "budget_cores": budget_for(free, f64_field(n, "claim_cores")),
        "free": {"cores": free}, "running": {"jobs": n["running_jobs"].as_u64()}, "probe": {"load": f64_field(n, "load")},
        "roles": n.get("roles").cloned().unwrap_or_else(|| json!([])),
    })
}

/// One `fab capacity --json` reply and its bytes: the resident's own fresh reading of the same argv when it is bound, else
/// that argv run here. A bound reading costs no bytes.
pub(crate) fn read_capacity(store: &BackingStore) -> Result<(Value, u64), String> {
    if fab_off(store) { return Err(NO_FAB.into()); }
    let (argv, timeout_s) = capacity_call(store);
    if let Some(doc) = store.read_fab_capacity_if_bound(&argv).filter(|_| !argv.is_empty()) { return Ok((doc, 0)); }
    run_capacity_argv(&argv, timeout_s).map(|out| (serde_json::from_slice::<Value>(&out).unwrap_or(Value::Null), out.len() as u64))
}

/// fab's queue counts as the Nodes tile's `queue` fact, from `fab capacity --json` (the fab client call the stack's
/// fab layer runs, fleetd-bones stack_pass/layers.rs `fab_client`, default `stack.fab.capacity_argv`, bounded by
/// `stack.fab_timeout_s`): every project's waiting jobs whoever reads, plus the caller-held ones.
/// `{state: ok, queued, unplaced, pin_waiting, hard_pinned, placed, oldest_wait_s, scope}`.
///
/// fabd counts every project's waiting jobs under `placement` (queued unplaced + pin_waiting + hard_pinned), while its
/// `queued` list holds only the rows the reader's binding may read, so the counts are the answer and the list is used
/// only when the counts are absent (an older fab), and then says its scope. The empty case is armed: a read with
/// nothing waiting is 0, state ok. A fab that cannot run, exits non-zero, times out or answers no JSON object is
/// UNKNOWN with its why: the tile says it did not read, never a false "0 queued".
///
/// One capacity reply's two queue facts: those counts, and the readable queued rows (its
/// `queued` list, each row as fab sends it), or None when the call did not answer or sent no list: an explicit [] is a
/// read with nothing waiting, while {} or a string is no list at all. The counts come from `placement` and cover every
/// project, so the table of rows may be shorter than the count and says so by its scope.
fn queue_facts(reply: &Result<(Value, u64), String>) -> (Value, Option<Value>) {
    match reply {
        Ok((doc, _)) => (queue_from_capacity(doc), doc.get("queued").filter(|v| v.is_array()).cloned()),
        Err(why) => (json!({"state": "UNKNOWN", "why": why}), None),
    }
}

/// Whether this box uses no fab (`forge.fab_cli` is empty): then nothing here asks it.
fn fab_off(store: &BackingStore) -> bool {
    opt_doc(store, &store.global_path("settings.json")).ok().flatten().is_some_and(|(s, _)| s.as_object().is_some_and(fleetd_bones::settings::fab_off))
}

/// An argv setting of the estate's settings document, as `fleet settings get` answers it.
fn argv_setting(doc: &Value, key: &str) -> Vec<String> {
    fleetd_infra::settings_read::ShippedSettings::with(doc.as_object().cloned().unwrap_or_default()).words(key)
}

/// Timeout in seconds for fab capacity queries run by the console Nodes reader.
const FAB_TIMEOUT_S: f64 = 10.0;

/// The fab client call the Nodes reader runs: `stack.fab.capacity_argv` from the estate's
/// settings, else the shipped catalog default (fab capacity --json), bounded by [`FAB_TIMEOUT_S`].
fn capacity_call(store: &BackingStore) -> (Vec<String>, f64) {
    let settings_doc = opt_doc(store, &store.global_path("settings.json")).ok().flatten().map(|(s, _)| s).unwrap_or(Value::Null);
    let argv = argv_setting(&settings_doc, "stack.fab.capacity_argv");
    (argv, FAB_TIMEOUT_S)
}

/// Run the capacity argv bounded in time and bytes; its why when it could not run, failed or timed out.
fn run_capacity_argv(argv: &[String], timeout_s: f64) -> Result<Vec<u8>, String> {
    let Some((bin, args)) = argv.split_first() else { return Err("stack.fab.capacity_argv is empty, so no fab call to read the queue".into()) };
    let mut cmd = std::process::Command::new(bin);
    cmd.args(args);
    let shown = argv.join(" ");
    match fleetd_infra::child::capped(&mut cmd, None, fleetd_infra::time::safe_duration_secs(timeout_s), 4 << 20) {
        Err(e) => Err(format!("`{shown}` could not run: {e}")),
        Ok(g) if !g.finished() => Err(format!("`{shown}` gave no answer in {timeout_s}s")),
        Ok(g) if !g.ok() => {
            let said = if g.err.is_empty() { String::from_utf8_lossy(&g.out).into_owned() } else { String::from_utf8_lossy(&g.err).into_owned() };
            let first = said.trim().lines().next().unwrap_or("").chars().take(200).collect::<String>();
            Err(format!("`{shown}` exited {}: {first}", g.code().map_or("?".into(), |c| c.to_string())))
        }
        Ok(g) => Ok(g.out),
    }
}

/// The page asks fab for its bookings at most this often: the answer is large.
const CARD_BOOKINGS_TTL: Duration = Duration::from_secs(300);
/// The last answer and when it was asked for; one that did not read is held as long.
pub(crate) type CardBookings = Mutex<Option<(std::time::Instant, Result<Arc<Value>, String>)>>;

/// fab's bookings for the Machines page's trial lines, in one question (`node.holds`): those ended in the last 168
/// hours, those in force and those for a later hour. Asked through the capacity call's own fab client.
pub(crate) fn card_bookings(store: &BackingStore, held: &CardBookings) -> Result<Arc<Value>, String> {
    if fab_off(store) { return Err(NO_FAB.into()); }
    let mut held = held.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, answer)) = held.as_ref().filter(|(at, _)| at.elapsed() < CARD_BOOKINGS_TTL) { return answer.clone(); }
    let (capacity, timeout_s) = capacity_call(store);
    let argv: Vec<String> = capacity.first().into_iter().cloned().chain(["book", "list", "--ended", "--hours", "168", "--json"].map(str::to_owned)).collect();
    let answer = match capacity.is_empty() {
        true => Err("stack.fab.capacity_argv is empty, so no fab client to ask".to_owned()),
        false => run_capacity_argv(&argv, timeout_s).map_err(|_| "the build runner did not answer".to_owned()).and_then(|out| {
            serde_json::from_slice::<Value>(&out).ok().filter(|v| ["ended", "holds", "planned"].iter().all(|k| v[*k].is_array())).map(Arc::new)
                .ok_or_else(|| "the build runner answered no list of bookings".to_owned())
        }),
    };
    *held = Some((std::time::Instant::now(), answer.clone()));
    answer
}

/// One card's trial time, and the start of the next one booked for it.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct CardTrial { pub(crate) today_s: i64, pub(crate) week_s: i64, pub(crate) next: Option<i64> }

/// The cards a booking's purpose puts on trial: those its `cards=` words name, none for a booking that is no trial.
/// Not a trial, by the purpose's words and nothing else: serving people (it begins `coding:` or `Genie`), the landing
/// system's load test and the release walk.
fn trial_cards(purpose: &str) -> Vec<&str> {
    let said = purpose.split_whitespace().filter(|w| !w.starts_with("cards=")).collect::<Vec<_>>().join(" ").to_lowercase();
    if ["coding:", "genie"].iter().any(|w| said.starts_with(w)) || ["load test", "release walk"].iter().any(|w| said.contains(w)) { return Vec::new(); }
    // A name is drawn for a visitor too, so only what reads as a card's name is one: it carries a number, as no "none" does.
    let named = |c: &&str| c.bytes().any(|b| b.is_ascii_digit()) && c.len() <= 32 && c.chars().all(|ch| ch.is_ascii_alphanumeric() || "-_.".contains(ch));
    purpose.split_whitespace().filter_map(|w| w.strip_prefix("cards=")).flat_map(|list| list.split(',')).filter(named).collect()
}

/// Each (box, card)'s trial time since `midnight` and over the 168 hours before `now`: the whole of every hold, one still
/// running up to `now`, two holds of one card at one time counted once.
pub(crate) fn card_trials(reply: &Value, now: i64, midnight: i64) -> BTreeMap<(String, String), CardTrial> {
    let week = now - 168 * 3600;
    let mut spans: BTreeMap<(String, String), Vec<(i64, i64)>> = BTreeMap::new();
    let mut out: BTreeMap<(String, String), CardTrial> = BTreeMap::new();
    for list in ["ended", "holds", "planned"] {
        for row in reply[list].as_array().into_iter().flatten() {
            let book = &row["book"];
            let (Some(node), Some(at)) = (row["node"].as_str().or_else(|| row["host"].as_str()), book["at"].as_i64()) else { continue };
            for card in trial_cards(book["purpose"].as_str().unwrap_or_default()) {
                let key = (node.to_owned(), card.to_owned());
                if list == "planned" {
                    if at > now { let next = &mut out.entry(key).or_default().next; *next = Some(next.map_or(at, |n| n.min(at))); }
                    continue;
                }
                let end = if list == "holds" { Some(now) } else { row["ended_at"].as_i64() };
                if let Some((from, to)) = end.map(|end| (at.max(week), end.min(now))).filter(|(from, to)| to > from) { spans.entry(key).or_default().push((from, to)); }
            }
        }
    }
    // One card booked under two names of one box ("rtx3090ti" beside "3090ti") is one card.
    let short = |(node, card): &(String, String)| Some((node.clone(), card.strip_prefix("rtx")?.trim_start_matches('-').to_owned()));
    let twice: Vec<_> = spans.keys().chain(out.keys()).filter_map(|k| short(k).filter(|s| spans.contains_key(s) || out.contains_key(s)).map(|s| (k.clone(), s))).collect();
    for (long, short) in twice {
        if let Some(more) = spans.remove(&long) { spans.entry(short.clone()).or_default().extend(more); }
        if let Some(at) = out.remove(&long).and_then(|t| t.next) { let next = &mut out.entry(short).or_default().next; *next = Some(next.map_or(at, |n| n.min(at))); }
    }
    for (key, mut held) in spans {
        held.sort_unstable();
        let trial = out.entry(key).or_default();
        let mut counted = week;
        for (from, to) in held {
            let from = from.max(counted);
            trial.week_s += (to - from).max(0);
            trial.today_s += (to - from.max(midnight)).max(0);
            counted = counted.max(to);
        }
    }
    out
}

const DRIVES_SKIP_PREFIXES: &[&str] = &["/boot", "/System/Volumes/"];

fn parse_drive_pct(v: &Value) -> u64 {
    if let Some(n) = v.as_u64() { return n; }
    v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().trim_end_matches('%').trim().parse::<f64>().ok()))
        .filter(|x| x.is_finite() && *x >= 0.0).map_or(0, |f| f.round() as u64)
}

/// The vitals pass reads the disks: the fleet-vitals-collect timer (120s), or `fleet vitals collect`.
pub(crate) const NO_DISKS_READ: &str = "No computer's disks have been read yet. Fleet reads them every two minutes once that is installed; to read them now, run: fleet vitals collect";

pub(crate) fn read_drives(store: &BackingStore, primary: PathBuf) -> PageData {
    doc_or(store, "vitals", primary, |p| {
        let pack_vitals = crate::node_history::dir(store.settings()).join("vitals.json");
        let cpath = match store.user_cache_fleet().map(|d| d.join("vitals.json")) {
            Some(fp) if fp.exists() => fp,
            Some(_) if pack_vitals.exists() => pack_vitals.clone(),
            Some(fp) => fp,
            None if pack_vitals.exists() => pack_vitals.clone(),
            None => return missing_doc("vitals", p, NO_DISKS_READ),
        };
        let (dmap, cleaners, cloud_drives) = read_drive_extras(store, &pack_vitals);
        let home = store.user_home();
        match read_json_document(&cpath, store.limits().max_json_document_bytes) {
            Ok((doc, bytes)) if doc.get("boxes").is_some() => ready_doc("vitals", &cpath, bytes, doc),
            Ok((doc, bytes)) => {
                let Some(raw_nodes) = doc.get("nodes").and_then(Value::as_array) else { return unknown_doc("vitals", &cpath, &ReadError::Shape("missing nodes array".into())); };
                let stale_after_s = fleetd_infra::VITALS_STALE_AFTER_S;
                let generated = sv(&doc, "generated");
                let age = fleetd_infra::time::UtcTimestamp::parse_rfc3339(generated).zip(fleetd_infra::time::UtcTimestamp::now()).map(|(g, n)| n.as_unix_f64() - g.as_unix_f64());
                let (mut named, mut boxes) = (BTreeSet::new(), Vec::new());
                for n in raw_nodes {
                    let host = sv(n, "host");
                    if host.is_empty() { continue; }
                    named.insert(host.to_owned());
                    let m_info = dmap.get("machines").and_then(|m| m.get(host));
                    let m_drives = m_info.and_then(|m| m.get("drives")).and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
                    let mut disks: Vec<(String, Value)> = n["disks"].as_array().into_iter().flatten().filter_map(|dk| {
                        let mount = sv(dk, "mount");
                        if DRIVES_SKIP_PREFIXES.iter().any(|pref| mount.starts_with(pref)) { return None; }
                        let matched = m_drives.iter().find(|md| mount_matches(sv(md, "mount"), mount));
                        let ro = dk["ro"].as_bool().unwrap_or(false) || sv(dk, "opts").split(',').any(|o| o == "ro");
                        Some((mount.to_owned(), json!({
                            "mount": mount, "source": sv(dk, "source"), "fs_type": sv2(dk, "fs_type", "fstype"),
                            "used_pct": dk.get("used_pct").map_or(0, parse_drive_pct), "excluded": dk["excluded"].as_bool().unwrap_or(false),
                            "note": sv(dk, "note"), "ro": ro,
                            "drive_role": matched.map_or("", |md| sv(md, "role")), "fence": matched.map_or("", |md| sv(md, "fence")),
                        })))
                    }).collect();
                    disks.sort_by(|a, b| (a.0 != "/", &a.0).cmp(&(b.0 != "/", &b.0)));
                    let mut contents: Vec<Value> = Vec::new();
                    for md in m_drives {
                        for c in md["contents"].as_array().into_iter().flatten() {
                            let cls = sv(c, "class");
                            let chk = cleaners.get(&(host.to_owned(), cls.to_owned()));
                            contents.push(json!({
                                "mount": sv(md, "mount"), "class": cls, "gb": c.get("gb").cloned().unwrap_or(Value::Null),
                                "owner": sv(c, "owner"), "copy": sv(c, "copy"),
                                "cleaner": chk.and_then(|r| r.get("cleaner")).and_then(Value::as_str).unwrap_or_else(|| sv(c, "cleaner")),
                                "status": chk.and_then(|r| r.get("status")).and_then(Value::as_str).unwrap_or(""),
                            }));
                        }
                    }
                    let hw = home.as_deref().and_then(|h| read_hw_vitals_host(h, host));
                    boxes.push(json!({
                        "host": host, "drives": n["drives"], "drives_read": n["drives_read"], "drives_said": n["drives_said"],
                        "disks": disks.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
                        "gpu_cards": n.get("gpu_cards").cloned().unwrap_or_else(|| json!([])),
                        "card_booking": n.get("card_booking").cloned().unwrap_or(Value::Null),
                        "gpu": n.get("gpu").cloned().unwrap_or(Value::Null),
                        "hw": hw, "map_note": m_info.map_or("", |m| sv(m, "note")), "contents": contents,
                    }));
                }
                // Boxes only the vitals.devices TOML names: what it says they hold, until a pass reads them.
                for b in doc["declared"].as_array().into_iter().flatten() { boxes.push(json!({"host": sv(b, "host"), "drives_said": b["drives_said"], "disks": []})); }
                let (mut seen_unread, mut unread_fab) = (BTreeSet::new(), Vec::new());
                for host in doc["fab_nodes"].as_array().into_iter().flatten().map(|r| sv(r, "host")).filter(|h| !h.is_empty() && !named.contains(*h)) {
                    if seen_unread.insert(host.to_owned()) { unread_fab.push(Value::String(host.to_owned())); }
                }
                let clouds = if !cloud_drives.is_empty() { cloud_drives } else { doc["cloud_drives"].as_array().cloned().unwrap_or_default() };
                ready_doc("vitals", &cpath, bytes, json!({
                    "generated": generated, "age_s": age.map_or(Value::Null, |a| json!(a as i64)),
                    "stale": age.map_or(Value::Null, |a| Value::Bool(a > stale_after_s as f64)), "stale_after_s": stale_after_s,
                    "unread_fab": unread_fab, "devices_error": doc["devices_error"], "boxes": boxes,
                    "links": dmap.get("links").cloned().unwrap_or_else(|| json!([])),
                    "cloud_drives": clouds,
                }))
            }
            Err(ReadError::NotFound) => missing_doc("vitals", &cpath, NO_DISKS_READ),
            Err(e) => unknown_doc("vitals", &cpath, &e),
        }
    })
}

fn mount_matches(pattern: &str, mount: &str) -> bool {
    if pattern.is_empty() { return false; }
    if pattern == mount { return true; }
    if let Some(tail) = pattern.strip_prefix("*/") { return mount.ends_with(&format!("/{tail}")); }
    false
}

/// Bounded per-host SMART wear, NVMe thermal throttling, ATA/media errors, and ECC summary from ~/.local/state/hw-vitals/<host>.json.
fn read_hw_vitals_host(home: &Path, host: &str) -> Option<Value> {
    if host.is_empty() || !host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')) || host.contains("..") { return None; }
    let path = home.join(".local/state/hw-vitals").join(format!("{host}.json"));
    let (bytes, false) = fleetd_infra::fs::read_no_follow(&path, 262_144, false).ok()? else { return None };
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    let mut wear: Vec<Value> = doc["wear"].as_object().into_iter().flatten().map(|(_, v)| json!({
        "dev": sv(v, "dev"), "model": sv(v, "model"), "used": v.get("used").cloned().unwrap_or(Value::Null),
        "days": v.get("days").cloned().unwrap_or(Value::Null), "gb_day": v.get("gb_day").cloned().unwrap_or(Value::Null), "text": sv(v, "text"),
    })).collect();
    wear.sort_by(|a, b| sv(a, "dev").cmp(sv(b, "dev")));
    let mut errors: Vec<String> = Vec::new();
    for key in ["ata", "media"] {
        for (k, v) in doc[key].as_object().into_iter().flatten() {
            if v.as_u64().is_some_and(|n| n > 0) { errors.push(format!("{k}={v}")); }
        }
    }
    Some(json!({
        "wear": wear,
        "nvme_slowed": doc.pointer("/nvme_slowed/summary").and_then(Value::as_str).unwrap_or(""),
        "nvme_warned": doc.pointer("/nvme_slowed/warned").and_then(Value::as_str).unwrap_or(""),
        "ecc": doc.pointer("/ecc/summary").and_then(Value::as_str).unwrap_or(""),
        "journal": doc.pointer("/journal/text").and_then(Value::as_str).unwrap_or(""),
        "errors": errors,
    }))
}

/// Read drive-map.toml (sibling of vitals.devices setting, or in node_history_dir), drive-map-check report, and cloud drives.
fn read_drive_extras(store: &BackingStore, pack_vitals: &Path) -> (Value, BTreeMap<(String, String), Value>, Vec<Value>) {
    let mut candidates = Vec::new();
    if let Ok(Some((sdoc, _))) = opt_doc(store, &store.global_path("settings.json")) {
        if let Some(dev) = sdoc.get("vitals.devices").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            if let Some(parent) = Path::new(dev.trim()).parent() { candidates.push(parent.join("drive-map.toml")); }
        }
    }
    candidates.push(crate::node_history::dir(store.settings()).join("drive-map.toml"));
    let dmap = candidates.into_iter().find_map(|p| {
        let (bytes, false) = fleetd_infra::fs::read_no_follow(&p, 524_288, false).ok()? else { return None };
        Some(parse_drive_map_toml(&String::from_utf8_lossy(&bytes)))
    }).unwrap_or_else(|| json!({"machines": {}, "links": []}));

    let mut cleaners = BTreeMap::new();
    if let Some(home) = store.user_home() {
        let rpath = home.join(".local/state/drive-map-check/report.json");
        if let Ok((bytes, false)) = fleetd_infra::fs::read_no_follow(&rpath, 524_288, false) {
            if let Ok(rep) = serde_json::from_slice::<Value>(&bytes) {
                for r in rep["rows"].as_array().into_iter().flatten() {
                    let (host, cls) = (sv(r, "host"), sv(r, "class"));
                    if !host.is_empty() && !cls.is_empty() { cleaners.insert((host.to_owned(), cls.to_owned()), r.clone()); }
                }
            }
        }
    }
    let mut clouds = Vec::new();
    if let Ok((bytes, false)) = fleetd_infra::fs::read_no_follow(pack_vitals, 2 * 1024 * 1024, false) {
        if let Ok(pv) = serde_json::from_slice::<Value>(&bytes) {
            clouds = pv["cloud_drives"].as_array().cloned().unwrap_or_default();
        }
    }
    if clouds.is_empty() {
        let gpath = crate::node_history::dir(store.settings()).join("cloud-gdrive_.json");
        if let Ok((bytes, false)) = fleetd_infra::fs::read_no_follow(&gpath, 65_536, false) {
            if let Ok(g) = serde_json::from_slice::<Value>(&bytes) {
                if let Some(ab) = g.get("about").and_then(Value::as_object) {
                    clouds.push(json!({"remote": "gdrive:", "read": sv(&g, "read"), "total": ab.get("total"), "used": ab.get("used"), "free": ab.get("free")}));
                }
            }
        }
    }
    (dmap, cleaners, clouds)
}

/// Compact line-oriented parser for the `[[machine]]`, `[[machine.drive]]`, `[[machine.drive.contents]]`, and `[[link]]`
/// tables of drive-map.toml (avoids modifying Cargo.lock).
fn parse_drive_map_toml(src: &str) -> Value {
    fn unquote(raw: &str) -> Value {
        let s = raw.trim();
        if let Some(rest) = s.strip_prefix('"') {
            let (mut out, mut esc) = (String::new(), false);
            for ch in rest.chars() {
                if esc { out.push(ch); esc = false; }
                else if ch == '\\' { esc = true; }
                else if ch == '"' { return Value::String(out); }
                else { out.push(ch); }
            }
            return Value::String(out);
        }
        let body = s.split('#').next().unwrap_or("").trim();
        if let Ok(n) = body.parse::<i64>() { return json!(n); }
        if let Ok(f) = body.parse::<f64>() { return json!(f); }
        Value::String(body.to_owned())
    }
    let (mut machines, mut links) = (Map::new(), Vec::<Value>::new());
    let (mut cur_host, mut sec) = (String::new(), "");
    for raw in src.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        if line.starts_with('[') {
            sec = match line.split('#').next().unwrap_or("").trim() {
                "[[machine]]" => { cur_host.clear(); "machine" }
                "[[machine.drive]]" => {
                    if let Some(m) = machines.get_mut(&cur_host) { m["drives"].as_array_mut().map(|a| a.push(json!({"contents": []}))); }
                    "drive"
                }
                "[[machine.drive.contents]]" => {
                    if let Some(d) = machines.get_mut(&cur_host).and_then(|m| m["drives"].as_array_mut()).and_then(|a| a.last_mut()) {
                        d["contents"].as_array_mut().map(|a| a.push(json!({})));
                    }
                    "contents"
                }
                "[[link]]" => { links.push(json!({})); "link" }
                _ => "",
            };
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let (k, val) = (k.trim(), unquote(v));
        match sec {
            "machine" if k == "host" => {
                cur_host = val.as_str().unwrap_or("").to_owned();
                if !cur_host.is_empty() { machines.entry(cur_host.clone()).or_insert_with(|| json!({"drives": []})); }
            }
            "machine" if matches!(k, "label" | "note" | "agents") => {
                if let Some(m) = machines.get_mut(&cur_host) { m[k] = val; }
            }
            "drive" if matches!(k, "mount" | "device" | "role" | "fence") => {
                if let Some(d) = machines.get_mut(&cur_host).and_then(|m| m["drives"].as_array_mut()).and_then(|a| a.last_mut()) { d[k] = val; }
            }
            "contents" if matches!(k, "class" | "gb" | "owner" | "copy" | "cleaner" | "goes_to") => {
                if let Some(c) = machines.get_mut(&cur_host).and_then(|m| m["drives"].as_array_mut()).and_then(|a| a.last_mut()).and_then(|d| d["contents"].as_array_mut()).and_then(|a| a.last_mut()) { c[k] = val; }
            }
            "link" if matches!(k, "a" | "b" | "speed" | "role" | "measured") => {
                if let Some(l) = links.last_mut() { l[if k == "role" { "link_role" } else { k }] = val; }
            }
            _ => {}
        }
    }
    json!({"machines": machines, "links": links})
}

#[cfg(test)]
mod card_trial_tests {
    use super::*;

    #[test]
    fn a_card_s_trial_time_is_the_whole_of_its_holds() {
        let (midnight, now, h) = (1_000_000, 1_000_000 + 10 * 3600, 3600);
        let row = |at: i64, ended: i64, purpose: &str| json!({"node": "a", "ended_at": ended, "book": {"at": at, "purpose": purpose}});
        let reply = json!({
            "ended": [
                row(midnight - 2 * h, midnight + h, "cards=c1,c2 one"),
                row(midnight, midnight + h, "cards=c1 at the same time"),
                row(midnight, now, "cards=c1 coding: serving"),
                row(midnight, now, "cards=c1 the landing system's load test"),
                row(midnight, now, "cards=none two"),
                row(midnight - h, midnight, "cards=rtxc1 the same card by its long name, jobs on Genies own server"),
            ],
            "holds": [{"host": "a", "book": {"at": now - 2 * h, "purpose": "cards=c1 running"}}],
            "planned": [{"host": "a", "book": {"at": now + 2 * h, "purpose": "cards=c3 later"}}, {"host": "a", "book": {"at": now + h, "purpose": "cards=rtxc3 sooner, by the long name"}}],
        });
        let got = card_trials(&reply, now, midnight);
        let of = |card: &str| &got[&("a".to_owned(), card.to_owned())];
        assert_eq!(of("c1"), &CardTrial { today_s: 3 * h, week_s: 5 * h, next: None }); // rtxc1's hour lies inside the first hold
        assert_eq!(of("c2"), &CardTrial { today_s: h, week_s: 3 * h, next: None });
        assert_eq!(of("c3"), &CardTrial { today_s: 0, week_s: 0, next: Some(now + h) });
        assert_eq!(got.len(), 3);
    }
}
