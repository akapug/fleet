//! The hands every browser test presses with: `browser_tests.rs` over made-up data, and fleetd-front's console_presses.rs over a real front.

use super::*;

/// The answer the page shows, once it shows one: its words, and whether it calls them a refusal.
const ANSWER: &str = "(() => { const o = [...document.querySelectorAll('form.press output,.press-said,#said')].find(o => !['', '…'].includes(o.textContent.trim())); \
    if (!o) return null; const c = o.cloneNode(true); c.querySelectorAll('details').forEach(d => d.remove()); return {said: c.textContent.trim(), bad: o.classList.contains('bad')}; })()";

/// How long one step in the browser may take.
pub const STEP: Duration = Duration::from_secs(30);

/// Told past libtest's capture before the stop in [Page::launch_with] or the early return in [Page::has_browser_or_skip]:
/// the landing engine takes this line (SKIPPED in scripts/land-tests-cargo) as "this box cannot tell it", never as a red
/// or a pass. Uses `listed_name` when given (holds under `--test-threads=1` where libtest runs on `"main"`), else the thread name.
pub(super) fn no_browser_here_named(listed_name: Option<&str>) {
    let thread = std::thread::current();
    if let Some(test) = listed_name.or_else(|| thread.name()) {
        fleetd_infra::not_run_here!(test, "needs a headless browser");
    }
}

pub(super) fn no_browser_here() { no_browser_here_named(None); }

/// One headless browser and the page it shows, driven as a person does it: its own mouse, its own keys.
pub struct Page {
    pub(super) cdp: CdpClient,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) port: u16,
    pub(super) _browser: BrowserGuard,
}

impl Page {
    pub fn has_browser_or_skip(listed_name: &str) -> bool {
        if find_browser_binary(None).is_some() {
            return true;
        }
        no_browser_here_named(Some(listed_name));
        false
    }

    /// None on a host with no headless browser, named on stderr. In a fab job that is an error: a skip there reads as a pass.
    pub fn launch(test: &str) -> Option<Self> { Self::launch_with(test, &[]) }

    /// As `launch`, with more browser switches.
    pub fn launch_with(test: &str, extra: &[&str]) -> Option<Self> {
        let Some((bin, _)) = find_browser_binary(None) else {
            no_browser_here();
            assert!(std::env::var_os("FAB_JOB_ID").is_none(), "NOT RUN: {test}: this box has no headless browser; ask for one by its build: fab test --require browser=NAME (fab nodes --json lists them)");
            eprintln!("SKIPPED: {test} — no headless chromium binary on this host");
            return None;
        };
        let (browser, port) = spawn_headless_chromium(&bin, extra).expect("spawn headless chromium");
        let mut page = Self { cdp: CdpClient::connect(port, &cdp_page_ws_path(port).unwrap()).unwrap(), port, _browser: browser };
        page.begin();
        Some(page)
    }

    fn begin(&mut self) {
        for domain in ["Page.enable", "Runtime.enable", "Network.enable"] { self.call(domain, json!({})); }
        self.call("Emulation.setFocusEmulationEnabled", json!({"enabled": true}));
    }

    pub fn call(&mut self, method: &str, params: Value) -> Value {
        self.cdp.call(method, params, STEP, &mut |_| {}).unwrap_or_else(|e| panic!("{e}"))
    }

    /// Hold back every request whose address carries `needle`, until [Self::release] is called.
    pub fn hold(&mut self, needle: &str) {
        self.cdp.hold = Some(needle.to_owned());
        // Only the one address is paused, so nothing else on the page waits on us.
        self.call("Fetch.enable", json!({"patterns": [{"urlPattern": format!("*{needle}*"), "requestStage": "Request"}]}));
        // Answer what the browser paused while this call waited, or nothing else would move.
        self.call("Runtime.evaluate", json!({"expression": "1", "returnByValue": true}));
    }

    /// Let what [Self::hold] held go on, and stop holding.
    pub fn release(&mut self) {
        if self.cdp.hold.take().is_none() { return; }
        let ids = std::mem::take(&mut self.cdp.paused);
        self.call("Fetch.disable", json!({}));
        for id in ids {
            self.cdp.send("Fetch.continueRequest", json!({"requestId": id})).unwrap_or_else(|e| panic!("{e}"));
        }
    }

    pub fn size(&mut self, width: u32, height: u32) {
        self.call("Emulation.setDeviceMetricsOverride", json!({"width": width, "height": height, "deviceScaleFactor": 1, "mobile": width < 768}));
    }

    pub fn open(&mut self, url: &str) {
        let st = open_page(&mut self.cdp, url).unwrap_or_else(|e| panic!("open_page({url}): {e}"));
        assert_eq!((st.status, st.page_errors), (200, 0), "{url}: HTTP status and script errors");
        // A page with a table or an agents grid dresses it from console_table.js after load, and the dressing moves
        // rows under the pointer, so a press begun before it lands can miss what it aimed at. Wait for its mark,
        // or for a page that has nothing to dress.
        assert!(self.within(STEP, "document.documentElement.dataset.tables || !document.querySelector('main table,main .agh')"), "{url}: tables dressed");
    }

    /// The value of a script expression; a promise is awaited.
    pub fn js(&mut self, expression: &str) -> Value {
        let got = self.call("Runtime.evaluate", json!({"expression": expression, "returnByValue": true, "awaitPromise": true}));
        assert!(got.get("exceptionDetails").is_none(), "{expression}: {got}");
        got["result"]["value"].clone()
    }

    pub fn is(&mut self, expression: &str) -> bool {
        self.js(&format!("!!({expression})")) == json!(true)
    }

    /// Whether `expression` comes true in one of the frames the page draws within `patience`. The page itself looks, frame by
    /// frame; a page that leaves for another while it looks is asked again there.
    pub fn within(&mut self, patience: Duration, expression: &str) -> bool {
        const MOVES: usize = 20;
        let look = format!(
            "new Promise(ok => {{ const from = performance.now(); const look = () => {{ let seen = false; try {{ seen = !!({expression}); }} catch {{}} \
             if (seen || performance.now() - from > {}) ok(seen); else requestAnimationFrame(look); }}; look(); }})",
            patience.as_millis()
        );
        for _ in 0..MOVES {
            let asked = self.cdp.call("Runtime.evaluate", json!({"expression": look, "returnByValue": true, "awaitPromise": true}), patience + STEP, &mut |_| {});
            match asked {
                Ok(got) if got.get("exceptionDetails").is_none() => return got["result"]["value"] == json!(true),
                _ => {}
            }
        }
        false
    }

    pub fn type_text(&mut self, text: &str) {
        self.call("Input.insertText", json!({"text": text}));
    }

    /// Move the mouse to the middle of the first element `selector` names, and press it when asked. False: no such element in sight.
    pub fn mouse(&mut self, selector: &str, click: bool) -> bool {
        let at = self.js(&format!("(() => {{ const e = document.querySelector({}); if (!e) return null; e.scrollIntoView({{block: 'nearest'}}); const r = e.getBoundingClientRect(); return r.width && r.height ? [r.x + r.width / 2, r.y + Math.min(r.height / 2, 20)] : null; }})()", json!(selector)));
        let Some(at) = at.as_array() else { return false };
        let kinds: &[&str] = if click { &["mouseMoved", "mousePressed", "mouseReleased"] } else { &["mouseMoved"] };
        for kind in kinds {
            self.call("Input.dispatchMouseEvent", json!({"type": kind, "x": at[0], "y": at[1], "button": if *kind == "mouseMoved" { "none" } else { "left" }, "clickCount": 1}));
        }
        true
    }

    /// Press the button that reads `word` among those `scope` names, through the small form it may open first, with `typed` in the
    /// form's fields. What the page answers, and whether it calls that a refusal; an error says why no answer came.
    pub fn press_button(&mut self, scope: &str, word: &str, typed: &[(&str, &str)]) -> Result<(String, bool), String> {
        let find = |scope: &str, word: &str| format!("(() => {{ document.querySelectorAll('[data-toy]').forEach(e => delete e.dataset.toy); \
            const b = [...document.querySelectorAll({})].find(b => b.textContent.trim() === {}); if (!b) return false; b.dataset.toy = 1; const d = b.closest('details'); if (d) d.open = true; return true; }})()", json!(scope), json!(word));
        if !self.is(&find(scope, word)) { return Err("no such button on the page".into()); }
        if self.is("document.querySelector('[data-toy]').matches('[data-act]:not([data-act=dm])')") {
            if !self.mouse("[data-toy]", true) || !self.within(STEP, "document.querySelector('form.ask')") { return Err("the press opens nothing".into()); }
            let go = self.js("document.querySelector('form.ask button[data-busy]').textContent");
            if !self.is(&find("form.ask button[data-busy]", go.as_str().unwrap_or(""))) { return Err("its form has no button".into()); }
        }
        for (field, text) in typed {
            let typing = self.js(&format!("(() => {{ const f = document.querySelector('[data-toy]').form.elements[{}]; f.focus(); if (f.options) f.value = {}; else f.select(); return !f.options; }})()", json!(field), json!(text)));
            if typing == true { self.type_text(text); }
        }
        if !self.mouse("[data-toy]", true) { return Err("the button cannot be pressed".into()); }
        // The door gives the agents' command two minutes at most.
        if !self.within(Duration::from_secs(130), ANSWER) { return Err("the page says nothing".into()); }
        let answer = self.js(ANSWER);
        Ok((answer["said"].as_str().unwrap_or("").to_owned(), answer["bad"] == true))
    }
}

/// What the console's own browser tests do with `Page` and internal test helpers.
impl Page {
    /// Open another tab in the same browser and close this one: what the browser keeps is still there, what the tab kept is gone.
    pub fn another_tab(&mut self) {
        let old = self.call("Target.getTargetInfo", json!({}))["targetInfo"]["targetId"].clone();
        let new = self.call("Target.createTarget", json!({"url": "about:blank"}))["targetId"].as_str().unwrap().to_owned();
        self.cdp = CdpClient::connect(self.port, &format!("/devtools/page/{new}")).unwrap();
        self.begin();
        self.call("Target.closeTarget", json!({"targetId": old}));
    }

    pub fn press(&mut self, key: &str, code: u32) {
        let mut down = json!({"type": "keyDown", "key": key, "code": key, "windowsVirtualKeyCode": code});
        if key == "Enter" { down["text"] = json!("\r"); }
        self.call("Input.dispatchKeyEvent", down);
        self.call("Input.dispatchKeyEvent", json!({"type": "keyUp", "key": key, "code": key, "windowsVirtualKeyCode": code}));
    }

    /// Words as wide as a phone sets them. A machine without Arial or its twin draws in a wider face, whose lines break earlier:
    /// the same page was 2,068 px high on one node and 2,751 on another. 41.03 em is this sentence in Arial.
    pub fn as_wide_as_arial(&mut self) {
        self.js("(() => { const t = 'The gate ran on two machines and both agree with the reading of this morning, 0123456789.', c = document.createElement('canvas').getContext('2d'); \
            c.font = '100px ' + getComputedStyle(document.body).fontFamily; const s = document.createElement('style'); \
            s.textContent = '*{letter-spacing:' + ((41.03 - c.measureText(t).width / 100) / t.length).toFixed(4) + 'em}'; document.head.append(s); })()");
    }

    pub fn picture(&mut self, path: &Path) {
        let got = self.call("Page.captureScreenshot", json!({"format": "png"}));
        let bytes = fleetd_infra::crypto::base64_decode(got["data"].as_str().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    /// Run `console_follow::presses::press_pages` using this launched browser (test-support only).
    pub fn press_pages(
        self,
        port: u16,
        width: u32,
        paths: &[&str],
        a_page: Option<usize>,
        whole: Option<Duration>,
        findings: &mut Vec<Value>,
    ) -> Value {
        let mut bound = presses::Bound::default();
        if let Some(n) = a_page { bound.a_page = n; }
        if let Some(d) = whole { bound.whole = d; }
        presses::press_pages(Ok((self._browser, self.port)), port, width, paths, bound, findings)
    }
}

/// Forward to `Console::serve_in_turn` for `tests/browser_tests.rs` (test-support only).
pub fn serve_in_turn(
    console: &crate::Console,
    stream: &mut crate::TlsStream,
    addr: SocketAddr,
    listener: crate::ListenerKind,
    stop: &std::sync::atomic::AtomicBool,
    port: u16,
) -> std::io::Result<()> {
    console.serve_in_turn(stream, addr, listener, stop, port)
}

/// Forward to `render::draw_page` for `tests/browser_tests.rs` (test-support only).
pub fn draw_page(
    page: &crate::Page,
    data: &crate::backing::PageData,
    query: &Map<String, Value>,
    write: bool,
    door: Option<&str>,
    settings: &crate::ConsoleSettings,
    signed_in: bool,
) -> Option<String> {
    crate::render::draw_page(page, data, query, write, door, settings, signed_in)
}
