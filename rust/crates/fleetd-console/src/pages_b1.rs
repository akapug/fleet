//! Dedicated HTML renderers for Batch 1 (17 console pages).
//!
//! Every renderer consumes the same `PageData` used by `?format=json`, escapes dynamic strings via
//! `render::escape_into`, reports unreadable sources as `UNKNOWN`, and draws owner write controls
//! only as links onto the owner door's origin (`door`), never as dead JS-less buttons.

use crate::{backing::PageData, decisions::free_text, pages_b2::{door_link, qenc, row_window}, registry::Page, render::esc};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

fn sv<'a>(v: &'a Value, k: &str) -> &'a str { v.get(k).and_then(Value::as_str).unwrap_or("") }
fn sv2<'a>(v: &'a Value, a: &str, b: &str) -> &'a str { let x = sv(v, a); if x.is_empty() { sv(v, b) } else { x } }
fn dash(s: &str) -> &str { if s.is_empty() { "--" } else { s } }
fn score_text(v: &Value) -> String {
    match v.get("score") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => "—".into(),
    }
}
fn qv<'a>(q: &'a Map<String, Value>, k: &str) -> &'a str { q.get(k).and_then(Value::as_str).unwrap_or("") }
fn bv(v: &Value, k: &str) -> bool { v.get(k).and_then(Value::as_bool) == Some(true) }
fn uv(v: &Value, k: &str) -> u64 { v.get(k).and_then(Value::as_u64).unwrap_or(0) }
fn ou(v: &Value, k: &str, def: &str) -> String { v.get(k).and_then(Value::as_u64).map_or_else(|| def.into(), |n| n.to_string()) }
fn fv(v: &Value, k: &str) -> f64 { v.get(k).and_then(Value::as_f64).unwrap_or(0.0) }
fn av<'a>(v: &'a Value, k: &str) -> &'a [Value] { v.get(k).and_then(Value::as_array).map_or(&[], Vec::as_slice) }
fn av_any<'a>(v: &'a Value, ks: &[&str]) -> &'a [Value] { ks.iter().find_map(|k| { let a = av(v, k); (!a.is_empty()).then_some(a) }).unwrap_or(&[]) }
fn fa<'a>(d: &'a PageData, k: &str) -> &'a [Value] { d.facts.get(k).and_then(Value::as_array).map_or(&[], Vec::as_slice) }
pub(crate) fn code(s: &str) -> String { format!("<code>{}</code>", esc(s)) }
pub(crate) fn code_path(s: &str) -> String {
    let e = esc(s);
    let mut out = String::with_capacity(e.len() + 8);
    for (i, part) in e.split('/').enumerate() {
        if i > 0 { out.push('/'); out.push_str("<wbr>"); }
        out.push_str(part);
    }
    format!("<code>{out}</code>")
}
fn pill(cls: &str, t: &str) -> String { format!(r#"<span class="pill {cls}">{}</span>"#, esc(t)) }
fn chip(on: bool, href: &str, lab: &str) -> String { format!(r#"<a class="pill{}" href="{}">{}</a>"#, if on { " ok" } else { "" }, esc(href), esc(lab)) }
pub(crate) fn tile(href: &str, lab: &str, big: &str, sub: &str, warn: bool) -> String { format!(r#"<a class="tile{}" href="{}" data-home-key="{}"><span class="lab">{}</span><span class="big">{}</span><span class="sub">{}</span></a>"#, if warn { " warn" } else { "" }, esc(href), esc(lab), esc(lab), esc(big), esc(sub)) }
fn mktr_a<T>(id: &str, heads: &[&str], xs: impl Iterator<Item = T>, f: impl Fn(T) -> (String, Vec<String>)) -> String {
    let ida = if id.is_empty() { String::new() } else { format!(r#" id="{}""#, esc(id)) };
    let body: String = xs.map(|x| { let (ra, cs) = f(x); format!("<tr{ra}>{}</tr>", cs.iter().map(|c| format!("<td>{c}</td>")).collect::<String>()) }).collect();
    // The .scroll box keeps a wide table.cols from pushing the page wide (gate-8): the table scrolls in its own
    // box instead of forcing the column past the viewport. A markup wrapper, not display:block on the table.
    format!(r#"<div class="scroll"><table class="cols"{ida}><thead><tr>{}</tr></thead><tbody>{body}</tbody></table></div>"#, heads.iter().map(|h| format!("<th>{}</th>", esc(h))).collect::<String>())
}
fn mktr<T>(id: &str, heads: &[&str], xs: impl Iterator<Item = T>, f: impl Fn(T) -> Vec<String>) -> String { mktr_a(id, heads, xs, |x| (String::new(), f(x))) }

fn num_text(v: &Value, k: &str) -> Option<String> {
    let f = v.get(k).and_then(Value::as_f64).filter(|f| f.is_finite())?;
    Some(if f == 0.0 { "0".to_string() } else { format!("{f}") })
}

/// the source implementation `cardText`: one card's readings as "98% busy · 66 C · 172 W · 0 rpm", or "no reading".
fn card_text(c: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(b) = num_text(c, "busy_pct") { parts.push(format!("{b}% busy")); }
    if let Some(t) = num_text(c, "temp_c") { parts.push(format!("{t} C")); }
    if let Some(w) = num_text(c, "power_w") { parts.push(format!("{w} W")); }
    if let Some(r) = c.get("fan_rpm").and_then(Value::as_f64).filter(|r| r.is_finite() && *r > 0.0) { parts.push(format!("{r} rpm")); }
    if parts.is_empty() { "no reading".to_string() } else { parts.join(" · ") }
}

/// the source implementation `procText`: the processes holding this card's render node.
fn proc_text(c: &Value) -> String {
    match c.get("procs") {
        Some(Value::Array(ps)) if ps.is_empty() => "no process seen (probe user only)".to_string(),
        Some(Value::Array(ps)) => format!("used by {}", ps.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")),
        _ => "process unread".to_string(),
    }
}

/// the source implementation `holdText`: the card booking's cards and holder.
fn hold_text(b: &Value) -> String {
    let cards = b.get("cards").and_then(Value::as_array).map(|cs| cs.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")).unwrap_or_default();
    let holder = b.get("holder").and_then(Value::as_str).unwrap_or("?");
    let left = b.get("left").and_then(Value::as_str).unwrap_or("");
    format!("{cards} held by {holder}{}", if left.is_empty() { String::new() } else { format!(" · {left} left") })
}

/// the source implementation `gpuFace`: the busiest card and its holder on the card face.
fn gpu_face(b: &Value) -> String {
    let busy = |c: &Value| c.get("busy_pct").and_then(Value::as_f64).filter(|f| f.is_finite()).unwrap_or(-1.0);
    let top = av(b, "gpu_cards").iter().max_by(|a, c| busy(a).total_cmp(&busy(c))).map(card_text).unwrap_or_default();
    let hold = b.get("card_booking").filter(|v| !v.is_null()).map(hold_text).unwrap_or_default();
    [top, hold].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
}

/// the source implementation detail rows: every card with its processes, and the card hold.
fn gpu_card_rows(b: &Value) -> String {
    let mut rows = String::new();
    for c in av(b, "gpu_cards") {
        let name = sv(c, "name");
        let slot = sv(c, "slot");
        let label = if slot.is_empty() { name.to_string() } else { format!("{name} ({slot})") };
        let mem = match (num_text(c, "mem_used_mb"), num_text(c, "mem_total_mb")) {
            (Some(u), Some(t)) => format!("{u}/{t} MB"),
            (Some(u), None) => format!("{u} MB"),
            _ => String::new(),
        };
        let detail = [label, card_text(c), mem, proc_text(c)].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
        rows.push_str(&format!(r#"<p class="sub">card: {}</p>"#, esc(&detail)));
    }
    if let Some(bk) = b.get("card_booking").filter(|v| !v.is_null()) {
        let purpose = sv(bk, "purpose");
        let detail = format!("{}{}", hold_text(bk), if purpose.is_empty() { String::new() } else { format!(" · {purpose}") });
        rows.push_str(&format!(r#"<p class="sub">card hold: {}</p>"#, esc(&detail)));
    }
    rows
}

pub(crate) fn draw(page: &Page, data: &PageData, query: &Map<String, Value>, write: bool, door: Option<&str>) -> Option<String> {
    if !matches!(page.key, "actuators" | "big-asks" | "burndown" | "capacity" | "configs" | "drives" | "experts" | "features" | "fire" | "landed" | "lanes" | "loop" | "models" | "morning-trend" | "nodes") { return None; }
    if data.state == "unknown" { return Some(format!(r#"<h1>{}</h1><p class="notice warn">UNKNOWN: {}</p>"#, esc(page.title), esc(data.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("source unreadable")))); }
    let d = data.facts.get("document").unwrap_or(&Value::Null);
    let said = if write { r#"<p id="said" class="said" role="status"></p>"# } else { "" };
    Some(match page.key {
        "actuators" => {
            let mut o = format!(r#"<h1>Actuators <small>the live switches and oversight envelopes</small></h1>{said}"#);
            if let Some(m) = d.get("toggles").and_then(Value::as_object) { o.push_str(&mktr_a("", &["Switch", "State", "Setting", ""], m.iter(), |(k, r)| { let (en, st) = (bv(r, "enabled"), if sv(r, "status") == "UNKNOWN" { "UNKNOWN" } else if bv(r, "enabled") { "Enabled" } else { "Off" }); let lbl = if k == "actuators" { "All actuators".to_owned() } else { k.replace('.', " / ") }; (format!(r#" data-actuator="{}""#, esc(k)), vec![esc(&lbl), esc(st), esc(sv(r, "key")), if write && st != "UNKNOWN" { format!(r#"<button type="button" data-toggle="{}">{}</button>"#, if en { "off" } else { "on" }, if en { "Turn off" } else { "Turn on" }) } else { String::new() }]) })); }
            if !av(d, "actuators").is_empty() { o.push_str(&format!("<h2>Registered actuator modes</h2>{}", mktr_a("", &["Actuator", "Class", "Mode", "Breaker"], av(d, "actuators").iter(), |r| { let (id, lv, ng) = (sv(r, "id"), sv(r, "level"), uv(r, "noun_gates")); let mode = if write { format!(r#"<select data-kind="level" name="level:{}" aria-label="{} oversight mode">{}</select><button type="button" data-toggle="mode" data-kind="level">Set mode</button>"#, esc(id), esc(id), av(r, "allowed_levels").iter().filter_map(Value::as_str).map(|l| format!(r#"<option value="{}"{}>{}</option>"#, esc(l), if l == lv { " selected" } else { "" }, esc(l))).collect::<String>()) } else { esc(lv) }; (format!(r#" data-actuator="{}""#, esc(id)), vec![format!("{}<br><small>{}</small>", esc(id), esc(sv(r, "setting_key"))), esc(sv(r, "reversibility_class")), mode, esc(&if bv(r, "breaker") { "tripped".into() } else if ng > 0 { format!("{ng} noun{} gated", if ng == 1 { "" } else { "s" }) } else { "clear".into() })]) }))); }
            if let Some(sp) = d.get("sampling").filter(|v| v.is_object()) {
                let rate = sp.get("rate_pct").map(ToString::to_string).unwrap_or_else(|| "UNKNOWN".into());
                o.push_str(&format!(r#"<h2>Sampling</h2><p>{}% of acts go to an independent reviewer. <span class="sub">{}, {}</span></p>"#, esc(&rate), esc(sv(sp, "key")), esc(sv(sp, "source"))));
                if write { o.push_str(&format!(r#"<div class="sampling"><label>Review %<input type="number" id="sample-rate" min="0" max="100" step="1" value="{}"> of acts</label> <label>Because <input id="sample-why" placeholder="why this rate"></label> <button type="button" data-actuators="rate">Set the rate</button></div>"#, esc(&rate))); }
                if !av(sp, "assignments").is_empty() { o.push_str(&mktr("", &["Receipt", "Reviewer", "Judged"], av(sp, "assignments").iter(), |r| vec![code(&sv(r, "receipt_id").chars().take(12).collect::<String>()), esc(if sv(r, "reviewer").is_empty() { "none independent" } else { sv(r, "reviewer") }), if bv(r, "judged") { "yes".into() } else { "not yet".into() }])); }
            }
            if let Some(dg) = d.get("digest") { o.push_str(&format!("<h2>Digest</h2><pre>{}</pre>", esc(&serde_json::to_string_pretty(dg).unwrap_or_default()))); }
            o
        }
        "big-asks" => {
            let items = av_any(d, &["asks", "items", "rows"]);
            let body = if items.is_empty() { format!("<pre>{}</pre>", esc(&serde_json::to_string_pretty(d).unwrap_or_default())) } else { mktr("", &["ID", "Ask", "Status", "Owner", "Detail"], items.iter(), |r| { let st = sv2(r, "status", "state"); vec![code(sv(r, "id")), esc(sv2(r, "title", "ask")), pill(if st == "done" { "ok" } else { "warn" }, st), esc(sv(r, "owner")), esc(sv2(r, "why", "measured"))] }) };
            format!(r#"<h1>Big asks <small>{} tracked</small></h1>{body}"#, items.len())
        }
        "burndown" => {
            let (hours, open) = (uv(d, "hours"), uv(d, "open_now"));
            if sv(d, "state") == "empty" { format!(r#"<h1>Burndown <small>last {hours} hours</small></h1><p class="sub">No native task transition is on the record yet.</p>"#) } else {
                let ser = av_any(d, &["series", "points"]);
                let mx = ser.iter().map(|p| uv(p, "open")).max().unwrap_or(1).max(1) as f64;
                let pts = ser.iter().enumerate().map(|(i, p)| format!("{:.1},{:.1}", if ser.len() <= 1 { 160.0 } else { 10.0 + i as f64 * 300.0 / (ser.len() - 1) as f64 }, 70.0 - uv(p, "open") as f64 / mx * 60.0)).collect::<Vec<_>>().join(" ");
                let svg = if pts.is_empty() { String::new() } else { format!(r##"<svg viewBox="0 0 320 80" width="320" height="80"><polyline fill="none" stroke="#146654" stroke-width="2" points="{pts}"/></svg>"##) };
                format!(r#"<h1>Burndown <small>{open} open native rows now, over the last {hours} hours</small></h1><div class="tiles">{}{}{}</div>{svg}<p class="sub">{}</p>"#, tile("#", "Open now", &open.to_string(), "open", false), tile("#", "Opened", &uv(d, "opened").to_string(), "window", false), tile("#", "Closed", &uv(d, "closed").to_string(), "window", false), esc(sv(d, "caption")))
            }
        }
        "capacity" => {
            let (mut groups, sel) = (BTreeMap::<&str, Vec<&Value>>::new(), qv(query, "project"));
            for r in fa(data, "records") { let p = sv(r, "project"); groups.entry(if p.is_empty() { "unassigned" } else { p }).or_default().push(r); }
            let (mut chips, mut body) = (chip(sel.is_empty(), "?", "all"), String::new());
            for (p, seats) in &groups {
                chips.push_str(&chip(sel == *p, &format!("?project={}", qenc(p)), &format!("{p} {}", seats.len())));
                if !sel.is_empty() && sel != *p { continue; }
                let cnt: Vec<u64> = seats.iter().filter_map(|r| r.get("running").and_then(Value::as_u64)).collect();
                let said = if cnt.is_empty() { "subagents running unread".into() } else if cnt.len() == seats.len() { format!("{} subagents running", cnt.iter().sum::<u64>()) } else { format!("{} subagents running measured", cnt.iter().sum::<u64>()) };
                let unread = |r: &Value, why: &str| format!(r#"UNKNOWN<p class="sub">{}</p>"#, esc(if sv(r, why).is_empty() { "not read" } else { sv(r, why) }));
                let num = |r: &Value, k: &str, why: &str| r.get(k).and_then(Value::as_u64).map_or_else(|| unread(r, why), |n| n.to_string());
                body.push_str(&format!("<h2>{} <small>{} seats, {}</small></h2>{}", esc(p), seats.len(), esc(&said), mktr("", &["Seat", "State", "Running", "Cap", "Room", "Family", ""], seats.iter(), |r| {
                    let st = sv(r, "seat");
                    let state = if sv(r, "state").is_empty() { unread(r, "state_why") } else { esc(sv(r, "state")) };
                    let cap = match r.get("cap").and_then(Value::as_u64) { Some(n) => n.to_string(), None if !sv(r, "cap_why").is_empty() => unread(r, "cap_why"), None => "uncapped".into() };
                    vec![esc(st), state, num(r, "running", "running_why"), format!("{cap}<p class=\"sub\">{}</p>", esc(sv(r, "cap_source"))), num(r, "room", "room_why"),
                        esc(r["family"].as_str().unwrap_or(fleetd_seats::seatwords::UNKNOWN_WORD)), door_link(door.filter(|_| !st.is_empty()), &format!("?cap={}", qenc(st)), "Change")]
                })));
            }
            format!(r#"<h1>Capacity <small>each project's seats</small></h1><div class="chips">{chips}</div>{body}<p class="sub">Each row is duty 10's <code>fleet capacity board --json --all</code>: state is the seat's verdict, running its free-slots memo, cap what the spawn door applies and the layer that set it, room the measured ceiling less what runs (AVAILABLE).</p>"#)
        }
        "configs" => {
            let (skills, bad, f) = (av(d, "skills"), av(d, "bad"), qv(query, "skills"));
            let is_flg = |r: &&Value| bv(r, "shadowed") || bv(r, "diverged") || r.get("has_manifest").and_then(Value::as_bool) == Some(false);
            let (off, flg) = (skills.iter().filter(|r| bv(r, "disabled")).count(), skills.iter().filter(is_flg).count());
            let stbl = mktr("", &["Skill", "State", "Home", "Change"], skills.iter().filter(|r| match f { "off" => bv(r, "disabled"), "flagged" => is_flg(r), _ => true }), |r| { let (dis, p) = (bv(r, "disabled"), sv(r, "path")); vec![esc(sv(r, "name")), pill(if dis { "warn" } else { "ok" }, if dis { "off" } else { "on" }), code(sv(r, "home")), if door.is_some() && !p.is_empty() { door_link(door, &format!("forms?skill={}", qenc(p)), if dis { "Turn on" } else { "Turn off" }) } else { "read only".into() }] });
            let bhtml = if bad.is_empty() { String::new() } else { format!("<h2>Broken links</h2><ul>{}</ul>", bad.iter().map(|b| format!("<li>{}: {}</li>", code(sv(b, "path")), esc(sv(b, "why")))).collect::<String>()) };
            let fhtml: String = d.get("files").map(|fl| av(fl, "homes").iter().map(|h| format!("<details><summary>{} <small>{}</small></summary>{}</details>", code(sv(h, "home")), esc(sv(h, "harness")), mktr("", &["File", "Kind", "Open"], av(h, "files").iter(), |x| { let p = sv(x, "path"); vec![code(sv(x, "rel")), esc(sv(x, "kind")), if door.is_some() && !p.is_empty() { door_link(door, &format!("forms?config={}", qenc(p)), "Edit") } else { "Read".into() }] }))).collect()).unwrap_or_default();
            format!(r#"<h1>Configs <small>skills and config files</small></h1><div class="tiles">{}{}{}</div>{stbl}{bhtml}{fhtml}"#, tile("/configs", "Skills", &(skills.len() - off).to_string(), "enabled", false), tile("/configs?skills=off", "Turned off", &off.to_string(), "disabled", off > 0), tile("/configs?skills=flagged", "Flagged", &(flg + bad.len()).to_string(), "issues", flg + bad.len() > 0))
        }
        "drives" => {
            let (boxes, uf) = (av(d, "boxes"), av(d, "unread_fab").iter().filter_map(Value::as_str).collect::<Vec<_>>());
            let stale = if bv(d, "stale") { format!(r#"<p class="notice warn">STALE: older than {}s.</p>"#, uv(d, "stale_after_s")) } else { String::new() };
            let unread = if uf.is_empty() { String::new() } else { format!(r#"<p class="notice warn">Named by fab nodes with no vitals row: {}.</p>"#, esc(&uf.join(", "))) };
            let cards: String = boxes.iter().map(|b| {
                let disks = mktr("", &["Mount", "FS", "Used", "Note"], av(b, "disks").iter(), |dk| {
                    let pct = uv(dk, "used_pct");
                    let note = sv(dk, "note");
                    let note_html = if note.is_empty() { String::new() } else { format!(r#"<p class="sub">{}</p>"#, free_text(note)) };
                    vec![code_path(sv(dk, "mount")), code(sv(dk, "fs_type")), if bv(dk, "excluded") { pill("warn", "NOT MEASURED") } else { pill(if pct >= 90 { "bad" } else if pct >= 80 { "warn" } else { "ok" }, &format!("{pct}%")) }, note_html]
                });
                let gpu_face = gpu_face(b);
                let gpu_line = if gpu_face.is_empty() { String::new() } else { format!(r#"<p class="sub">{}</p>"#, esc(&gpu_face)) };
                let card_rows = gpu_card_rows(b);
                format!(r#"<div class="node"><h3><code>{}</code></h3>{disks}{gpu_line}{card_rows}</div>"#, esc(sv(b, "host")))
            }).collect();
            format!(r#"<h1>Drives <small>{} boxes, published {}</small></h1>{stale}{unread}<div class="nodes">{cards}</div>"#, boxes.len(), esc(sv(d, "generated")))
        }
        "experts" => {
            let ((qq, qf), cols) = ((qv(query, "q"), qv(query, "files")), &["Expert", "State", "Family", "Built at", "Last used", "Drift", "Act on it"]);
            let (ql, fl) = (qq.to_ascii_lowercase(), qf.to_ascii_lowercase());
            let (lib, older): (Vec<&Value>, Vec<&Value>) = fa(data, "records").iter().filter(|r| { let h = format!("{} {} {} {}", sv(r, "topic"), sv(r, "seat"), sv(r, "domain"), av(r, "files").iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")).to_ascii_lowercase(); (ql.is_empty() || h.contains(&ql)) && (fl.is_empty() || h.contains(&fl)) }).partition(|r| r.get("library").and_then(Value::as_bool).unwrap_or_else(|| !sv(r, "topic").is_empty()));
            let ebtn = |act: &str, top: &str, lab: &str, verb: &str, conf: &str| format!(r#"<button type="button" class="pill" data-expert-action="{}" data-expert-topic="{}" data-agent-action="expert.{}" data-agent-verb="{}" data-agent-confirm="{}">{}</button>"#, esc(act), esc(top), esc(act), esc(verb), esc(conf), esc(lab));
            let rfn = |r: &Value| {
                let (t, st, is_lib) = (sv(r, "topic"), sv(r, "state"), r.get("library").and_then(Value::as_bool).unwrap_or_else(|| !sv(r, "topic").is_empty()));
                let is_cur = r.get("current").and_then(Value::as_bool) != Some(false);
                let ctrls = if !write { String::new() } else if !is_cur { r#"<span class="sub">a newer row answers this topic</span>"#.into() } else {
                    let mut c = format!(r#"<span class="expert-ask"><input name="question" aria-label="Question for the {} expert" placeholder="Ask a question">{}</span> {}"#, esc(t), ebtn("ask", t, "Ask", &format!("fleet expert ask {t} QUESTION"), &format!("Ask the {t} expert this question in a fork.")), ebtn("open", t, "Open", &format!("fleet expert open {t}"), &format!("Open the {t} expert and mark it warm.")));
                    if st == "warm" { c.push(' '); c.push_str(&ebtn("expire", t, "Expire now", &format!("fleet expert expire --topic {t} --apply"), &format!("Archive the {t} expert now."))); }
                    if is_lib { c.push(' '); c.push_str(&ebtn("rebuild", t, "Rebuild from recipe", &format!("fleet expert rebuild {t}"), &format!("Rebuild the {t} expert from its recipe."))); }
                    c
                };
                (format!(r#" data-expert="{}""#, esc(sv2(r, "sid", "topic"))), vec![format!("{}<p class=\"sub\">{} {}</p>", esc(t), esc(sv(r, "seat")), esc(sv(r, "domain"))), esc(st), esc(sv(r, "family")), esc(sv(r, "built_at")), esc(sv(r, "last_used")), esc(&ou(r, "drift", "UNKNOWN")), ctrls])
            };
            let sw = if write { format!("<p>{}</p>", ebtn("expire-idle", "", "Archive every idle expert now", "fleet expert expire --apply", "Archive every warm expert already past its idle time now.")) } else { String::new() };
            let (shown_lib, lib_nav) = row_window(&lib, query, "lib_page", "/experts", 25);
            let (shown_older, older_nav) = row_window(&older, query, "page", "/experts", 20);
            let oh = if older.is_empty() { String::new() } else { format!("<h2>Older session experts</h2>{older_nav}{}", mktr_a("", cols, shown_older.iter().copied(), rfn)) };
            format!(r#"<h1>Experts <small>{} in library, {} older</small></h1><form class="find"><input name="q" value="{}"><input name="files" value="{}"><button type="submit" class="pill">Find</button></form>{said}{sw}<h2>Library</h2>{lib_nav}{}{oh}"#, lib.len(), older.len(), esc(qq), esc(qf), mktr_a("", cols, shown_lib.iter().copied(), rfn))
        }
        "features" => {
            if let Some(pieces) = data.facts.get("pieces").and_then(Value::as_array) {
                let (flt, mut total, mut cnts, mut by_k) = (
                    qv(query, "status"),
                    0usize,
                    BTreeMap::<&str, usize>::new(),
                    BTreeMap::<&str, Vec<(&str, &str, String)>>::new(),
                );
                for p in pieces {
                    let name = sv(p, "name");
                    let kind = match sv(p, "kind") { "" => "Other", "foundation" => "Foundation", "plug-in" => "Plug-in", other => other };
                    let st = sv(p, "status");
                    let doc = sv(p, "doc");
                    let verbs: Vec<&str> = av(p, "routes").iter().filter_map(Value::as_str).collect();
                    let detail = if verbs.is_empty() {
                        doc.to_owned()
                    } else if doc.is_empty() {
                        verbs.join(", ")
                    } else {
                        format!("{doc} ({})", verbs.join(", "))
                    };
                    let clipped = if detail.chars().count() <= 280 {
                        detail
                    } else {
                        format!("{} ...", detail.chars().take(280).collect::<String>().trim_end())
                    };
                    total += 1;
                    *cnts.entry(st).or_default() += 1;
                    if flt.is_empty() || st.eq_ignore_ascii_case(flt) {
                        by_k.entry(kind).or_default().push((name, st, clipped));
                    }
                }
                let tiles: String = cnts
                    .iter()
                    .map(|(st, n)| tile(&format!("?status={}", qenc(st)), st, &n.to_string(), "features", *st != "shipped"))
                    .collect();
                let secs: String = by_k
                    .iter()
                    .map(|(k, rs)| {
                        format!(
                            "<details open><summary>{} <small>{}</small></summary>{}</details>",
                            esc(k),
                            rs.len(),
                            mktr("", &["Piece", "Status", "Description"], rs.iter(), |r| {
                                vec![code(r.0), pill(if r.1 == "shipped" { "ok" } else { "warn" }, r.1), esc(&r.2)]
                            })
                        )
                    })
                    .collect();
                return Some(format!(r#"<h1>Features <small>{total} shipped pieces</small></h1><div class="tiles">{tiles}</div>{secs}"#));
            }
            // Legacy fixture FEATURES.md table renderer: only `| Feature | Status | ... | Missing |` tables.
            let text = data.facts.get("text").and_then(Value::as_str).unwrap_or("");
            let has_features_h2 = text.lines().any(|l| l.trim() == "## Features");
            let (mut in_features, mut in_table, mut sec) = (!has_features_h2, false, "Overview");
            let (flt, mut total, mut cnts, mut by_s) = (qv(query, "status"), 0usize, BTreeMap::<&str, usize>::new(), BTreeMap::<&str, Vec<(&str, &str, String)>>::new());
            for line in text.lines().map(str::trim) {
                if let Some(h) = line.strip_prefix("## ") {
                    if has_features_h2 { in_features = h.trim() == "Features"; } else { sec = h.trim(); }
                    in_table = false;
                    continue;
                }
                if let Some(h) = line.strip_prefix("#### ").or_else(|| line.strip_prefix("### ")) {
                    sec = h.trim();
                    in_table = false;
                    continue;
                }
                if !in_features || !line.starts_with('|') { in_table = false; continue; }
                let c: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
                if c.len() >= 2 && c[0].eq_ignore_ascii_case("feature") && c[1].eq_ignore_ascii_case("status") {
                    in_table = true;
                    continue;
                }
                if !in_table || c.len() < 3 || c[0].chars().all(|x| matches!(x, '-' | ':' | ' ')) { continue; }
                let raw_miss = c.last().copied().unwrap_or("");
                let miss = if raw_miss.chars().count() <= 280 { raw_miss.to_owned() } else { format!("{} ...", raw_miss.chars().take(280).collect::<String>().trim_end()) };
                total += 1;
                *cnts.entry(c[1]).or_default() += 1;
                if flt.is_empty() || c[1].eq_ignore_ascii_case(flt) { by_s.entry(sec).or_default().push((c[0], c[1], miss)); }
            }
            let tiles: String = cnts.iter().map(|(st, n)| tile(&format!("?status={}", qenc(st)), st, &n.to_string(), "features", !matches!(*st, "BUILT" | "live" | "full"))).collect();
            let secs: String = by_s.iter().map(|(s, rs)| format!("<details{}><summary>{} <small>{}</small></summary>{}</details>", if flt.is_empty() { "" } else { " open" }, esc(s), rs.len(), mktr("", &["Feature", "Status", "Still missing"], rs.iter(), |r| vec![esc(r.0), pill(if matches!(r.1, "BUILT" | "live" | "full") { "ok" } else { "warn" }, r.1), esc(&r.2)]))).collect();
            format!(r#"<h1>Features <small>{total} rows of FEATURES.md</small></h1><div class="tiles">{tiles}</div>{secs}"#)
        }
        "fire" => {
            let rows = av_any(d, &["rows", "trajectories"]);
            let is_live = |r: &&Value| !matches!(sv(r, "state"), "done" | "failed" | "declined");
            let mut ordered: Vec<&Value> = rows.iter().rev().filter(is_live).collect();
            let live_n = ordered.len();
            ordered.extend(rows.iter().rev().filter(|r| !is_live(r)));
            let (shown, nav) = row_window(&ordered, query, "page", "/fire", 60);
            let procs: String = av(d, "alive").iter().filter_map(Value::as_str).map(|a| format!("<li>{}</li>", crate::decisions::free_text(a))).collect();
            let stops: String = av(d, "stops").iter().map(|x| format!("<li>{}: {} {} by {}, {}</li>", crate::decisions::free_text(sv(x, "id")), crate::decisions::free_text(sv(x, "scope")), crate::decisions::free_text(sv(x, "target")), crate::decisions::free_text(sv(x, "by")), crate::decisions::free_text(sv(x, "why")))).collect();
            format!(r#"<h1>Fire <small>{} trajectories in {}, {live_n} not finished</small></h1><h2>Processes</h2><ul>{}</ul><h2>Stops in force</h2><ul>{}</ul>{nav}{}"#, rows.len(), esc(sv(d, "home")), if procs.is_empty() { "<li>none</li>" } else { &procs }, if stops.is_empty() { "<li>none</li>" } else { &stops }, mktr("", &["Trajectory", "Details", "Read / stop"], shown.iter().copied(), |r| { let id = sv(r, "id"); vec![code(id), esc(sv2(r, "line", "state")), format!("{}<br>{}", code(&format!("fleet fire why {id}")), code(&format!("fleet fire stop {id}")))] }))
        }
        "landed" => {
            let (rows, sel, mut projs) = (fa(data, "rows"), qv(query, "project"), BTreeMap::<&str, usize>::new());
            for r in rows { let p = sv2(r, "project", "repo"); if !p.is_empty() { *projs.entry(p).or_default() += 1; } }
            let mut chips = chip(sel.is_empty(), "/landed", &format!("every project {}", rows.len()));
            for (p, n) in &projs { chips.push_str(&chip(sel == *p, &format!("?project={}", qenc(p)), &format!("{p} {n}"))); }
            let filtered: Vec<&Value> = rows.iter().rev().filter(|r| sel.is_empty() || sv(r, "project") == sel || sv(r, "repo") == sel).collect();
            let (shown, nav) = row_window(&filtered, query, "page", "/landed", 60);
            format!(r#"<h1>Landed <small>{} lands</small></h1><div class="chips">{chips}</div>{nav}{}"#, rows.len(), mktr("lands", &["When", "Land", "Lane", "By", "Notary", "Trunk"], shown.iter().copied(), |r| vec![esc(sv(r, "ts")), format!("{}<p class=\"sub\">{}</p>", code(&sv(r, "sha").chars().take(12).collect::<String>()), esc(sv2(r, "project", "repo"))), esc(sv(r, "lane")), esc(sv2(r, "author", "by")), esc(if sv(r, "notary").is_empty() { "UNKNOWN" } else { sv(r, "notary") }), r.get("trunk_red").and_then(Value::as_u64).map_or_else(String::new, |n| format!("{n} red"))]))
        }
        "lanes" => {
            let (projs, sel, held) = (av(d, "projects"), qv(query, "project"), qv(query, "held") == "1");
            if sel.is_empty() {
                let (shown, nav) = row_window(projs, query, "page", "/lanes", 100);
                format!(r#"<h1>Lanes <small>open a project to read its lanes</small></h1>{nav}{}"#, mktr("index", &["Project", "Worktrees", "Lanes"], shown.iter(), |p| {
                    let (nm, wt, wt_why, lanes, lanes_why) = (sv(p, "project"), p.get("worktrees").and_then(Value::as_u64), p.get("worktrees_why").and_then(Value::as_str), p.get("lanes"), p.get("lanes_why").and_then(Value::as_str));
                    let wt_cell = wt.map_or_else(|| wt_why.map_or_else(|| "UNKNOWN".into(), |w| format!("UNKNOWN ({})", esc(w))), |n| format!("{n} worktree{}", if n == 1 { "" } else { "s" }));
                    let lanes_cell = match lanes.and_then(Value::as_array) {
                        Some(l) => {
                            let held_n = l.iter().filter(|x| bv(x, "held")).count();
                            if held_n > 0 { format!("{held_n} held of {} lanes", l.len()) } else { format!("{} lanes", l.len()) }
                        }
                        None => lanes_why.map_or_else(|| "not read".into(), |w| format!("not read ({})", esc(w))),
                    };
                    vec![format!(r#"<a href="?project={}"><b>{}</b></a>"#, esc(&qenc(nm)), esc(nm)), wt_cell, lanes_cell]
                }))
            } else {
                let rows_for = projs.iter().find(|p| sv(p, "project") == sel);
                let read = rows_for.and_then(|p| p.get("lanes")).and_then(Value::as_array);
                let why = rows_for.and_then(|p| p.get("lanes_why")).and_then(Value::as_str);
                let owned: Vec<Value> = read.cloned().unwrap_or_default();
                let lanes: Vec<&Value> = owned.iter().filter(|l| !held || bv(l, "held")).collect();
                let (shown, nav) = row_window(&lanes, query, "page", "/lanes", 100);
                let body = match read {
                    Some(_) => mktr("lanes", &["Lane", "Holder", "State", "Footprint"], shown.iter().copied(), |l| vec![esc(sv(l, "lane")), esc(sv(l, "holder")), esc(sv(l, "state")), esc(sv(l, "footprint"))]),
                    None => match why {
                        Some(w) => format!(r#"<p class="notice">Its lanes were not read: {}.</p>"#, esc(w)),
                        None => "<p class=\"notice\">Its lanes were not read: the page reads them one project at a time, and nothing has read this project's lanes yet.</p>".to_string(),
                    },
                };
                format!(r#"<h1>Lanes <small>{}</small></h1>{nav}{}"#, esc(sel), body)
            }
        }
        "loop" => {
            let seat = if !qv(query, "seat").is_empty() { qv(query, "seat") } else { sv(d, "seat") };
            let chips: String = av(d, "seats").iter().map(|x| { let s = sv(x, "seat"); chip(s == seat, &format!("/loop?seat={}", qenc(s)), s) }).collect();
            let body = match d.get("views").and_then(|m| m.get(seat)).or_else(|| d.get("view")) {
                Some(v) if sv(v, "state") == "observed" => format!(r#"<p class="sub">Session {}, transcript {} ({} bytes)</p><div class="tiles">{}{}{}{}{}</div><p class="sub">{}</p>"#, code(sv(v, "session")), code(sv(v, "transcript")), uv(v, "bytes"), tile("#", "Requests", &uv(v, "requests").to_string(), "measured", false), tile("#", "Compactions", &uv(v, "compactions").to_string(), "measured", false), tile("#", "Context now", &uv(v, "ctx_now").to_string(), "tokens", false), tile("#", "Median floor", &uv(v, "floor_median").to_string(), "tokens", false), tile("#", "Window", &uv(v, "window_estimate").to_string(), "estimate", false), esc(sv(v, "injected"))),
                Some(v) => format!(r#"<p class="notice">{}</p>"#, esc(sv(v, "why"))),
                None => r#"<p class="sub">Pick a seat.</p>"#.into(),
            };
            format!(r#"<h1>Loop <small>one seat's context loop</small></h1><div class="chips">{chips}</div>{body}"#)
        }
        "models" => {
            let (roles, assigns, props, camps, tree) = (av(d, "roles"), d.get("assignments").and_then(Value::as_object), av(d, "proposals"), d.get("evals").map_or(&[][..], |e| av(e, "campaigns")), av(d, "review_tree"));
            let rlist: Vec<&str> = roles.iter().filter_map(Value::as_str).collect();
            let rcsv = rlist.join(",");
            let opts = |cur: &str, blank: &str| format!(r#"<option value="">{}</option>{}"#, esc(blank), rlist.iter().map(|r| format!(r#"<option value="{}"{}>{}</option>"#, esc(r), if *r == cur { " selected" } else { "" }, esc(r))).collect::<String>());
            let ltbl = assigns.map(|m| mktr_a("lifecycle", &["Model", "Role", "Change"], m.iter(), |(modl, rv)| {
                let rs = rv.as_str().unwrap_or("");
                let act = if write {
                    let undo = if rs == "dropped" { r#"<button type="button" data-models="trial">Undo</button>"# } else { r#"<button type="button" data-models="drop" title="disqualify it: its role becomes dropped">Disqualify</button>"# };
                    format!(r#"<select data-role-for="{}" name="role:{}">{}</select><input data-why-for="{}" name="why:{}" placeholder="Why (kept with it)" size="14"><button type="button" data-models="set">Save role</button> {undo} {}"#, esc(modl), esc(modl), opts(rs, "—"), esc(modl), esc(modl), door_link(door, &format!("?model={}&roles={}", qenc(modl), qenc(&rcsv)), "change"))
                } else { String::new() };
                (format!(r#" data-model="{}""#, esc(modl)), vec![esc(modl), esc(rs), act])
            })).unwrap_or_default();
            let newm = if write { format!(r#"<div class="mwrite"><input id="model-name" name="model-name" placeholder="a model's name"><select id="model-role" name="model-role">{}</select><input id="model-why" name="model-why" placeholder="Why (kept with it)"><button type="button" data-models="set">Create it</button></div>"#, opts("", "Pick a role")) } else { String::new() };
            let twords: Vec<&str> = tree.iter().filter_map(Value::as_str).collect();
            let tcsv = twords.join(", ");
            let th = format!(r#"<h2 id="review-tree">Review fallback</h2><p>{}{}</p>{}"#, if twords.is_empty() { "no tree is set".into() } else { esc(&twords.join(" -> ")) }, if write { format!(" {}", door_link(door, &format!("?tree={}", qenc(&twords.join(","))), "change")) } else { String::new() }, if write { format!(r#"<div class="mwrite"><label>Order <input id="tree-words" name="tree-words" value="{}" size="46"></label><label>Why <input id="tree-why" name="tree-why" placeholder="Why (kept with it)" size="22"></label><button type="button" data-models="tree-set">Save the order</button></div><div class="mwrite"><label>One rung <input id="tree-word" name="tree-word" placeholder="e.g. fresh"></label><button type="button" data-models="tree-add">Add it</button><button type="button" data-models="tree-rm" title="disqualify a rung from the fallback">Take it out</button></div>"#, esc(&tcsv)) } else { String::new() });
            let ph = if props.is_empty() { String::new() } else { format!("<h2>Proposals</h2>{}", mktr("proposals", &["ID", "Model", "Transition", "Why", ""], props.iter().enumerate(), |(i, p)| vec![code(sv(p, "id")), esc(sv(p, "model")), format!("{} -> {}", esc(sv(p, "from")), esc(sv(p, "to"))), esc(sv(p, "why")), door_link(door, &format!("?proposal={i}"), "Answer")])) };
            let ch = if camps.is_empty() { String::new() } else { format!("<h2>Eval campaigns</h2>{}", mktr("board", &["Campaign", "Model", "Score", "Status"], camps.iter(), |c| vec![esc(sv(c, "name")), esc(sv(c, "model")), esc(&score_text(c)), esc(sv(c, "status"))])) };
            format!(r#"<h1>Models <small>lifecycle, proposals and evals</small></h1>{said}<div class="tiles">{}{}{}</div>{ltbl}{newm}{th}{ph}{ch}"#, tile("#lifecycle", "Assigned", &assigns.map_or(0, Map::len).to_string(), "models", false), tile("#proposals", "Proposals", &props.len().to_string(), "waiting", !props.is_empty()), tile("#board", "Campaigns", &camps.len().to_string(), "evals", false))
        }
        "morning-trend" => {
            let rows = fa(data, "rows");
            if rows.is_empty() { return Some(r#"<h1>Morning trend</h1><p class="sub">No morning trend rows on file yet.</p>"#.into()); }
            let ((mut sat, mut mix, mut fru), mut wks, mut causes) = ((0usize, 0usize, 0usize), BTreeMap::<&str, (usize, usize, usize)>::new(), BTreeMap::<&str, usize>::new());
            for r in rows {
                let w = wks.entry(sv2(r, "week", "label")).or_default();
                match sv(r, "class") { "satisfied" => { sat += 1; w.0 += 1; } "mixed" => { mix += 1; w.1 += 1; } "frustrated" => { fru += 1; w.2 += 1; } _ => {} }
                if !sv(r, "cause").is_empty() { *causes.entry(sv(r, "cause")).or_default() += 1; }
            }
            let bars: String = wks.values().enumerate().map(|(i, (s, m, f))| { let (x, t) = (10 + i * 28, (*s + *m + *f).max(1) as f64); let (sh, mh, fh) = ((*s as f64 / t * 60.0) as usize, (*m as f64 / t * 60.0) as usize, (*f as f64 / t * 60.0) as usize); format!(r##"<rect x="{x}" y="{}" width="20" height="{sh}" fill="#146654"/><rect x="{x}" y="{}" width="20" height="{mh}" fill="#d99a26"/><rect x="{x}" y="{}" width="20" height="{fh}" fill="#c0392b"/>"##, 70usize.saturating_sub(sh), 70usize.saturating_sub(sh + mh), 70usize.saturating_sub(sh + mh + fh)) }).collect();
            let chtml = if causes.is_empty() { String::new() } else { format!(r#"<h2>Top frustration causes</h2><div class="chips">{}</div>"#, causes.iter().map(|(c, n)| format!(r#"<span class="pill">{} <b>{n}</b></span>"#, esc(c))).collect::<String>()) };
            format!(r#"<h1>Morning trend <small>{} mornings across {} weeks</small></h1><div class="tiles">{}{}{}{}</div><h2>Weekly satisfaction</h2><svg viewBox="0 0 320 80" width="320" height="80">{bars}</svg>{chtml}<h2>Recent mornings</h2>{}"#, rows.len(), wks.len(), tile("#", "Mornings", &rows.len().to_string(), "logged", false), tile("#", "Satisfied", &sat.to_string(), "mornings", false), tile("#", "Mixed", &mix.to_string(), "mornings", false), tile("#", "Frustrated", &fru.to_string(), "mornings", fru > 0), mktr("", &["Date", "Week", "Class", "Cause", "Note"], rows.iter().rev(), |r| vec![esc(dash(sv(r, "date"))), esc(sv2(r, "week", "label")), pill(if sv(r, "class") == "satisfied" { "ok" } else { "warn" }, sv(r, "class")), esc(dash(sv(r, "cause"))), esc(dash(sv(r, "note")))]))
        }
        "nodes" => {
            let (nodes, queued) = (av(d, "nodes"), av(d, "queued"));
            let cards: String = nodes.iter().map(|n| {
                let (st, bc, fc) = (sv(n, "state"), fv(n, "budget_cores"), n.get("free").map_or(0.0, |x| fv(x, "cores")));
                // budget_cores null means the snapshot's physical free exceeded the fleet claim, so there is no budget to
                // pair it with (fleetd-console estate_readers read_nodes); show the free count without a false "of N" fraction.
                let cores = if st == "UP" && bc > 0.0 && bc.is_finite() && fc.is_finite() { format!(r#"<div class="big">{fc}<small> of {bc} cores free</small></div><div class="meter"><i style="width:{}%"></i></div>"#, ((100.0 * (bc - fc) / bc).round() as i64).clamp(0, 100)) } else if st == "UP" && fc.is_finite() && fc > 0.0 { format!(r#"<div class="big">{fc}<small> cores free</small></div>"#) } else { r#"<div class="big">-<small> no cores to offer</small></div>"#.into() };
                let note = if !sv(n, "probe_error").is_empty() { sv(n, "probe_error").to_owned() } else { av(n, "roles").iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ") };
                format!(r#"<div class="node"><h3>{} {}</h3>{cores}<dl><dt>Jobs</dt><dd>{}</dd><dt>Load</dt><dd>{}</dd></dl><p class="sub">{}</p></div>"#, esc(sv(n, "host")), pill(if st == "UP" { "ok" } else { "bad" }, st), n.get("running").map_or(0, |x| uv(x, "jobs")), esc(sv(n.get("probe").unwrap_or(&Value::Null), "load")), esc(&note))
            }).collect();
            // The count is fab's (the `queue` fact), the same one the Queued figure and the Home tile read: the row
            // list holds only what this binding may read, so counting it said "1 queued" over 38 waiting. A rows-only
            // count (an older fab) says its scope.
            let queued_n = crate::pages_b2::queue_count_words(d.get("queue").unwrap_or(&Value::Null));
            let qh = if queued.is_empty() { String::new() } else { format!("<h2>Queued</h2>{}", mktr("", &["Job", "Cores", "Waited", "Why"], queued.iter(), |r| vec![code(sv(r, "job_id")), fv(r, "cores").to_string(), format!("{}s", uv(r, "waited_s")), esc(sv(r, "reason"))])) };
            format!(r#"<h1>Nodes <small>{} nodes, {} · <a href="{}">history</a> · <a href="{}">activity</a></small></h1><div class="nodes">{cards}</div>{qh}"#, nodes.len(), queued_n, crate::node_history::PATH, crate::activity_page::PATH)
        }
        _ => unreachable!(),
    })
}
