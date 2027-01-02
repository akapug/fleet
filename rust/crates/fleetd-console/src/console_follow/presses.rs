
use super::{cdp_page_ws_path, http_get_local, open_page_with_timeout, width_label_and_height, BrowserGuard, CdpClient};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

const CALL: Duration = Duration::from_secs(10);

/// How much one walk presses. What a bound leaves out is counted and said.
#[derive(Clone, Copy)]
pub(super) struct Bound {
    pub a_page: usize,
    pub whole: Duration,
}

impl Default for Bound {
    fn default() -> Self { Self { a_page: 40, whole: Duration::from_secs(300) } }
}

/// In every document of the walk's browser, before its own scripts. A WebSocket passes the request stop, a shared worker was
/// seen to pass the hold, and a new window, which is held, would hang the page that opened it. So the first two are refused here
/// and told to the press, and what would open a window opens in the page. What an earlier press left in the browser's store is gone at each load.
const REFUSE_JS: &str = "(() => { const told = () => dispatchEvent(new Event('walk-stopped')); \
    window.open = () => { told(); return null; }; \
    const here = e => { for (const k of ['target', 'formtarget']) e?.removeAttribute?.(k); }, submit = HTMLFormElement.prototype.submit; \
    HTMLFormElement.prototype.submit = function () { here(this); submit.call(this); }; \
    addEventListener('submit', e => { here(e.target); here(e.submitter); }, true); \
    addEventListener('click', e => here(e.target.closest?.('a')), true); \
    for (const k of ['WebSocket', 'WebTransport', 'RTCPeerConnection', 'Worker', 'SharedWorker']) if (window[k]) window[k] = class { constructor() { told(); throw new DOMException('stopped by the walk'); } }; \
    if (window.ServiceWorkerContainer) ServiceWorkerContainer.prototype.register = () => new Promise(() => {}); \
    try { localStorage.clear(); sessionStorage.clear(); } catch {} })()";

/// What stands on the page, with every details open so that a control inside one is seen. A shape is a control without its
/// place in a row and its numbers: the forty rows of one table have one shape.
const LIST_JS: &str = r#"(() => {
  for (const d of document.querySelectorAll('details')) d.dataset.walkWas = d.open ? 'open' : 'closed', d.open = true;
  const path = e => { const up = [];
    for (; e && e !== document.documentElement; e = e.parentElement) {
      if (e.id && document.querySelectorAll('#' + CSS.escape(e.id)).length === 1) { up.unshift('#' + CSS.escape(e.id)); break; }
      const same = e.parentElement ? [...e.parentElement.children].filter(c => c.tagName === e.tagName) : [e];
      up.unshift(e.tagName.toLowerCase() + (same.length > 1 ? ':nth-of-type(' + (same.indexOf(e) + 1) + ')' : ''));
    }
    return up.join(' > '); };
  const all = [...document.querySelectorAll('summary,[aria-expanded="false"],button,[role=button],input[type=button],input[type=submit]')];
  const out = []; let hidden = 0, disabled = 0;
  for (const e of all) {
    const own = e.tagName === 'SUMMARY' && e.parentElement?.tagName === 'DETAILS' ? e.parentElement : null;
    if (own && own.dataset.walkWas === 'open') continue;
    if (e.matches(':disabled,[aria-disabled=true]')) { disabled += 1; continue; }
    const r = e.getBoundingClientRect();
    if (!e.checkVisibility({visibilityProperty: true}) || !r.width || !r.height) { hidden += 1; continue; }
    const fold = !!own || e.getAttribute('aria-expanded') === 'false', at = path(e);
    const words = fold ? '' : (e.innerText || e.value || e.title || '').replace(/\d+/g, '').trim().slice(0, 60);
    out.push({at, fold, shell: !e.closest('main'), shape: at.replace(/:nth-of-type\(\d+\)|\d+/g, '') + ' ' + words});
  }
  return {path: location.pathname + location.search, controls: out, hidden, disabled};
})()"#;

/// Open what one control stands in and bring it into sight: its words and where the mouse meets it (no place when something
/// covers it), or null when it is not there to press. It has the focus before the press, so focus that moves is an answer.
const FIND_JS: &str = r#"(at => {
  const e = document.querySelector(at); if (!e) return null;
  for (let d = (e.tagName === 'SUMMARY' ? e.parentElement : e)?.parentElement; d; d = d.parentElement) if (d.tagName === 'DETAILS') d.open = true;
  e.scrollIntoView({block: 'center', behavior: 'instant'}); e.focus({preventScroll: true});
  if (!e.checkVisibility({visibilityProperty: true}) || e.matches(':disabled')) return null;
  const r = e.getBoundingClientRect(), x = r.x + r.width / 2, y = r.y + Math.min(r.height / 2, 20), met = document.elementFromPoint(x, y);
  return {words: (e.getAttribute('aria-label') || e.innerText || e.value || e.title || '').trim().replace(/\s+/g, ' ').slice(0, 80), place: met && e.contains(met) ? [x, y] : null};
})"#;

/// Wait until the page is at rest with the mouse where it is, then watch it.
const WATCH_JS: &str = r#"(async at => {
  const e = document.querySelector(at), all = {subtree: true, childList: true, attributes: true, characterData: true};
  const from = performance.now(); let last = from;
  const o = new MutationObserver(() => { last = performance.now(); }); o.observe(document, all);
  while (performance.now() - last < 80 && performance.now() - from < 800) await new Promise(ok => setTimeout(ok, 20));
  o.disconnect();
  const kept = () => location.href + JSON.stringify([...document.querySelectorAll('input,textarea,select')].map(f => [f.value, f.checked]));
  const had = document.activeElement, was = kept(), w = window.walkSaw = {e, did: false, shut: e?.getAttribute('aria-expanded') === 'false', moved: () => document.activeElement !== had || kept() !== was};
  const seen = () => { w.did = true; };
  new MutationObserver(seen).observe(document, all);
  for (const k of ['scroll', 'toggle', 'copy', 'walk-stopped']) addEventListener(k, seen, true);
})"#;

/// What came of the press within 300 ms: anything the page shows, moves or keeps in a field. A fold that opened is given 1.5 s
/// to fill.
const TELL_JS: &str = r#"(async () => {
  const w = window.walkSaw, e = w.e, own = e.tagName === 'SUMMARY' ? e.parentElement : null, from = performance.now();
  const nap = ms => new Promise(ok => setTimeout(ok, ms));
  for (;;) {
    await nap(20);
    w.did ||= w.moved();
    const t = performance.now() - from;
    if (t > 300 || (w.did && t > 150)) break;
  }
  const shown = 'img,svg,canvas,video,input,select,textarea,iframe';
  const bare = n => n.nodeType === 3 ? !n.data.trim() : n.nodeType !== 1 || !n.checkVisibility()
    || (!n.innerText.trim() && ![n, ...n.querySelectorAll(shown)].some(m => m.matches(shown) && m.getBoundingClientRect().height > 0));
  const empty = () => { if (own) return own.open && [...own.childNodes].filter(n => n !== e).every(bare);
    const held = w.shut && e.getAttribute('aria-expanded') === 'true' && e.getAttribute('aria-controls')?.split(/\s+/).map(i => document.getElementById(i));
    return !!held && held.every(n => !n || bare(n)); };
  while (empty() && performance.now() - from < 1500) await nap(50);
  return {did: w.did, empty: empty(), shut: !!own && !own.open};
})"#;

/// A place on the page with no control under it, to learn what any press at all sets off there.
const BLANK_JS: &str = r#"(() => { for (let y = innerHeight - 5; y > 0; y -= 40) for (let x = innerWidth - 5; x > 0; x -= 40) {
  const e = document.elementFromPoint(x, y);
  if (e && !e.closest('a,button,summary,input,textarea,select,label,[role],[onclick],article')) return [x, y]; } return null; })()"#;

/// What the browser said while one press ran.
#[derive(Default)]
struct Heard {
    /// Requests that follow a press anywhere on this page (Chat marks the room read): no control's doing.
    usual: BTreeSet<String>,
    asked: BTreeSet<String>,
    only_usual: Option<String>,
    /// A request, a window, a dialog, a file to choose, a download or another address.
    did: bool,
    /// The browser stopped a request in this press: what the page throws after it is the walk's doing.
    stopped: bool,
    threw: Option<String>,
}

impl Heard {
    fn hear(&mut self, ev: &Value) {
        let p = &ev["params"];
        match ev["method"].as_str().unwrap_or("") {
            "Fetch.requestPaused" | "Network.requestWillBeSent" => {
                let asked = named_request(p);
                if self.usual.contains(&asked) {
                    self.only_usual = Some(asked);
                    return;
                }
                self.asked.insert(asked);
                self.did = true;
                self.stopped |= !reads(p);
            }
            "Page.windowOpen" | "Page.fileChooserOpened" | "Page.javascriptDialogOpening" | "Page.downloadWillBegin" | "Page.frameNavigated"
            | "Page.navigatedWithinDocument" | "Target.attachedToTarget" => self.did = true,
            "Runtime.exceptionThrown" if !self.stopped && self.threw.is_none() => {
                let d = &p["exceptionDetails"];
                let said = d["exception"]["description"].as_str().or(d["exception"]["value"].as_str()).or(d["text"].as_str()).unwrap_or("an error without words");
                if !said.contains("stopped by the walk") { self.threw = Some(said.lines().next().unwrap_or("").chars().take(200).collect()); }
            }
            _ => {}
        }
    }
}

fn named_request(p: &Value) -> String {
    let (method, url) = (p["request"]["method"].as_str().unwrap_or("?"), p["request"]["url"].as_str().unwrap_or("?"));
    format!("{method} {}", url.split(['?', '#']).next().unwrap_or(url))
}

fn reads(paused: &Value) -> bool { matches!(paused["request"]["method"].as_str(), Some("GET" | "HEAD")) }

impl CdpClient {
    /// Once writes are held: let a paused read go on, fail any other request, and answer a dialog, which would hold the page.
    pub(super) fn answer_held(&mut self, ev: &Value) -> Result<(), String> {
        // A test holding one address back (tests/support/hands.rs `hold`): that one waits, every other goes on.
        if self.hold.is_some() && ev["method"].as_str() == Some("Fetch.requestPaused") {
            let p = &ev["params"];
            let held = self.hold.as_deref().unwrap_or("");
            if p["request"]["url"].as_str().unwrap_or("").contains(held) {
                self.paused.push(p["requestId"].clone());
                return Ok(());
            }
            return self.send("Fetch.continueRequest", json!({"requestId": p["requestId"]}));
        }
        let Some(stopped) = &mut self.stopped else { return Ok(()) };
        let p = &ev["params"];
        let (method, params) = match ev["method"].as_str() {
            Some("Fetch.requestPaused") if reads(p) => ("Fetch.continueRequest", json!({"requestId": p["requestId"]})),
            Some("Fetch.requestPaused") => {
                *stopped.entry(named_request(p)).or_default() += 1;
                ("Fetch.failRequest", json!({"requestId": p["requestId"], "errorReason": "BlockedByClient"}))
            }
            Some("Page.javascriptDialogOpening") => ("Page.handleJavaScriptDialog", json!({"accept": p["type"] == "beforeunload"})),
            _ => return Ok(()),
        };
        // The answer to this one is nobody's: `call` passes over an id it did not send.
        let id = self.next_id;
        self.next_id += 1;
        self.write_frame(0x1, json!({"id": id, "method": method, "params": params}).to_string().as_bytes())
    }
}

/// Hold every write a browser that has opened no page yet could send, for the rest of its life. The request stop covers the
/// page and its frames (fetch, forms, sendBeacon). New windows and workers of every kind have requests of their own, so they
/// are held before their first one: dedicated workers by the page's session, all others by the browser's, which lasts as long
/// as the client given back. End the browser before that client, for what was held goes on when nobody holds it.
fn hold_writes(cdp: &mut CdpClient, cdp_port: u16) -> Result<CdpClient, String> {
    let (_, about) = http_get_local(cdp_port, "/json/version")?;
    let about: Value = serde_json::from_str(&about).map_err(|e| format!("cdp /json/version: {e}"))?;
    let ws = about["webSocketDebuggerUrl"].as_str().and_then(|u| u.find("/devtools/").map(|i| &u[i..])).ok_or("cdp /json/version names no browser socket")?;
    let mut browser = CdpClient::connect(cdp_port, ws)?;
    let hold = json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true});
    browser.call("Target.setAutoAttach", hold.clone(), CALL, &mut |_| {})?;
    cdp.stopped = Some(BTreeMap::new());
    for (method, params) in [
        ("Page.enable", json!({})),
        ("Runtime.enable", json!({})),
        ("Network.enable", json!({})),
        ("Network.setExtraHTTPHeaders", json!({"headers": {crate::http::WALK_HEADER: "1"}})),
        ("Fetch.enable", json!({"patterns": [{"urlPattern": "*", "requestStage": "Request"}]})),
        ("Target.setAutoAttach", hold),
        ("Page.addScriptToEvaluateOnNewDocument", json!({"source": REFUSE_JS})),
        ("Page.setInterceptFileChooserDialog", json!({"enabled": true})),
        ("Page.navigate", json!({"url": "about:blank"})),
    ] {
        cdp.call(method, params, CALL, &mut |_| {})?;
    }
    Ok(browser)
}

/// The value of a script; None when the page left for another address under it.
fn ask(cdp: &mut CdpClient, script: &str, on: &mut impl FnMut(&Value)) -> Result<Option<Value>, String> {
    match cdp.call("Runtime.evaluate", json!({"expression": script, "returnByValue": true, "awaitPromise": true, "userGesture": true}), CALL, on) {
        Ok(got) if got.get("exceptionDetails").is_some() => Err(format!("the walk's own script failed: {}", got["exceptionDetails"])),
        Ok(got) => Ok(Some(got["result"]["value"].clone())),
        Err(e) if e.contains("navigated") || e.contains("context") => Ok(None),
        Err(e) => Err(e),
    }
}

fn mouse(cdp: &mut CdpClient, place: &Value, kinds: &[&str], on: &mut impl FnMut(&Value)) -> Result<(), String> {
    for kind in kinds {
        let over = *kind == "mouseMoved";
        cdp.call("Input.dispatchMouseEvent", json!({"type": kind, "x": place[0], "y": place[1], "button": if over { "none" } else { "left" }, "clickCount": u8::from(!over)}), CALL, on)?;
    }
    Ok(())
}

/// Press one control with the browser's own mouse, for a page may ask that a person's hand did it; one that something covers is
/// pressed by script. What the page says of it, None when it left.
fn press(cdp: &mut CdpClient, at: &str, place: &Value, heard: &mut Heard) -> Result<Option<Value>, String> {
    if place.is_array() { mouse(cdp, place, &["mouseMoved"], &mut |_| {})?; }
    if ask(cdp, &format!("{WATCH_JS}({})", json!(at)), &mut |_| {})?.is_none() { return Ok(None); }
    if place.is_array() {
        mouse(cdp, place, &["mousePressed", "mouseReleased"], &mut |ev| heard.hear(ev))?;
    } else if ask(cdp, "walkSaw.e.click()", &mut |ev| heard.hear(ev))?.is_none() { return Ok(None); }
    ask(cdp, &format!("window.walkSaw ? {TELL_JS}() : null"), &mut |ev| heard.hear(ev)).map(|got| got.filter(|v| !v.is_null()))
}

#[derive(Default)]
struct Count {
    pressed: usize,
    folds: usize,
    past_bound: usize,
    /// Not in sight, or gone when its turn came.
    unseen: usize,
    disabled: usize,
}

/// Press every control of `paths` at one width, and add what does nothing, throws or opens to nothing to `findings`, all of
/// them minor: they are named and turn no release red. Gives back what was pressed and what was not. `chromium` is a browser of this
/// step's own, and ends here.
pub(super) fn press_pages(chromium: Result<(BrowserGuard, u16), String>, console_port: u16, width: u32, paths: &[&str], bound: Bound, findings: &mut Vec<Value>) -> Value {
    let started = Instant::now();
    let mut pages = BTreeMap::new();
    let mut unfinished = |page: &str, why: String| findings.push(json!({"rule": "press-unfinished", "severity": "minor", "page": page, "why": why}));
    let held = chromium.and_then(|(chromium, cdp_port)| {
        let mut cdp = CdpClient::connect(cdp_port, &cdp_page_ws_path(cdp_port)?)?;
        let browser = hold_writes(&mut cdp, cdp_port)?;
        let size = json!({"width": width, "height": width_label_and_height(width).1, "deviceScaleFactor": 1, "mobile": width < 768});
        cdp.call("Emulation.setDeviceMetricsOverride", size, CALL, &mut |_| {})?;
        cdp.call("Emulation.setFocusEmulationEnabled", json!({"enabled": true}), CALL, &mut |_| {})?;
        Ok((chromium, cdp, browser))
    });
    let (chromium, mut cdp, holder) = match held {
        Ok(held) => held,
        Err(why) => {
            unfinished("", format!("nothing was pressed: writes could not be held ({why})"));
            return json!({"pressed": 0, "why": why});
        }
    };
    // A control outside <main> stands on every page and is pressed on the first; a page that only leads to another is that one.
    let mut once = (BTreeSet::new(), BTreeSet::new());
    let mut named: Vec<Value> = Vec::new();
    for (i, path) in paths.iter().enumerate() {
        // A page may take four times its even share of what time is left: many need none, and a slow one leaves the last theirs.
        let rest = bound.whole.saturating_sub(started.elapsed());
        let until = Instant::now() + rest.min(rest * 4 / u32::try_from(paths.len() - i).unwrap_or(1));
        let mut count = Count::default();
        if let Err(why) = press_page(&mut cdp, &format!("http://127.0.0.1:{console_port}{path}"), (bound.a_page, until), &mut once, &mut count, &mut named) {
            unfinished(path, format!("stopped after {} press(es): {why}", count.pressed));
        }
        if count.past_bound > 0 {
            unfinished(path, format!("{} control(s) not pressed: past the bound of {} a page and {} s in all", count.past_bound, bound.a_page, bound.whole.as_secs()));
        }
        pages.insert((*path).to_owned(), json!({"pressed": count.pressed, "folds": count.folds, "past_bound": count.past_bound, "unseen": count.unseen, "disabled": count.disabled}));
    }
    findings.append(&mut named);
    // In this order (`hold_writes`): the browser is gone before its hold is.
    drop(chromium);
    drop(holder);
    let sum = |k: &str| pages.values().filter_map(|p| p[k].as_u64()).sum::<u64>();
    json!({"width": width, "pressed": sum("pressed"), "folds": sum("folds"), "past_bound": sum("past_bound"), "unseen": sum("unseen"), "disabled": sum("disabled"),
        "writes_stopped": cdp.stopped, "seconds": started.elapsed().as_secs(), "pages": pages})
}

fn press_page(
    cdp: &mut CdpClient, url: &str, (most, until): (usize, Instant), (shell, been): &mut (BTreeSet<String>, BTreeSet<String>), count: &mut Count, named: &mut Vec<Value>,
) -> Result<(), String> {
    let path = &url[url.match_indices('/').nth(2).map_or(0, |(i, _)| i)..];
    open_page_with_timeout(cdp, url, CALL)?;
    let on_page = |cdp: &mut CdpClient, script: &str, at: &str| ask(cdp, &format!("{script}({})", json!(at)), &mut |_| {});
    on_page(cdp, WATCH_JS, "body")?;
    let Some(list) = ask(cdp, LIST_JS, &mut |_| {})? else { return Err("the page leaves for another by itself".into()) };
    if !been.insert(list["path"].as_str().unwrap_or(path).to_owned()) { return Ok(()); }
    count.unseen = list["hidden"].as_u64().unwrap_or(0) as usize;
    count.disabled = list["disabled"].as_u64().unwrap_or(0) as usize;
    // The first of every shape before the second of any: a long table does not use up the page's presses.
    let mut turns: BTreeMap<&str, usize> = BTreeMap::new();
    let mut controls: Vec<(usize, &Value)> = Vec::new();
    for c in list["controls"].as_array().into_iter().flatten() {
        let shape = c["shape"].as_str().unwrap_or("");
        if c["shell"] == true && !shell.insert(c["at"].as_str().unwrap_or("").to_owned() + shape) { continue; }
        let turn = turns.entry(shape).or_default();
        *turn += 1;
        controls.push((*turn, c));
    }
    controls.sort_by_key(|(turn, _)| *turn);
    let mut usual = Heard::default();
    if !controls.is_empty() {
        open_page_with_timeout(cdp, url, CALL)?;
        on_page(cdp, WATCH_JS, "body")?;
        if let Some(place) = ask(cdp, BLANK_JS, &mut |_| {})?.filter(Value::is_array) {
            mouse(cdp, &place, &["mouseMoved", "mousePressed", "mouseReleased"], &mut |ev| usual.hear(ev))?;
            ask(cdp, "new Promise(ok => setTimeout(ok, 150))", &mut |ev| usual.hear(ev))?;
        }
    }
    let mut fresh = false;
    for (n, (_, c)) in controls.iter().enumerate() {
        if count.pressed >= most || Instant::now() >= until {
            count.past_bound = controls.len() - n;
            break;
        }
        if !fresh { open_page_with_timeout(cdp, url, CALL)?; }
        let at = c["at"].as_str().unwrap_or("");
        let found = on_page(cdp, FIND_JS, at)?.unwrap_or_default();
        let Some(words) = found["words"].as_str() else { count.unseen += 1; fresh = false; continue };
        let mut heard = Heard { usual: usual.asked.clone(), ..Heard::default() };
        let got = press(cdp, at, &found["place"], &mut heard).map_err(|e| format!("{words:?} ({at}) did not come back: {e}"))?;
        count.pressed += 1;
        let fold = c["fold"] == true;
        count.folds += usize::from(fold);
        let left = got.is_none();
        let got = got.unwrap_or_default();
        let did = left || heard.did || got["did"] == true;
        fresh = !did && heard.threw.is_none();
        let (rule, why) = if let Some(threw) = heard.threw {
            ("control-throws", format!("a press throws: {threw}"))
        } else if !did || (got["shut"] == true && !heard.did) {
            ("dead-control", match heard.only_usual {
                Some(asked) => format!("a press does only what a press anywhere on this page does ({asked})"),
                None => if fold { "a press does not open it" } else { "a press does nothing" }.to_owned(),
            })
        } else if got["empty"] == true {
            ("empty-fold", "it opens to nothing".to_owned())
        } else { continue };
        // One finding for the same fault in every row of a list.
        let same = |f: &&mut Value| f["rule"] == rule && f["page"] == path && f["shape"] == c["shape"];
        if let Some(f) = named.iter_mut().find(same) {
            f["times"] = (f["times"].as_u64().unwrap_or(1) + 1).into();
            continue;
        }
        named.push(json!({"rule": rule, "severity": "minor", "page": path, "control": words, "selector": at, "shape": c["shape"], "times": 1, "why": format!("{words:?} ({at}): {why}")}));
    }
    Ok(())
}
