// boxmap.js — mounts the land board (land.js) and keeps it fresh. The houses come from box-booking's box map at
// /box-map.json (same origin; the Commons server serves it read-only). While that does not answer, the board falls
// back to /api/world's houses (nodes.toml + pack status) under a visible DEGRADED banner. Plain DOM, its own module
// script: the board works when WebGL (the 3D village) does not.
import { withPass } from './auth.js';
import { landHTML, fromWorld, bannerFor } from './land.js';

// box-booking writes the map every 30 min; the board re-reads it this often (?landpoll=<ms> overrides).
const LAND_POLL_MS_DEFAULT = 60000;
const LAND_OPEN_KEY = 'commons-land-open';

async function getJSON(url) {
  const r = await fetch(url, { cache: 'no-store' });
  if (!r.ok) {
    const j = await r.json().catch(() => ({}));
    throw new Error(`${url}: HTTP ${r.status}${j.error ? ' - ' + j.error : ''}`);
  }
  return r.json();
}

async function read() {
  const stage = typeof document !== 'undefined' ? document.getElementById('village-stage') : null;
  if (stage && stage.dataset && stage.dataset.noBoxmap === '1') {
    try {
      const w = await getJSON('/api/world');
      return { boxes: fromWorld(w), banner: null, generated: w.generated };
    } catch (e2) {
      return { boxes: [], banner: bannerFor(null, `/api/world did not answer (${e2.message})`), generated: null };
    }
  }
  try {
    const m = await getJSON(withPass('/box-map.json'));
    return { boxes: m.boxes || [], banner: bannerFor(m, null), generated: m.generated };
  } catch (e) {
    const why = `the box map did not answer (${e.message}); showing nodes.toml + pack status, with no booking, serving or projections`;
    try {
      const w = await getJSON('/api/world');
      return { boxes: fromWorld(w), banner: bannerFor(null, why), generated: w.generated };
    } catch (e2) {
      return { boxes: [], banner: bannerFor(null, `${why}; /api/world did not answer either (${e2.message})`), generated: null };
    }
  }
}

function mount() {
  const stage = document.getElementById('village-stage') || document.body;
  const board = document.createElement('aside');
  board.id = 'land';
  board.className = 'board';
  board.setAttribute('aria-label', 'the land: every box, its state, serving, booking, now and projected');
  board.innerHTML = '<div class="board-head"><span>the land · box map</span>'
    + '<button class="board-x" id="land-close" aria-label="hide the land">×</button></div><div id="land-body">…</div>';
  const toggle = document.createElement('button');
  toggle.id = 'land-toggle';
  toggle.title = 'the land: every box from the box map (2D)';
  toggle.textContent = '▦ land';
  const show = (open) => {
    board.classList.toggle('hidden', !open);
    try { localStorage.setItem(LAND_OPEN_KEY, open ? '1' : '0'); } catch (e) { /* private mode: just toggle */ }
  };
  toggle.addEventListener('click', () => show(board.classList.contains('hidden')));
  board.querySelector('#land-close').addEventListener('click', () => show(false));
  (document.getElementById('hud') || stage).appendChild(toggle);
  stage.appendChild(board);
  let open = true;
  try {
    const stored = localStorage.getItem(LAND_OPEN_KEY);
    open = stored !== '0';
    if (open && stored !== '1' && (stage.clientWidth || window.innerWidth) < 560) open = false;
  } catch (e) { /* default open */ }
  // Mount reflects the state WITHOUT persisting it — a phone-width default-close must not
  // stick as an explicit '0' for the viewer's next wide visit (only real toggles write).
  board.classList.toggle('hidden', !open);
  return board.querySelector('#land-body');
}

async function refresh(body) {
  const { boxes, banner, generated } = await read();
  body.innerHTML = landHTML(boxes, banner, generated);
}

if (typeof document !== 'undefined') {
  const body = mount();
  const poll = Number(new URLSearchParams(location.search).get('landpoll')) || LAND_POLL_MS_DEFAULT;
  refresh(body);
  setInterval(() => refresh(body), poll);
}
