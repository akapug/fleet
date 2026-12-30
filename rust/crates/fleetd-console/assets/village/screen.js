// screen.js — the HUB laptop's display, brought ALIVE.
//
// The chassisA chassis (chassis/lenovo-chassisA-p14s.js) builds a screen panel whose
// emissive material is exposed as group.userData.screen.mat. That panel ships with a
// flat, faint phosphor wash — it reads as "powered, but static". This module turns it
// into a REALISTIC, ANIMATED powered-on terminal: a phosphor-green feed showing the
// town's latest CHIEF broadcasts, scrolling, with a blinking cursor, scanlines, vignette
// and a soft bloom. It is the public jumbotron of The Pack Commons.
//
// CONTRACT (dependency-injected — THREE is passed in, no chassis coupling):
//   export function wireScreen(screenMat, THREE) -> { update(notices) }
// The driver calls wireScreen(hubGroup.userData.screen.mat, THREE) ONCE after the hub
// builds, then calls the returned .update(world.square.notices) on each /api/world poll.
//
// HARD LAW (matches the chassis module): NO imports, NO assets, NO fetch/CDN. THREE is a
// param. Pure procedural CanvasTexture. node --check parses cleanly (we never RUN the rAF
// loop or touch the DOM under node — the headless canvas fallback keeps construction safe).

// ---- look palette (the phosphor terminal) -----------------------------------------
const W = 1024, H = 512;            // canvas resolution (2:1, matches a laptop panel-ish ratio)
const BG = '#04120b';               // deep phosphor-black background
const BG2 = '#06180e';              // a hair lighter — radial center, so the tube "glows"
const PHOS = '#46ff9c';             // primary phosphor green (body text)
const PHOS_DIM = '#1f8f55';         // dimmer green (timestamps / chrome)
const PHOS_HOT = '#bdffd9';         // hot green (header + cursor + freshest line)
const AMBER = '#ffd34a';            // a touch of amber for the intent tag (a live feed accent)
const HEADER = 'PACK COMMONS // CHIEF BROADCAST';
const MAX_LINES = 9;                // visible feed lines under the header
const TICK_MS = 140;                // ~7fps scroll/cursor tick (NOT 60fps — dirty-flag driven)

// ---- headless-safe canvas (mirrors the chassis module's makeCanvas) ----------------
// node --check never RUNS this, but a stray construction in a non-DOM context degrades to
// a no-op canvas instead of throwing on a missing `document`.
function makeCanvas(w, h) {
  if (typeof document !== 'undefined' && document.createElement) {
    const c = document.createElement('canvas');
    c.width = w; c.height = h;
    return c;
  }
  const noop = () => {};
  const grad = { addColorStop: noop };
  const ctx = {
    fillStyle: '#000', strokeStyle: '#000', lineWidth: 1, globalAlpha: 1,
    font: '', textAlign: 'left', textBaseline: 'top', shadowColor: '', shadowBlur: 0,
    fillRect: noop, strokeRect: noop, clearRect: noop, beginPath: noop, closePath: noop,
    moveTo: noop, lineTo: noop, arc: noop, arcTo: noop, fill: noop, stroke: noop,
    fillText: noop, save: noop, restore: noop, translate: noop, rotate: noop, scale: noop,
    clip: noop, createLinearGradient: () => grad, createRadialGradient: () => grad,
    measureText: () => ({ width: 0 }),
  };
  return { width: w, height: h, getContext: () => ctx };
}

// rAF that degrades to a no-op under node (the loop never actually runs there).
function raf(fn) {
  if (typeof requestAnimationFrame === 'function') return requestAnimationFrame(fn);
  return 0;
}
function now() {
  return (typeof performance !== 'undefined' && performance.now) ? performance.now() : Date.now();
}

// ---- relative-time formatter ("12s", "4m", "2h", "3d") -----------------------------
// notices carry ts; tolerate epoch-ms, epoch-s, or ISO strings. Unknown => ''.
function relTime(ts) {
  if (ts == null) return '';
  let ms;
  if (typeof ts === 'number') {
    ms = ts < 1e12 ? ts * 1000 : ts; // seconds vs millis heuristic
  } else {
    const t = Date.parse(String(ts));
    if (isNaN(t)) return '';
    ms = t;
  }
  let d = Math.max(0, Date.now() - ms) / 1000; // seconds ago
  if (d < 1) return 'now';
  if (d < 60) return Math.floor(d) + 's';
  if (d < 3600) return Math.floor(d / 60) + 'm';
  if (d < 86400) return Math.floor(d / 3600) + 'h';
  return Math.floor(d / 86400) + 'd';
}

// A notice -> one feed line. sender + intent + relative time. conv tail when room allows.
// Returns { sender, body, age, hot } pieces so the renderer can color them independently.
function lineParts(n) {
  const sender = String(n.sender || 'town').toLowerCase();
  const intent = String(n.intent || n.conv || 'post').replace(/\s+/g, ' ').trim();
  return { sender, intent: intent.slice(0, 64), age: relTime(n.ts) };
}

// chief filter: prefer broadcasts whose sender names the chief seat; if there are none,
// fall back to the freshest few notices as a general town feed (per contract §3).
function selectFeed(notices) {
  const all = Array.isArray(notices) ? notices.filter(Boolean) : [];
  const chief = all.filter((n) => String(n.sender || '').toLowerCase().includes('chief'));
  const src = chief.length ? chief : all;
  // freshest first: prefer seq desc when present, else assume the array is already ordered.
  const ordered = src.slice().sort((a, b) => {
    const sa = typeof a.seq === 'number' ? a.seq : -Infinity;
    const sb = typeof b.seq === 'number' ? b.seq : -Infinity;
    if (sa !== sb) return sb - sa;
    return 0;
  });
  return { rows: ordered.slice(0, MAX_LINES), isChief: chief.length > 0 };
}

// ---- the wiring --------------------------------------------------------------------
export function wireScreen(screenMat, THREE) {
  // Defensive: if the chassis didn't hand us a material (older chassis, headless probe),
  // hand back a harmless no-op so the driver's call site never throws.
  if (!screenMat || !THREE) {
    return { update() {} };
  }

  const cv = makeCanvas(W, H);
  const ctx = cv.getContext('2d');

  const tex = new THREE.CanvasTexture(cv);
  tex.colorSpace = THREE.SRGBColorSpace;
  tex.generateMipmaps = true;
  tex.minFilter = THREE.LinearMipmapLinearFilter;
  tex.magFilter = THREE.LinearFilter;
  tex.anisotropy = 8;
  tex.needsUpdate = true;

  // Drive the panel as a screen: white emissive base, the canvas as the emissive map, a
  // healthy intensity so it reads as a lit display (not a faint wash). emissiveMap is
  // modulated by emissive color, so emissive MUST be white to show the canvas truthfully.
  screenMat.emissive = new THREE.Color(0xffffff);
  screenMat.emissiveMap = tex;
  screenMat.emissiveIntensity = 1.4;
  screenMat.needsUpdate = true;

  // ---- feed state ----
  let rows = [];          // current feed rows ({sender,intent,age})
  let isChief = false;    // header tag: chief vs general town feed
  let scroll = 0;         // smooth scroll offset (pixels), wraps for the marquee feel
  let cursorOn = true;    // blinking cursor phase
  let dirty = true;       // redraw requested (new data, or a scroll/cursor tick)
  let lastTick = now();

  // ---- the paint -------------------------------------------------------------------
  function paint() {
    // 1) background: radial phosphor glow on near-black.
    const rg = ctx.createRadialGradient(W * 0.5, H * 0.42, 40, W * 0.5, H * 0.5, W * 0.62);
    rg.addColorStop(0, BG2);
    rg.addColorStop(1, BG);
    ctx.fillStyle = rg;
    ctx.fillRect(0, 0, W, H);

    // 2) header bar: a brighter strip with the broadcast title + a live "REC" dot.
    ctx.fillStyle = 'rgba(70,255,156,0.10)';
    ctx.fillRect(0, 0, W, 58);
    ctx.fillStyle = 'rgba(70,255,156,0.5)';
    ctx.fillRect(0, 57, W, 2); // underline rule
    ctx.textAlign = 'left';
    ctx.textBaseline = 'middle';
    ctx.font = '700 30px Menlo, Consolas, "DejaVu Sans Mono", monospace';
    ctx.shadowColor = PHOS_HOT;
    ctx.shadowBlur = 12;
    ctx.fillStyle = PHOS_HOT;
    ctx.fillText(HEADER, 26, 30);
    ctx.shadowBlur = 0;
    // a blinking "LIVE" / "TOWN" tag at the right, color-coded by feed source.
    ctx.textAlign = 'right';
    ctx.font = '700 20px Menlo, Consolas, "DejaVu Sans Mono", monospace';
    const tag = isChief ? 'LIVE' : 'TOWN';
    if (cursorOn) {
      ctx.fillStyle = isChief ? '#ff5a4a' : PHOS_DIM;
      ctx.beginPath();
      ctx.arc(W - 96, 30, 7, 0, Math.PI * 2);
      ctx.fill();
    }
    ctx.fillStyle = isChief ? PHOS_HOT : PHOS_DIM;
    ctx.fillText(tag, W - 26, 30);

    // 3) the feed: scrolling lines. Clip to the body region so partial top/bottom lines
    // slide cleanly under the header and off the bottom (the marquee scroll).
    ctx.save();
    ctx.beginPath();
    ctx.rect(0, 62, W, H - 62);
    ctx.clip();
    ctx.textAlign = 'left';
    ctx.textBaseline = 'alphabetic';
    const lineH = 46;
    const topPad = 96;
    const list = rows.length ? rows : [{ sender: 'commons', intent: 'standing by — no broadcasts yet', age: '' }];
    // total scroll travel: one line height per cycle, so the stack drifts upward gently.
    const off = scroll % lineH;
    for (let i = 0; i < list.length; i++) {
      const r = list[i];
      const y = topPad + i * lineH - off;
      if (y < 50 || y > H + lineH) continue;
      const hot = i === 0 && rows.length > 0; // freshest broadcast burns brightest
      // prompt glyph
      ctx.font = '700 26px Menlo, Consolas, "DejaVu Sans Mono", monospace';
      ctx.fillStyle = hot ? PHOS_HOT : PHOS_DIM;
      ctx.fillText('>', 26, y);
      // sender (bracketed, dim-bright)
      ctx.font = '700 26px Menlo, Consolas, "DejaVu Sans Mono", monospace';
      ctx.fillStyle = hot ? PHOS_HOT : PHOS;
      const sender = '[' + r.sender + ']';
      ctx.fillText(sender, 58, y);
      const senderW = ctx.measureText(sender).width;
      // intent body
      ctx.font = '400 26px Menlo, Consolas, "DejaVu Sans Mono", monospace';
      ctx.fillStyle = hot ? PHOS : PHOS_DIM;
      if (hot) { ctx.shadowColor = PHOS; ctx.shadowBlur = 8; }
      const bodyX = 58 + senderW + 16;
      const maxBodyW = W - bodyX - 110; // leave room for the age column on the right
      ctx.fillText(clip(ctx, r.intent, maxBodyW), bodyX, y);
      ctx.shadowBlur = 0;
      // blinking cursor block after the FRESHEST line (the live caret)
      if (hot && cursorOn) {
        const cw = ctx.measureText(clip(ctx, r.intent, maxBodyW)).width;
        ctx.fillStyle = PHOS_HOT;
        ctx.fillRect(bodyX + cw + 6, y - 20, 14, 24);
      }
      // relative time, right-aligned amber accent
      if (r.age) {
        ctx.textAlign = 'right';
        ctx.font = '400 20px Menlo, Consolas, "DejaVu Sans Mono", monospace';
        ctx.fillStyle = hot ? AMBER : PHOS_DIM;
        ctx.fillText(r.age, W - 26, y);
        ctx.textAlign = 'left';
      }
    }
    ctx.restore();

    // 4) scanlines: thin dark horizontal rules across the whole tube (CRT raster).
    ctx.fillStyle = 'rgba(0,0,0,0.22)';
    for (let y = 0; y < H; y += 4) ctx.fillRect(0, y, W, 2);
    // a faint moving "refresh" band (a brighter sweep) for the powered-on shimmer.
    const band = (scroll * 1.7) % (H + 160) - 80;
    const bg = ctx.createLinearGradient(0, band - 80, 0, band + 80);
    bg.addColorStop(0, 'rgba(70,255,156,0)');
    bg.addColorStop(0.5, 'rgba(70,255,156,0.05)');
    bg.addColorStop(1, 'rgba(70,255,156,0)');
    ctx.fillStyle = bg;
    ctx.fillRect(0, band - 80, W, 160);

    // 5) vignette: darken the corners so the panel reads as a curved tube, not a flat fill.
    const vg = ctx.createRadialGradient(W * 0.5, H * 0.5, H * 0.35, W * 0.5, H * 0.5, W * 0.62);
    vg.addColorStop(0, 'rgba(0,0,0,0)');
    vg.addColorStop(1, 'rgba(0,0,0,0.55)');
    ctx.fillStyle = vg;
    ctx.fillRect(0, 0, W, H);

    // 6) a thin inner frame so the "screen" has an edge (reads as glass inside the bezel).
    ctx.strokeStyle = 'rgba(70,255,156,0.18)';
    ctx.lineWidth = 3;
    ctx.strokeRect(6, 6, W - 12, H - 12);

    tex.needsUpdate = true;
  }

  // clip text to a pixel width with an ellipsis (terminal-truncation).
  function clip(c, str, maxW) {
    if (c.measureText(str).width <= maxW) return str;
    let s = str;
    while (s.length > 1 && c.measureText(s + '…').width > maxW) s = s.slice(0, -1);
    return s + '…';
  }

  // ---- the rAF loop: redraw ONLY when dirty, and tick scroll/cursor at ~7fps -------
  // 60fps render is wasteful for a text feed — we gate on a dirty flag + a slow tick.
  function frame() {
    const t = now();
    if (t - lastTick >= TICK_MS) {
      lastTick = t;
      cursorOn = !cursorOn;                 // blink
      if (rows.length > MAX_LINES - 1) {    // only marquee-scroll when the feed overflows
        scroll += 6;
      } else {
        scroll += 1;                        // a gentle shimmer drift even when it fits
      }
      dirty = true;
    }
    if (dirty) {
      dirty = false;
      paint();
    }
    raf(frame);
  }
  raf(frame);

  // ---- the public update: filter to chief broadcasts, mark dirty -------------------
  return {
    update(notices) {
      const feed = selectFeed(notices);
      rows = feed.rows.map(lineParts);
      isChief = feed.isChief;
      scroll = 0;       // reset the marquee on fresh data so the newest line is on top
      dirty = true;     // request a redraw; the rAF loop paints it next frame
    },
  };
}
