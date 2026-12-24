//! Dedicated HTML renderers for Batch 1 (17 console pages).
//!
//! Every renderer consumes the same `PageData` used by `?format=json`, escapes dynamic strings via
//! `render::escape_into`, reports unreadable sources as `UNKNOWN`, and draws owner write controls
//! only as links onto the owner door's origin (`door`), never as dead JS-less buttons.

use crate::{backing::PageData, decisions::free_text, look, navplan, pages_b2::{form_link, kept_query, qenc, row_window}, registry::Page, render::esc};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub(crate) const FIRE_TABS: [(&str, &str); 2] = [("now", "Now"), ("trajectories", "Trajectories")];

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
fn av<'a>(v: &'a Value, k: &str) -> &'a [Value] { v.get(k).and_then(Value::as_array).map_or(&[], Vec::as_slice) }
fn av_any<'a>(v: &'a Value, ks: &[&str]) -> &'a [Value] { ks.iter().find_map(|k| { let a = av(v, k); (!a.is_empty()).then_some(a) }).unwrap_or(&[]) }
fn fa<'a>(d: &'a PageData, k: &str) -> &'a [Value] { d.facts.get(k).and_then(Value::as_array).map_or(&[], Vec::as_slice) }
pub(crate) fn code(s: &str) -> String { format!("<code>{}</code>", esc(s)) }
/// A recorded instant as the shell says every time (assets/console.js settle): in the reader's zone, with its day when that
/// is not today. Text that is no instant is shown as it is.
/// The drives a box holds, as the box itself listed them, with the time when that was an earlier pass; for a box never
/// read, what vitals.devices says of it. Sizes are decimal, as on the drive's label.
fn drives_line(b: &Value, generated: &str) -> String {
    let rows = av(b, "drives");
    if rows.is_empty() {
        let said = sv(b, "drives_said");
        return if said.is_empty() { "<p>Drives: not read from the box.</p>".into() }
            else { format!(r#"<p>Drives, as reported by hand and not read from the box yet: {}</p>"#, free_text(said)) };
    }
    let words: Vec<String> = rows.iter().map(|r| {
        let kind = match sv(r, "kind") { "nvme" => "NVMe", "ssd" => "SSD", "spinning" => "spinning", "usb" => "USB", k => k };
        let gb = uv(r, "bytes") as f64 / 1e9;
        let size = if gb >= 1000.0 { format!("{:.1} TB", gb / 1000.0) } else { format!("{gb:.0} GB") };
        format!("<b>{} {size}</b> {}", esc(kind), free_text(sv(r, "model"))).trim_end().to_owned()
    }).collect();
    let at = sv(b, "drives_read");
    let earlier = if at.is_empty() || at == generated { String::new() } else { format!(" (read {})", when(at)) };
    format!("<p>Drives: {}{earlier}</p>", words.join(", "))
}

fn when(s: &str) -> String {
    if crate::decisions::stamp_epoch(s).is_none() { return esc(s); }
    format!("<time datetime=\"{0}\">{0}</time>", esc(s))
}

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

/// The box's card bookings: the vitals' `card_booking` and the further ones in its `also`.
fn card_holds(b: &Value) -> Vec<&Value> {
    b.get("card_booking").filter(|v| !v.is_null()).into_iter().flat_map(|first| std::iter::once(first).chain(av(first, "also"))).collect()
}

/// the source implementation `gpuFace`: the busiest card and its holder on the card face.
fn gpu_face(b: &Value) -> String {
    let busy = |c: &Value| c.get("busy_pct").and_then(Value::as_f64).filter(|f| f.is_finite()).unwrap_or(-1.0);
    let top = av(b, "gpu_cards").iter().max_by(|a, c| busy(a).total_cmp(&busy(c))).map(card_text).unwrap_or_default();
    std::iter::once(top).chain(card_holds(b).into_iter().map(hold_text)).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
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
    for bk in card_holds(b) {
        let purpose = sv(bk, "purpose");
        let detail = format!("{}{}", hold_text(bk), if purpose.is_empty() { String::new() } else { format!(" · {purpose}") });
        rows.push_str(&format!(r#"<p class="sub">card hold: {}</p>"#, esc(&detail)));
    }
    rows
}

/// Why a page did not read: every source's own reason, in the order they were tried.
pub(crate) fn unread_why(data: &PageData) -> String {
    let whys: Vec<&str> = data.sources.iter().filter_map(|s| s.why.as_deref()).collect();
    if whys.is_empty() { "source unreadable".into() } else { whys.join("; ") }
}

pub(crate) fn draw(page: &Page, data: &PageData, query: &Map<String, Value>, write: bool, door: Option<&str>) -> Option<String> {
    if !matches!(page.key, "actuators" | "big-asks" | "burndown" | "configs" | "drives" | "experts" | "features" | "fire" | "landed" | "lanes" | "loop" | "models" | "morning-trend") { return None; }
    if data.state == "unknown" {
        if page.key == "fire" {
            let on = look::tab_on(&FIRE_TABS, query);
            let keep = kept_query(query, &["page", "cures"]);
            let strip = navplan::experimental_strip("fire", "/fire", navplan::Here { route: "/fire", on: Some(on), keep: &keep });
            return Some(format!(r#"{strip}{}"#, look::sheet(on, &format!(r#"<p class="notice warn"><span class="pill warn">UNKNOWN</span> {}</p>"#, esc(&unread_why(data))))));
        }
        return Some(format!(r#"<h1>{}</h1><p class="notice warn">UNKNOWN: {}</p>"#, esc(page.title), esc(&unread_why(data))));
    }
    let d = data.facts.get("document").unwrap_or(&Value::Null);
    let said = if write { r#"<p id="said" class="said" role="status"></p>"# } else { "" };
    Some(match page.key {
        "actuators" => {
            let mut o = format!(r#"<h1>Switches <small>what is on, and what is off</small></h1>{said}"#);
            if let Some(parts) = d.get("parts").and_then(Value::as_array) {
                o.push_str("<h2>Parts you may already have elsewhere</h2>");
                o.push_str(&mktr_a("", &["Part", "Now", "What off means", "Setting"], parts.iter(), |r| (format!(r#" data-optional="{}""#, esc(sv(r, "key"))), ["name", "state", "label", "key"].iter().map(|k| esc(sv(r, k))).collect())));
                o.push_str(r#"<p class="sub">To change one: fleet settings set KEY VALUE, or the <a href="/settings">Settings page</a>. FLEET_NTFY_TOPIC is set where fleetd starts.</p><h2>Agent switches</h2>"#);
            }
            if let Some(m) = d.get("toggles").and_then(Value::as_object) { o.push_str(&mktr_a("", &["Switch", "State", "Setting", ""], m.iter(), |(k, r)| { let (en, st) = (bv(r, "enabled"), if sv(r, "status") == "UNKNOWN" { "UNKNOWN" } else if bv(r, "enabled") { "Enabled" } else { "Off" }); let lbl = if k == "actuators" { "All actuators".to_owned() } else { k.replace('.', " / ") }; (format!(r#" data-actuator="{}""#, esc(k)), vec![esc(&lbl), esc(st), esc(sv(r, "key")), if write && st != "UNKNOWN" { format!(r#"<button type="button" data-toggle="{}">{}</button>"#, if en { "off" } else { "on" }, if en { "Turn off" } else { "Turn on" }) } else { String::new() }]) })); }
            if let Some(sp) = d.get("sampling").filter(|v| v.is_object()) {
                let rate = sp.get("rate_pct").map(ToString::to_string).unwrap_or_else(|| "UNKNOWN".into());
                o.push_str(&format!(r#"<h2>Sampling</h2><p>{}% of acts go to an independent reviewer. <span class="sub">{}, {}</span></p>"#, esc(&rate), esc(sv(sp, "key")), esc(sv(sp, "source"))));
                if write { o.push_str(&format!(r#"<div class="sampling"><label>Review %<input type="number" id="sample-rate" min="0" max="100" step="1" value="{}"> of acts</label> <label>Because <input id="sample-why" placeholder="why this rate"></label> <button type="button" data-actuators="rate">Set the rate</button></div>"#, esc(&rate))); }
            }
            o
        }
        "big-asks" => {
            let items = av_any(d, &["asks", "items", "rows"]);
            let body = if items.is_empty() { format!("<pre>{}</pre>", esc(&serde_json::to_string_pretty(d).unwrap_or_default())) } else { mktr("", &["ID", "Ask", "Status", "Owner", "Detail"], items.iter(), |r| { let st = sv2(r, "status", "state"); vec![format!(r#"<span style="white-space:nowrap">{}</span>"#, code(sv(r, "id"))), esc(sv2(r, "title", "ask")), pill(if st == "done" { "ok" } else { "warn" }, st), esc(sv(r, "owner")), esc(sv2(r, "why", "measured"))] }) };
            format!(r#"<h1>Big asks <small>{} tracked</small></h1>{body}"#, items.len())
        }
        "burndown" => {
            let (hours, open) = (uv(d, "hours"), uv(d, "open_now"));
            if sv(d, "state") == "empty" { format!(r#"<h1>Burndown <small>last {hours} hours</small></h1><p class="sub">No native task transition is on the record yet.</p>"#) } else {
                let span = if hours >= 48 { format!("{} days", hours / 24) } else { format!("{hours} hours") };
                let ser = av_any(d, &["series", "points"]);
                let mx = ser.iter().map(|p| uv(p, "open")).max().unwrap_or(1).max(1) as f64;
                let pts = ser.iter().enumerate().map(|(i, p)| format!("{:.1},{:.1}", if ser.len() <= 1 { 160.0 } else { 10.0 + i as f64 * 300.0 / (ser.len() - 1) as f64 }, 70.0 - uv(p, "open") as f64 / mx * 60.0)).collect::<Vec<_>>().join(" ");
                let svg = if pts.is_empty() { String::new() } else { format!(r##"<svg viewBox="0 0 320 80" width="320" height="80"><polyline fill="none" style="stroke:var(--accent)" stroke-width="2" points="{pts}"/></svg>"##) };
                format!(r#"<h1>Burndown <small>{open} problems open now, over the last {span}</small></h1><div class="tiles">{}{}{}</div>{svg}<p class="sub">{} <a href="{}">Were they done when promised?</a></p>"#, tile("#", "Open now", &open.to_string(), "open", false), tile("#", "Opened", &uv(d, "opened").to_string(), &format!("in {span}"), false), tile("#", "Closed", &uv(d, "closed").to_string(), &format!("in {span}"), false), esc(sv(d, "caption")), crate::due_truth::PATH)
            }
        }
        "configs" => {
            let (skills, bad, f) = (av(d, "skills"), av(d, "bad"), qv(query, "skills"));
            let is_flg = |r: &&Value| bv(r, "shadowed") || bv(r, "diverged") || r.get("has_manifest").and_then(Value::as_bool) == Some(false);
            let (off, flg) = (skills.iter().filter(|r| bv(r, "disabled")).count(), skills.iter().filter(is_flg).count());
            let listed: Vec<&Value> = skills.iter().filter(|r| match f { "off" => bv(r, "disabled"), "flagged" => is_flg(r), _ => true }).collect();
            let (page, nav) = row_window(&listed, query, "skills_page", "/configs", 20);
            let stbl = nav + &mktr("", &["Skill", "State", "Home", "Change"], page.iter().copied(), |r| { let (dis, p) = (bv(r, "disabled"), sv(r, "path")); vec![esc(sv(r, "name")), pill(if dis { "warn" } else { "ok" }, if dis { "off" } else { "on" }), code(sv(r, "home")), if door.is_some() && !p.is_empty() { form_link(door, "skill", p, if dis { "Turn on" } else { "Turn off" }) } else { "read only".into() }] });
            let bhtml = if bad.is_empty() { String::new() } else { format!("<h2>Broken links</h2><ul>{}</ul>", bad.iter().map(|b| format!("<li>{}: {}</li>", code(sv(b, "path")), esc(sv(b, "why")))).collect::<String>()) };
            let fhtml: String = d.get("files").map(|fl| av(fl, "homes").iter().map(|h| format!("<details><summary>{} <small>{}</small></summary>{}</details>", code(sv(h, "home")), esc(sv(h, "harness")), mktr("", &["File", "Kind", "Open"], av(h, "files").iter(), |x| { let p = sv(x, "path"); vec![code(sv(x, "rel")), esc(sv(x, "kind")), if door.is_some() && !p.is_empty() { form_link(door, "config", p, "Edit") } else { "Read".into() }] }))).collect()).unwrap_or_default();
            format!(r#"<h1>Skills <small>skills and config files</small></h1><div class="tiles">{}{}{}</div>{stbl}{bhtml}<details><summary>Config files of every home</summary>{fhtml}</details>{}"#, tile("/configs", "Skills", &(skills.len() - off).to_string(), "enabled", false), tile("/configs?skills=off", "Turned off", &off.to_string(), "disabled", off > 0), tile("/configs?skills=flagged", "Flagged", &(flg + bad.len()).to_string(), "issues", flg + bad.len() > 0), data.facts.get("precompute").map_or_else(String::new, |p| crate::pages_ops_supply::precompute_section(p, query)))
        }
        "drives" => {
            let (boxes, uf) = (av(d, "boxes"), av(d, "unread_fab").iter().filter_map(Value::as_str).collect::<Vec<_>>());
            let stale = if bv(d, "stale") { format!(r#"<p class="notice warn">STALE: older than {}s.</p>"#, uv(d, "stale_after_s")) } else { String::new() };
            let unread = if uf.is_empty() { String::new() } else { format!(r#"<p class="notice warn">Named by fab nodes with no vitals row: {}.</p>"#, esc(&uf.join(", "))) };
            let cards: String = boxes.iter().map(|b| {
                let (skipped, measured): (Vec<&Value>, Vec<&Value>) = av(b, "disks").iter().partition(|dk| bv(dk, "excluded"));
                let row = |dk: &Value| {
                    let pct = uv(dk, "used_pct");
                    let note = sv(dk, "note");
                    let note_html = if note.is_empty() { String::new() } else { format!(r#"<p class="sub">{}</p>"#, free_text(note)) };
                    vec![code_path(sv(dk, "mount")), code(sv(dk, "fs_type")), if bv(dk, "excluded") { pill("warn", "NOT MEASURED") } else { pill(if pct >= 90 { "bad" } else if pct >= 80 { "warn" } else { "ok" }, &format!("{pct}%")) }, note_html]
                };
                let table = |of: &[&Value]| mktr("", &["Mount", "FS", "Used", "Note"], of.iter().copied(), row);
                let mut disks = if measured.is_empty() { "<p class=\"sub\">No disk was measured.</p>".to_owned() } else { table(&measured) };
                if !skipped.is_empty() { disks.push_str(&format!("<details><summary>{} not measured</summary>{}</details>", skipped.len(), table(&skipped))); }
                let held = drives_line(b, sv(d, "generated"));
                let gpu_face = gpu_face(b);
                let gpu_line = if gpu_face.is_empty() { String::new() } else { format!(r#"<p class="sub">{}</p>"#, esc(&gpu_face)) };
                let card_rows = gpu_card_rows(b);
                format!(r#"<div class="node"><h3><code>{}</code></h3>{held}{disks}{gpu_line}{card_rows}</div>"#, esc(sv(b, "host")))
            }).collect();
            let declared = match sv(d, "devices_error") { "" => String::new(), why => format!(r#"<p class="notice warn">The list of declared drives (vitals.devices) did not read: {}.</p>"#, free_text(why)) };
            format!(r#"<h1>Disks <small>{} boxes, read {}</small></h1>{stale}{unread}{declared}<div class="nodes">{cards}</div>"#, boxes.len(), when(sv(d, "generated")))
        }
        "experts" => {
            let ((qq, qf), cols) = ((qv(query, "q"), qv(query, "files")), &["Expert", "State", "Family", "Built at", "Last used", "Drift", "Act on it"][..if write { 7 } else { 6 }]);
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
                (format!(r#" data-expert="{}""#, esc(sv2(r, "sid", "topic"))), vec![format!("{}<p class=\"sub\">{} {}</p>", esc(t), esc(sv(r, "seat")), esc(sv(r, "domain"))), esc(st), esc(sv(r, "family")), when(sv(r, "built_at")), when(sv(r, "last_used")), esc(&ou(r, "drift", "not read")), ctrls].into_iter().take(cols.len()).collect::<Vec<_>>())
            };
            let sw = if write { format!("<p>{}</p>", ebtn("expire-idle", "", "Archive every idle expert now", "fleet expert expire --apply", "Archive every warm expert already past its idle time now.")) } else { String::new() };
            let (shown_lib, lib_nav) = row_window(&lib, query, "lib_page", "/experts", 13);
            let (shown_older, older_nav) = row_window(&older, query, "page", "/experts", 10);
            let oh = if older.is_empty() { String::new() } else {
                let open = !qv(query, "page").is_empty() || !ql.is_empty() || !fl.is_empty();
                format!("<details{}><summary>Older session experts <small>{}</small></summary>{older_nav}{}</details>", if open { " open" } else { "" }, older.len(), mktr_a("", cols, shown_older.iter().copied(), rfn))
            };
            format!(r#"<h1>Experts <small>{} in library, {} older</small></h1><form class="find"><input name="q" value="{}" placeholder="Find an expert" aria-label="Find an expert"> <input name="files" value="{}" placeholder="by a file it knows" aria-label="By a file it knows"> <button type="submit" class="button">Find</button></form>{said}{sw}<h2>Library</h2>{lib_nav}{}{oh}"#, lib.len(), older.len(), esc(qq), esc(qf), mktr_a("", cols, shown_lib.iter().copied(), rfn))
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
            // A reader who is not signed in has the file's text taken off (signed.rs): no number then, never zero.
            let Some(text) = data.facts.get("text").and_then(Value::as_str) else { return Some("<h1>Features</h1>".to_owned()) };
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
            // A record of this fleetd names no state; whether it is over is not said here, so it is not called unfinished.
            let is_live = |r: &&Value| !matches!(sv(r, "state"), "" | "done" | "failed" | "declined");
            let mut ordered: Vec<&Value> = rows.iter().rev().filter(is_live).collect();
            let live_n = ordered.len();
            ordered.extend(rows.iter().rev().filter(|r| !is_live(r)));
            let (shown, nav) = row_window(&ordered, query, "page", "/fire", 15);
            let procs: String = av(d, "alive").iter().filter_map(Value::as_str).map(|a| format!("<li>{}</li>", crate::decisions::free_text(a))).collect();
            // The newest three stops; the older ones behind one press, so the trajectories are on the first screens.
            let all: Vec<String> = av(d, "stops").iter().rev().map(|x| format!("<li>{}: {} {} by {}, {}</li>", crate::decisions::free_text(sv(x, "id")), crate::decisions::free_text(sv(x, "scope")), crate::decisions::free_text(sv(x, "target")), crate::decisions::free_text(sv(x, "by")), crate::decisions::free_text(sv(x, "why")))).collect();
            let (new, old) = all.split_at(all.len().min(3));
            let stops = if all.is_empty() { "<li>none</li>".to_owned() } else { new.concat() };
            let older = if old.is_empty() { String::new() } else { format!("<details><summary>{} older stops in force</summary><ul>{}</ul></details>", old.len(), old.concat()) };
            let cures = av(d, "cures");
            let (cures_shown, cures_nav) = row_window(cures, query, "cures", "/fire", 12);
            let proven = cures.iter().filter(|c| sv(c, "state") == "patch proven").count();
            let cured = if cures.is_empty() { String::new() } else { format!("<h2>Cures of red landings <small>{proven} of the newest {} have a proven patch</small></h2>{cures_nav}{}", cures.len(), mktr("cures", &["Began", "Lane", "Answer", "Read"], cures_shown.iter(), |c| {
                let (state, why) = (sv(c, "state"), sv2(c, "job", "why"));
                let kind = match state { "patch proven" => "ok", "no patch" => "", _ => "warn" };
                vec![when(sv(c, "at")), esc(sv(c, "lane")), format!("{}<p class=\"sub\">{}</p>", pill(kind, state), crate::decisions::free_text(why)), code(&format!("fleet fire list --tree {}", sv(c, "id")))]
            })) };
            let total = d.get("total").and_then(Value::as_u64).filter(|n| *n > rows.len() as u64).map_or_else(|| rows.len().to_string(), |n| format!("the newest {} of {n}", rows.len()));
            let on = look::tab_on(&FIRE_TABS, query);
            let keep = kept_query(query, &["page", "cures"]);
            let strip = navplan::experimental_strip("fire", "/fire", navplan::Here { route: "/fire", on: Some(on), keep: &keep });
            let body = match on {
                "trajectories" => format!(r#"<h2>Trajectories</h2>{nav}{}"#, mktr("", &["Trajectory", "Details", "Read / stop"], shown.iter().copied(), |r| { let id = sv(r, "id"); vec![code(id), esc(sv2(r, "line", "state")), format!("{}<br>{}", code(&format!("fleet fire list --tree {id}")), code(&format!("fleet fire stop {id}")))] })),
                _ => format!(r#"{cured}<h2>Processes</h2><ul>{}</ul><h2>Stops in force</h2><ul>{stops}</ul>{older}"#, if procs.is_empty() { "<li>none</li>" } else { &procs }),
            };
            format!(r#"{strip}<p class="meta">{total} trajectories in {}, {} not finished</p>{}"#, esc(sv(d, "home")), live_n, look::sheet(on, &body))
        }
        "landed" => {
            let (rows, sel, mut projs) = (fa(data, "rows"), qv(query, "project"), BTreeMap::<&str, usize>::new());
            for r in rows { let p = sv2(r, "project", "repo"); if !p.is_empty() { *projs.entry(p).or_default() += 1; } }
            let mut chips = chip(sel.is_empty(), "/landed", &format!("every project {}", rows.len()));
            for (p, n) in &projs { chips.push_str(&chip(sel == *p, &format!("?project={}", qenc(p)), &format!("{p} {n}"))); }
            let filtered: Vec<&Value> = rows.iter().rev().filter(|r| sel.is_empty() || sv(r, "project") == sel || sv(r, "repo") == sel).collect();
            let (shown, nav) = row_window(&filtered, query, "page", "/landed", 15);
            // A column nobody filled says nothing.
            let (by, trunk) = (shown.iter().any(|r| !sv2(r, "author", "by").is_empty()), shown.iter().any(|r| r.get("trunk_red").and_then(Value::as_u64).is_some()));
            let heads: Vec<&str> = [("When", true), ("Land", true), ("Lane", true), ("By", by), ("Notary", true), ("Trunk", trunk)].into_iter().filter_map(|(h, on)| on.then_some(h)).collect();
            let keep = [true, true, true, by, true, trunk];
            let delivery = match data.facts.get("land_readings").and_then(Value::as_array).filter(|a| !a.is_empty()) {
                Some(rs) => format!("<h2>Delivery &amp; main health</h2>{}", crate::ops_readings::draw_readings_table(rs)),
                None => String::new(),
            };
            format!(r#"<h1>Land record <small>the newest {}</small></h1>{delivery}{}<div class="chips">{chips}</div>{nav}{}"#, rows.len(), data.facts.get("stopped").and_then(Value::as_str).map_or_else(String::new, |s| format!(r#"<p class="notice warn">{}</p>"#, esc(s))), mktr("lands", &heads, shown.iter().copied(), |r| vec![when(sv(r, "ts")), format!("{}<p class=\"sub\">{}</p>", code(&sv(r, "sha").chars().take(12).collect::<String>()), esc(sv2(r, "project", "repo"))), esc(sv(r, "lane")), esc(sv2(r, "author", "by")), esc(if sv(r, "notary").is_empty() { "UNKNOWN" } else { sv(r, "notary") }), r.get("trunk_red").and_then(Value::as_u64).map_or_else(String::new, |n| format!("{n} red"))].into_iter().zip(keep).filter_map(|(cell, on)| on.then_some(cell)).collect()))
        }
        "lanes" => {
            let (projs, sel, held) = (av(d, "projects"), qv(query, "project"), qv(query, "held") == "1");
            if sel.is_empty() {
                // What is held first, then the most lanes. A project with no checkout to read has no lanes to open: behind one press.
                let lanes_of = |p: &Value| p.get("lanes").and_then(Value::as_array).map(|l| (l.iter().filter(|x| bv(x, "held")).count(), l.len()));
                let (mut read, unread): (Vec<&Value>, Vec<&Value>) = projs.iter().partition(|p| lanes_of(p).is_some());
                read.sort_by_key(|p| std::cmp::Reverse(lanes_of(p)));
                let row = |p: &&Value| {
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
                };
                let heads = ["Project", "Worktrees", "Lanes"];
                let (shown, nav) = row_window(&read, query, "page", "/lanes", 20);
                let mut out = format!(r#"<h1>Lanes <small>open a project to read its lanes</small></h1>{nav}{}"#, if read.is_empty() { r#"<p class="sub">No project's lanes were read.</p>"#.to_owned() } else { mktr("index", &heads, shown.iter(), row) });
                if !unread.is_empty() {
                    let (shown, nav) = row_window(&unread, query, "unread_page", "/lanes", 20);
                    out.push_str(&format!("<details{}><summary>{} projects whose lanes were not read</summary>{nav}{}</details>", if query.contains_key("unread_page") { " open" } else { "" }, unread.len(), mktr("unread", &heads, shown.iter(), row)));
                }
                out
            } else {
                let rows_for = projs.iter().find(|p| sv(p, "project") == sel);
                let read = rows_for.and_then(|p| p.get("lanes")).and_then(Value::as_array);
                let why = rows_for.and_then(|p| p.get("lanes_why")).and_then(Value::as_str);
                let owned: Vec<Value> = read.cloned().unwrap_or_default();
                let lanes: Vec<&Value> = owned.iter().filter(|l| !held || bv(l, "held")).collect();
                let (shown, nav) = row_window(&lanes, query, "page", "/lanes", 20);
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
            format!(r#"<h1>Loop <small>one seat's context loop</small></h1>{}{body}"#, crate::look::pick("Agent", if seat.is_empty() { "none chosen" } else { seat }, &chips, seat.is_empty()))
        }
        "models" => {
            let (roles, assigns, props, camps, tree) = (av(d, "roles"), d.get("assignments").and_then(Value::as_object), av(d, "proposals"), d.get("evals").map_or(&[][..], |e| av(e, "campaigns")), av(d, "review_tree"));
            let rlist: Vec<&str> = roles.iter().filter_map(Value::as_str).collect();
            let opts = |cur: &str, blank: &str| format!(r#"<option value="">{}</option>{}"#, esc(blank), rlist.iter().map(|r| format!(r#"<option value="{}"{}>{}</option>"#, esc(r), if *r == cur { " selected" } else { "" }, esc(r))).collect::<String>());
            let ltbl = assigns.map(|m| mktr_a("lifecycle", &["Model", "Role", "Change"], m.iter(), |(modl, rv)| {
                let rs = rv.as_str().unwrap_or("");
                let act = if write {
                    let undo = if rs == "dropped" { r#"<button type="button" data-models="trial">Undo</button>"# } else { r#"<button type="button" data-models="drop" title="disqualify it: its role becomes dropped">Disqualify</button>"# };
                    format!(r#"<select data-role-for="{}" name="role:{}">{}</select><input data-why-for="{}" name="why:{}" placeholder="Why (kept with it)" size="14"><button type="button" data-models="set">Save role</button> {undo} {}"#, esc(modl), esc(modl), opts(rs, "—"), esc(modl), esc(modl), form_link(door, "model", modl, "Move or rank it"))
                } else { String::new() };
                (format!(r#" data-model="{}""#, esc(modl)), vec![esc(modl), esc(rs), act])
            })).unwrap_or_default();
            let newm = if write { format!(r#"<div class="mwrite"><input id="model-name" name="model-name" placeholder="a model's name"><select id="model-role" name="model-role">{}</select><input id="model-why" name="model-why" placeholder="Why (kept with it)"><button type="button" data-models="set">Create it</button></div>"#, opts("", "Pick a role")) } else { String::new() };
            let twords: Vec<&str> = tree.iter().filter_map(Value::as_str).collect();
            let tcsv = twords.join(", ");
            let th = format!(r#"<h2 id="review-tree">Review fallback</h2><p>{}{}</p>{}"#, if twords.is_empty() { "no tree is set".into() } else { esc(&twords.join(" -> ")) }, "", if write { format!(r#"<div class="mwrite"><label>Order <input id="tree-words" name="tree-words" value="{}" size="46"></label><label>Why <input id="tree-why" name="tree-why" placeholder="Why (kept with it)" size="22"></label><button type="button" data-models="tree-set">Save the order</button></div><div class="mwrite"><label>One rung <input id="tree-word" name="tree-word" placeholder="e.g. fresh"></label><button type="button" data-models="tree-add">Add it</button><button type="button" data-models="tree-rm" title="disqualify a rung from the fallback">Take it out</button></div>"#, esc(&tcsv)) } else { String::new() });
            let ph = if props.is_empty() { String::new() } else { format!("<h2>Proposals</h2>{}", mktr("proposals", &["ID", "Model", "Transition", "Why", ""], props.iter().enumerate(), |(i, p)| vec![code(sv(p, "id")), esc(sv(p, "model")), format!("{} -> {}", esc(sv(p, "from")), esc(sv(p, "to"))), esc(sv(p, "why")), form_link(door, "proposal", &i.to_string(), "Answer")])) };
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
            let bars: String = wks.values().enumerate().map(|(i, (s, m, f))| { let (x, t) = (10 + i * 28, (*s + *m + *f).max(1) as f64); let (sh, mh, fh) = ((*s as f64 / t * 60.0) as usize, (*m as f64 / t * 60.0) as usize, (*f as f64 / t * 60.0) as usize); format!(r##"<rect x="{x}" y="{}" width="20" height="{sh}" style="fill:var(--accent)"/><rect x="{x}" y="{}" width="20" height="{mh}" style="fill:var(--warn)"/><rect x="{x}" y="{}" width="20" height="{fh}" style="fill:var(--bad)"/>"##, 70usize.saturating_sub(sh), 70usize.saturating_sub(sh + mh), 70usize.saturating_sub(sh + mh + fh)) }).collect();
            let chtml = if causes.is_empty() { String::new() } else { format!(r#"<h2>Top frustration causes</h2><div class="chips">{}</div>"#, causes.iter().map(|(c, n)| format!(r#"<span class="pill">{} <b>{n}</b></span>"#, esc(c))).collect::<String>()) };
            let newest: Vec<&Value> = rows.iter().rev().collect();
            let (shown, nav) = row_window(&newest, query, "page", "/morning-trend", 15);
            format!(r#"<h1>Morning trend <small>{} mornings across {} weeks</small></h1><div class="tiles">{}{}{}{}</div><h2>Weekly satisfaction</h2><svg viewBox="0 0 320 80" width="320" height="80">{bars}</svg>{chtml}<h2>Recent mornings</h2>{nav}{}"#, rows.len(), wks.len(), tile("#", "Mornings", &rows.len().to_string(), "logged", false), tile("#", "Satisfied", &sat.to_string(), "mornings", false), tile("#", "Mixed", &mix.to_string(), "mornings", false), tile("#", "Frustrated", &fru.to_string(), "mornings", fru > 0), mktr("", &["Date", "Week", "Class", "Cause", "Note"], shown.iter().copied(), |r| vec![esc(dash(sv(r, "date"))), esc(sv2(r, "week", "label")), pill(if sv(r, "class") == "satisfied" { "ok" } else { "warn" }, sv(r, "class")), esc(dash(sv(r, "cause"))), esc(dash(sv(r, "note")))]))
        }
        _ => unreachable!(),
    })
}
