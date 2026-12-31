//! The look is the village's own, shipped as it was written (crate::village::CREDIT). This file draws no house, no
//! figure and no walking: it hands the browser the village's entry module and the import map its modules need, so the
//! bytes are asked for here and nowhere else. While `console.village` is off this module is never drawn, and the page
//! asks for no village byte (the tab is not in the menu; `?tab=village` falls back to the first tab).

use crate::http::assets::VILLAGE_AT;
use std::fmt::Write as _;
use crate::render::esc;
use crate::village::CREDIT;

/// The village's entry module, at the address its own files resolve to under [`VILLAGE_AT`].
fn entry() -> String {
    format!("{}/village/village.js", VILLAGE_AT.as_str())
}

/// The shell: the frame the village's own index.html carried, in the console's page. Its ids are the village's, so its
/// files find what they ask for; the console's own chrome stays outside `.vl-stage`.
pub(crate) fn draw(body: &mut String) {
    let credit = esc(CREDIT);
    let _ = write!(
        body,
        r#"<link rel="stylesheet" href="{at}/village/style.css" />
<div class="vl" data-view="village">
<p class="sub">The village of this console, drawn by the village's own files. Read-only: nothing here acts for real.</p>
<div id="village-stage" class="vl-stage" data-no-stream="1" data-no-boxmap="1">
<div id="village-canvas"></div>
<header id="hud"><div id="hud-title"><span>The Pack Commons</span><small id="hud-hub"></small></div>
<div id="hud-clock" title="local time">—</div></header>
<div id="error-ribbon" class="hidden" role="alert"></div>
<aside id="square" class="board hidden"><div class="board-head">the square</div>
<div class="sq-find-wrap"><input id="square-find" type="search" placeholder="Find an agent…" aria-label="Find an agent" autocomplete="off" /></div>
<ul id="square-notices"></ul><div id="square-weather" class="weather"></div></aside>
<aside id="ticker" class="board idle"><div class="board-head">live · tool-calls</div><ul id="ticker-list"></ul></aside>
</div>
<section id="house-panel" class="overlay hidden" aria-hidden="true"><div class="overlay-card">
<button class="overlay-close" data-close="house" aria-label="close">×</button>
<header class="panel-head"><h2 id="panel-name">—</h2><div id="panel-sub" class="panel-sub"></div></header>
<div class="panel-body"><div class="panel-col"><h3>residents</h3><ul id="panel-residents" class="roster"></ul>
<h3>reservations</h3><ul id="panel-reservations" class="reservations"></ul></div>
<div class="panel-col" id="panel-shelf-col"><h3>bookshelf <span id="panel-shelf-count" class="dim"></span></h3>
<ul id="panel-books" class="shelf"></ul></div></div></div></section>
<section id="book-nook" class="overlay hidden" aria-hidden="true"><div class="overlay-card nook-card">
<button class="overlay-close" data-close="book" aria-label="close">×</button>
<header class="panel-head"><h2 id="nook-title">—</h2><div id="nook-sub" class="panel-sub"></div></header>
<iframe id="nook-frame" title="session reading nook" sandbox="allow-same-origin"></iframe></div></section>
<script type="module">
import("{entry}");
import("{at}/village/boxmap.js");
</script>
<p class="sub">{credit}</p>
</div>"#,
        at = VILLAGE_AT.as_str(), entry = entry(),
    );
}

/// The shell is drawn only for a reader whose console has the switch on, and it carries the village's own bytes.
#[cfg(test)]
mod tests {
    use super::*;

    /// The shell asks for the village's own bytes and nothing else: no remote address, and no duplicate importmap
    /// (the single `<script type="importmap">` lives in `render.rs` `<head>`).
    #[test]
    fn the_shell_asks_only_for_the_villages_own_bytes() {
        let mut body = String::new();
        draw(&mut body);
        assert!(body.contains(&entry()), "{body}");
        assert!(body.contains(r#"id="village-canvas""#), "{body}");
        assert!(body.contains(r#"id="village-stage""#), "{body}");
        assert!(!body.contains(r#"type="importmap""#), "single importmap belongs in render.rs <head>: {body}");
        assert!(!body.contains("http://") && !body.contains("https://"), "no external request: {body}");
        assert!(body.len() < 4096, "the shell stays small, the bytes are fetched: {}", body.len());
        assert!(body.contains("The Pack Commons"), "the village's own credit rides on the page: {body}");
    }
}