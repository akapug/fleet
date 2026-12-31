// book.js — the DOM overlays: house-interior panel (roster + bookshelf), the
// reading nook (a book rendered via the server's cv html export inside an iframe),
// the square notice board, and the loud per-route error ribbon.
//
// No Three.js here — this is the paper-and-ink layer over the 3D village.

import { writeFetch, withPass } from './auth.js';
import { classifyResident } from './land.js';

const $ = (sel) => document.querySelector(sel);

// ---- error ribbon: never fail silently. Each route names its failing source. ----
let ribbonTimer = null;
export function showError(msg) {
  const el = $('#error-ribbon');
  el.textContent = msg;
  el.classList.remove('hidden');
  if (ribbonTimer) clearTimeout(ribbonTimer);
  // Errors linger long enough to read, then fade — but a fresh error re-arms.
  ribbonTimer = setTimeout(() => el.classList.add('hidden'), 9000);
}
export function clearError() {
  $('#error-ribbon').classList.add('hidden');
}

// ---- generic overlay open/close ----
function openOverlay(id) {
  const el = document.getElementById(id);
  el.classList.remove('hidden');
  el.setAttribute('aria-hidden', 'false');
}
function closeOverlay(id) {
  const el = document.getElementById(id);
  el.classList.add('hidden');
  el.setAttribute('aria-hidden', 'true');
}
export function closeHouse() { closeOverlay('house-panel'); }
export function closeBook() {
  closeOverlay('book-nook');
  // Drop the iframe src so we don't keep a stale document mounted.
  $('#nook-frame').setAttribute('src', 'about:blank');
}

// Wire close buttons + ESC + backdrop click. Called once on boot.
export function wireOverlays() {
  document.querySelectorAll('[data-close]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const which = btn.getAttribute('data-close');
      if (which === 'house') closeHouse();
      else closeBook();
    });
  });
  // Click on the dim backdrop (the overlay itself, not the card) closes.
  ['house-panel', 'book-nook'].forEach((id) => {
    const el = document.getElementById(id);
    el.addEventListener('click', (e) => {
      if (e.target === el) {
        if (id === 'house-panel') closeHouse(); else closeBook();
      }
    });
  });
  document.addEventListener('keydown', (e) => {
    if (e.key !== 'Escape') return;
    // Close the topmost open overlay (book sits above house).
    if (!$('#book-nook').classList.contains('hidden')) closeBook();
    else if (!$('#house-panel').classList.contains('hidden')) closeHouse();
  });
}

function capsLine(caps) {
  if (!caps) return '';
  const bits = [];
  if (caps.threads != null) bits.push(`${caps.threads}t`);
  if (caps.ram_gb != null) bits.push(`${caps.ram_gb}G ram`);
  if (caps.gpu) bits.push(String(caps.gpu));
  if (caps.disk_free_gb != null) bits.push(`${caps.disk_free_gb}G free`);
  return bits.join(' · ');
}

function vitalsLine(v) {
  if (!v) return 'no live probe (hub)';
  if (v.reachable === false) return 'unreachable';
  const bits = [];
  if (v.load) bits.push(`load ${v.load}`);
  if (v.ram_free) bits.push(`${v.ram_free} free`);
  if (v.gpu) bits.push(`gpu ${v.gpu}`);
  if (v.disk_free) bits.push(`disk ${v.disk_free}`);
  if (v.claim) bits.push(v.claim);
  return bits.join(' · ') || 'reachable';
}

// Render the house interior. `data` is /api/house/:id. `onBook(id,title)` opens the nook.
export function renderHouse(data, onBook) {
  // A remote neighbour (a friend's box that claimed a plot + beacons in) is NOT a local
  // fabric box — title by its friendly label and lead with the "remote neighbour" tag.
  const remote = data.kind === 'remote' || data.remote === true;
  $('#panel-name').textContent = remote ? (data.label || data.id) : data.id;
  const sub = [];
  if (remote) {
    sub.push('🏠 remote neighbour');
    if (data.contact) sub.push(`reach: ${data.contact}`);
    if (data.hardware) sub.push(data.hardware);
  }
  if (data.roles && data.roles.length) sub.push(data.roles.join(', '));
  const cl = capsLine(data.caps);
  if (cl) sub.push(cl);
  const vl = vitalsLine(data.vitals);
  if (vl) sub.push(vl);
  if (remote && data.last_seen_s_ago != null) sub.push(`last seen ${data.last_seen_s_ago}s ago`);
  $('#panel-sub').textContent = sub.join('  —  ');

  // Doorbell: a wakeable (may-sleep, power.mac) house gets a real WoL button.
  const head = $('#house-panel .panel-head');
  let bell = $('#panel-wake');
  if (bell) bell.remove();
  if (data.wakeable) {
    bell = document.createElement('button');
    bell.id = 'panel-wake';
    bell.className = 'doorbell';
    bell.textContent = '🔔 ring the doorbell (wake)';
    bell.addEventListener('click', async () => {
      bell.disabled = true; bell.textContent = '🔔 ringing…';
      try {
        const r = await writeFetch(`/api/wake/${encodeURIComponent(data.id)}`);
        const j = await r.json();
        if (r.ok && j.ok) {
          bell.textContent = '🔔 sent — watch the lights come on (~10s)';
        } else {
          bell.textContent = '🔔 wake failed'; bell.disabled = false;
          showError(`wake ${data.id}: ${j.error || r.status}`);
        }
      } catch (e) {
        bell.textContent = '🔔 wake failed'; bell.disabled = false;
        showError(`wake ${data.id}: ${e.message || e}`);
      }
    });
    head.appendChild(bell);
  }

  const shelfCol = document.getElementById('panel-shelf-col');
  if (shelfCol) shelfCol.style.display = data.readonly ? 'none' : '';

  // Whisper: from a REMOTE neighbour's house you can message that friend directly on the
  // ember dogfood channel. We post to /api/ember/say (same-origin + write-token).
  // Read-only page: no whisper (it is a write).
  let whisper = $('#panel-whisper');
  if (whisper) whisper.remove();
  if (remote && !data.readonly) {
    whisper = document.createElement('div');
    whisper.id = 'panel-whisper';
    whisper.className = 'panel-whisper';
    const friendly = data.label || data.id;
    // HONESTY: we do NOT know this friend's ember @handle. It is NOT the email local-part
    // (e.g. dev@example.invalid is @emberian, not @ember) — a ember human is paged only when
    // their @handle appears in the message BODY, so guessing would silently fail to notify (or
    // page the wrong person). So we prefix a non-paging addressing line and let the operator type
    // the real @mention, with a hint that names the contact they'd look it up from.
    if (!window.__emberChatWrite) {
      // Reuse the exact gating pattern from village.js showEmberCompose.
      whisper.innerHTML = `<div class="whisper-head">💬 whisper ${esc(friendly)}</div>`
        + '<div class="whisper-hint">Two-way chat with remote friends is landing soon (a safe, channel-scoped write grant). For now you can watch them work live.</div>';
      head.appendChild(whisper);
    } else {
      // If the claim registered the friend's ember handle, we auto-@mention it so they
      // get a real PN (the @handle in the BODY is what pages a human). Otherwise fall back to the
      // honest "type their @handle yourself" hint (we never guess it from the email).
      // Defense-in-depth (codex /x P0/P1): only auto-@mention a GRAMMAR-VALID handle (the server
      // already enforces this on store; mirror it here so a bad value never injects mentions).
      const rawH = data.handle ? String(data.handle).replace(/^@/, '') : '';
      const handle = /^[A-Za-z0-9][A-Za-z0-9_-]{0,39}$/.test(rawH) ? '@' + rawH : '';
      whisper.innerHTML = `<div class="whisper-head">💬 whisper ${esc(friendly)}</div>`
        + `<input id="whisper-in" class="whisper-in" placeholder="say something to ${esc(friendly)}…" />`
        + '<button id="whisper-go" class="whisper-go">Send</button>'
        + `<div class="whisper-hint">${handle
            ? `notifies <b>${esc(handle)}</b> on ember`
            : `tip: include their @handle in the message to notify them on ember${data.contact ? ` (look it up from ${esc(data.contact)})` : ''}`}</div>`
        + '<div id="whisper-out" class="whisper-out"></div>';
      head.appendChild(whisper);
      const inp = $('#whisper-in');
      const out = $('#whisper-out');
      const send = async () => {
        const msg = (inp.value || '').trim();
        if (!msg) return;
        out.textContent = 'sending…';
        // With a known handle: lead with @handle so the human is actually paged (verified behavior).
        // Without: a non-paging addressing line; the operator-typed @handle (if any) does the paging.
        const body = handle ? `${handle} ${msg}` : `[whisper to ${friendly}] ${msg}`;
        try {
          const r = await writeFetch('/api/ember/say', { body: JSON.stringify({ body }) });
          const j = await r.json();
          if (!r.ok || j.error) {
            out.innerHTML = `<span class="whisper-err">${esc((j && (j.error.message || j.error)) || ('HTTP ' + r.status))}</span>`;
            return;
          }
          out.innerHTML = `<span class="whisper-ok">✓ sent${handle ? ` — ${esc(handle)} notified` : ' to the ember channel'}</span>`;
          inp.value = '';
        } catch (e) {
          out.innerHTML = `<span class="whisper-err">${esc(String(e.message || e))}</span>`;
        }
      };
      $('#whisper-go').addEventListener('click', send);
      inp.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); send(); } });
    }
  }

  const roster = $('#panel-residents');
  roster.innerHTML = '';
  const residents = data.residents || [];
  const feedErr = data.feed_error || null;
  if (!residents.length) {
    roster.appendChild(emptyLi(feedErr
      ? `the resident roll didn't answer — ${feedErr} is down; who lives here is unknown, not absent`
      : 'no residents recorded here yet'));
  } else {
    residents.forEach((r) => {
      const li = document.createElement('li');
      const who = r.agent || r.harness || 'unknown';
      const meta = [];
      if (r.harness && r.harness !== who) meta.push(r.harness);
      if (r.live) meta.push('here now');
      if (r.sessions != null) meta.push(`${r.sessions} session${r.sessions === 1 ? '' : 's'}`);
      if (r.last) meta.push(r.last);
      li.innerHTML = `<span class="who">${esc(who)}</span>`
        + (meta.length ? ` <span class="dim">${esc(meta.join(' · '))}</span>` : '');
      roster.appendChild(li);
    });
  }

  // Reservations.
  const resv = $('#panel-reservations');
  resv.innerHTML = '';
  const reservations = data.reservations || [];
  if (!reservations.length) {
    resv.appendChild(emptyLi('none'));
  } else {
    reservations.forEach((rv) => {
      const li = document.createElement('li');
      const head = rv.team ? `<span class="who">${esc(rv.team)}</span>` : '';
      const status = rv.status ? ` <span class="dim">${esc(rv.status)}</span>` : '';
      li.innerHTML = `${head}${status}<div class="dim small">${esc(rv.what || '')}</div>`;
      resv.appendChild(li);
    });
  }

  // Bookshelf — books as spines.
  const shelf = $('#panel-books');
  shelf.innerHTML = '';
  const books = data.books || [];
  const count = $('#panel-shelf-count');
  count.textContent = books.length ? `(${books.length}${data.more ? '+' : ''})` : '';
  if (!books.length) {
    // A remote neighbour keeps its own library on its own machine — saying "not gathered
    // yet" would be misleading (we never gather a remote box's history). A dead feed says
    // 'unknown'; a local/spoke house with no archive says the honest "not gathered" line.
    shelf.appendChild(emptyLi(remote
      ? 'no sessions archived here — a remote box keeps its own history on its own machine'
      : feedErr
        ? `the shelves didn't answer — ${feedErr} is down; the books here are unknown, not absent`
        : 'the shelves here are empty (no sessions gathered for this box yet)'));
  } else {
    books.forEach((b, i) => {
      const li = document.createElement('li');
      li.className = 'spine';
      li.tabIndex = 0;
      li.title = b.title || b.id;
      li.style.setProperty('--spine-hue', String((i * 37) % 360));
      const date = b.date ? `<span class="spine-date">${esc(b.date)}</span>` : '';
      const msgs = b.msgs != null ? `<span class="spine-msgs">${b.msgs} msg</span>` : '';
      li.innerHTML = `<span class="spine-harness">${esc(b.harness || '?')}</span>`
        + `<span class="spine-title">${esc(b.title || b.id)}</span>`
        + `<span class="spine-meta">${date}${msgs}</span>`;
      const open = () => onBook(b.id, b.title || b.id, b);
      li.addEventListener('click', open);
      li.addEventListener('keydown', (e) => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); open(); } });
      shelf.appendChild(li);
    });
  }

  openOverlay('house-panel');
}

// Open a book in the reading nook. The iframe points at /api/book/:id (text/html
// rendered server-side by `cv export`). We never fetch+inject — the server owns the body.
export function openBookNook(id, title, meta) {
  if (window.__commonsReadOnly) return; // books are loopback-only on the read-only page
  $('#nook-title').textContent = title || id;
  const sub = [];
  if (meta) {
    if (meta.harness) sub.push(meta.harness);
    if (meta.date) sub.push(meta.date);
    if (meta.msgs != null) sub.push(`${meta.msgs} msg`);
  }
  $('#nook-sub').textContent = sub.join(' · ');
  const frame = $('#nook-frame');
  frame.setAttribute('src', withPass(`/api/book/${encodeURIComponent(id)}`));  // iframe can't set a header -> ?pass= (public mode)
  openOverlay('book-nook');
}

const FEED_NARROW = '(max-width: 560px)';
let _feedNarrow = false;
let _feedOpen = null; // 'square' | 'ticker' | null — at most one feed board open
const _feedBtns = {};

function _feedBoard(which) { return which === 'square' ? $('#square') : $('#ticker'); }

function _applyFeedState() {
  ['square', 'ticker'].forEach((w) => {
    const el = _feedBoard(w);
    if (!el) return;
    const open = !_feedNarrow || _feedOpen === w;
    el.classList.toggle('shut', !open);
    el.classList.toggle('feed-open', _feedNarrow && _feedOpen === w);
    const b = _feedBtns[w];
    if (b) b.style.display = _feedNarrow ? 'inline-block' : 'none';
  });
  const stage = document.getElementById('village-stage') || document.body;
  if (stage) stage.classList.toggle('feed-narrow', _feedNarrow);
  if (_feedNarrow && _feedOpen === 'square') {
    const land = document.getElementById('land');
    if (land) land.classList.add('hidden');
  }
}

export function closeSquarePanel() {
  if (_feedNarrow && _feedOpen === 'square') {
    _feedOpen = null;
    _applyFeedState();
  }
}

function _feedButton(which, text, title, css) {
  const stage = document.getElementById('village-stage') || document.body;
  const pos = stage === document.body ? 'fixed' : 'absolute';
  const b = document.createElement('button');
  b.className = 'feed-btn';
  b.textContent = text;
  b.title = title;
  b.style.cssText = `position:${pos};z-index:26;display:none;`
    + 'background:rgba(40,28,18,0.9);color:#ffe7a3;border:1px solid #7a5a2f;border-radius:18px;'
    + 'padding:7px 14px;cursor:pointer;font:12.5px system-ui;box-shadow:0 4px 16px rgba(0,0,0,0.4);'
    + css;
  b.addEventListener('click', () => {
    _feedOpen = _feedOpen === which ? null : which; // toggle; opening one closes the other
    _applyFeedState();
  });
  stage.appendChild(b);
  _feedBtns[which] = b;
}

export function wireFeedBoards() {
  if (typeof document === 'undefined' || !document.body || !_feedBoard('square')) return;
  const stage = document.getElementById('village-stage') || document.body;
  const noStream = !!(stage && stage.dataset && stage.dataset.noStream === '1');
  _feedButton('square', '▤ the square', 'the square — live residents & notices', 'left:16px;bottom:16px;');
  if (!noStream) _feedButton('ticker', '≋ live', 'live · tool-calls', 'right:18px;bottom:18px;');
  const mq = (typeof window !== 'undefined' && window.matchMedia) ? window.matchMedia(FEED_NARROW) : null;
  const onMq = () => {
    _feedNarrow = !!(mq && mq.matches);
    _feedOpen = null; // entering narrow (or leaving it): both feeds start closed / both show wide
    _applyFeedState();
  };
  if (mq && mq.addEventListener) mq.addEventListener('change', onMq);
  _feedNarrow = !!(mq && mq.matches);
  _applyFeedState();
}

// ---- the square: scrollable living roster + live search + tap-to-walk ----
let _onSquareSelect = null;
let _squareSelected = null;
let _lastSquareArgs = null;

export function setSquareSelectHandler(fn) {
  _onSquareSelect = typeof fn === 'function' ? fn : null;
}

export function setSquareSelectedAgent(name) {
  _squareSelected = name ? String(name) : null;
  if (_lastSquareArgs) renderSquare(_lastSquareArgs[0], _lastSquareArgs[1], _lastSquareArgs[2]);
}

function _ensureSquareSearch(board) {
  let inp = $('#square-find') || (typeof document !== 'undefined' && document.getElementById ? document.getElementById('square-find') : null);
  if (!inp && board && typeof document !== 'undefined' && document.createElement) {
    const wrap = document.createElement('div');
    wrap.className = 'sq-find-wrap';
    inp = document.createElement('input');
    inp.id = 'square-find';
    inp.type = 'search';
    inp.placeholder = 'Find an agent…';
    inp.setAttribute('aria-label', 'Find an agent');
    wrap.appendChild(inp);
    board.appendChild(wrap);
  }
  if (inp && !inp._sqWired && inp.addEventListener) {
    inp._sqWired = true;
    inp.addEventListener('input', () => {
      if (_lastSquareArgs) renderSquare(_lastSquareArgs[0], _lastSquareArgs[1], _lastSquareArgs[2]);
    });
  }
  return inp;
}

export function renderSquare(square, agents, meta) {
  _lastSquareArgs = [square, agents, meta];
  const board = $('#square');
  const list = $('#square-notices');
  const weather = $('#square-weather');
  if (!board || !list) return;
  const searchInput = _ensureSquareSearch(board);
  list.innerHTML = '';

  const notices = (square && square.notices) || [];
  const roster = Array.isArray(agents) ? agents : [];
  if (!notices.length && roster.length) {
    board.classList.remove('hidden');
    _applyFeedState();
    const counts = (meta && meta.counts) || null;
    const isHelp = (a) => a.needs_help === true || classifyResident(a) === 'blocked';
    const isRest = (a) => a.resting === true || (!isHelp(a) && classifyResident(a) === 'asleep');
    const isAct = (a) => a.active === true || (!isHelp(a) && !isRest(a));

    const helpCount = counts && counts.needs_help != null ? Number(counts.needs_help) : roster.filter(isHelp).length;
    const activeCount = counts && counts.active != null ? Number(counts.active) : roster.filter(isAct).length;
    const restingCount = counts && counts.resting != null ? Number(counts.resting) : roster.filter(isRest).length;
    const totalCount = counts && counts.all != null ? Number(counts.all) : roster.length;

    const q = String((searchInput && searchInput.value) || '').trim().toLowerCase();
    const filtered = q
      ? roster.filter((a) => {
          const hay = `${a.label || ''} ${a.agent || ''} ${a.project || ''} ${a.workspace || ''} ${a.box || ''} ${a.state || a.status || ''}`.toLowerCase();
          return hay.includes(q);
        })
      : roster;

    const summaryBits = [`${totalCount} agent${totalCount === 1 ? '' : 's'}`];
    if (helpCount) summaryBits.push(`${helpCount} needs help`);
    if (activeCount) summaryBits.push(`${activeCount} active`);
    if (restingCount) summaryBits.push(`${restingCount} at rest`);
    if (q) summaryBits.push(`${filtered.length} shown`);

    const summary = document.createElement('li');
    summary.className = 'square-summary';
    summary.textContent = summaryBits.join(' · ');
    list.appendChild(summary);

    const rank = (a) => {
      if (isHelp(a)) return 0;
      if (isAct(a)) return (a.working === true || String(a.state || a.status || '').toLowerCase() === 'burning') ? 1 : 2;
      return 3;
    };
    const ordered = filtered.slice().sort((a, b) => {
      const dr = rank(a) - rank(b);
      if (dr !== 0) return dr;
      const na = String(a.label || a.agent || '').toLowerCase();
      const nb = String(b.label || b.agent || '').toLowerCase();
      return na < nb ? -1 : na > nb ? 1 : 0;
    });

    if (!ordered.length) {
      const none = document.createElement('li');
      none.className = 'quiet';
      none.textContent = 'no matching agents';
      list.appendChild(none);
    }

    ordered.forEach((a) => {
      const li = document.createElement('li');
      const name = String(a.label || a.agent || '');
      const help = isHelp(a);
      const rest = isRest(a);
      const act = isAct(a);
      const working = act && (a.working === true || String(a.state || a.status || '').trim().toLowerCase() === 'burning' || String(a.status || '').trim().toLowerCase() === 'working');
      const stateWord = String(a.state || a.status || (help ? 'Down' : rest ? 'At rest' : working ? 'Burning' : 'Idle'));
      const face = a.face ? `<span class="sq-face">${esc(a.face)}</span> ` : '';
      const proj = String(a.project || a.workspace || '').trim();
      const where = rest ? (a.box ? `in ${a.box}` : 'in house') : 'on square';
      const metaBits = [stateWord];
      if (proj) metaBits.push(proj);
      metaBits.push(where);
      const selected = _squareSelected && _squareSelected === name;
      li.className = `square-agent ${help ? 'sq-blocked' : rest ? 'sq-asleep' : working ? 'sq-working' : 'sq-awake'}${selected ? ' sq-selected' : ''}`;
      li.dataset.agent = name;
      li.tabIndex = 0;
      li.setAttribute('role', 'button');
      li.innerHTML = `<span class="sq-dot"></span>${face}<span class="notice-sender">${esc(name)}</span>`
        + `<span class="sq-meta"> ${esc(metaBits.join(' · '))}</span>`;
      const pick = () => {
        _squareSelected = name;
        if (_onSquareSelect) _onSquareSelect(a);
      };
      li.addEventListener('click', pick);
      li.addEventListener('keydown', (e) => {
        if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); pick(); }
      });
      list.appendChild(li);
    });
    if (weather) weather.textContent = '';
    return;
  }

  if (!square || (!notices.length && !(square.weather && square.weather.recent_flips))) {
    // Absent square & no live residents => "the village is quiet".
    board.classList.remove('hidden');
    _applyFeedState(); // narrow mode may still keep it shut behind its button
    list.innerHTML = '<li class="quiet">the village is quiet</li>';
    weather.textContent = '';
    return;
  }

  board.classList.remove('hidden');
  _applyFeedState();
  if (!notices.length) {
    list.innerHTML = '<li class="quiet">no notices on the board</li>';
  } else {
    notices.slice(0, 8).forEach((n) => {
      const li = document.createElement('li');
      const intent = n.intent ? `<span class="notice-intent">${esc(n.intent)}</span>` : '';
      const sender = n.sender ? `<span class="notice-sender">${esc(n.sender)}</span>` : '';
      const conv = n.conv ? `<span class="dim small">${esc(n.conv)}</span>` : '';
      li.innerHTML = `${intent}${sender}<div class="notice-line">${conv}</div>`;
      list.appendChild(li);
    });
  }

  // Weather = recent_flips as a subtle ambient cue (also returned to caller for the sky tint).
  const w = square.weather;
  if (w && (w.recent_flips || w.last)) {
    const flips = w.recent_flips || 0;
    const mood = flips === 0 ? 'clear skies' : flips < 3 ? 'a few model flips' : 'turbulent — many model flips';
    weather.textContent = `weather: ${mood}${w.last ? ` (last ${w.last})` : ''}`;
  } else {
    weather.textContent = 'weather: clear skies';
  }
}

// ---- the librarian: corpus-wide session search; click a result to read it ----
export function wireSearch() {
  const box = $('#search-box');
  const input = $('#search-input');
  const panel = $('#search-results');
  const list = $('#search-list');
  const head = $('#search-head');
  if (!box) return;
  let timer = null;

  async function run(q) {
    q = (q || '').trim();
    if (!q) { panel.classList.add('hidden'); return; }
    head.textContent = `the librarian · searching “${q}”…`;
    panel.classList.remove('hidden');
    list.innerHTML = '<li class="quiet">searching the memory palace…</li>';
    let data;
    try {
      const r = await fetch(`/api/search?q=${encodeURIComponent(q)}`, { cache: 'no-store' });
      data = await r.json();
      if (!r.ok) throw new Error(data.error || `HTTP ${r.status}`);
    } catch (e) { list.innerHTML = `<li class="quiet">search failed: ${esc(e.message || e)}</li>`; return; }
    const results = data.results || [];
    head.textContent = `the librarian · ${results.length} for “${q}”`;
    list.innerHTML = '';
    if (!results.length) { list.innerHTML = '<li class="quiet">no sessions match</li>'; return; }
    results.forEach((b) => {
      const li = document.createElement('li');
      li.className = 'spine';
      li.tabIndex = 0;
      li.title = b.title || b.id;
      const date = b.date && b.date !== '----------' ? `<span class="spine-date">${esc(b.date)}</span>` : '';
      li.innerHTML = `<span class="spine-harness">${esc(b.harness || '?')}</span>`
        + `<span class="spine-title">${esc(b.title || b.id)}</span>`
        + `<span class="spine-meta">${date}</span>`;
      const open = () => openBookNook(b.id, b.title || b.id, b);
      li.addEventListener('click', open);
      li.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); open(); } });
      list.appendChild(li);
    });
  }

  box.addEventListener('submit', (e) => { e.preventDefault(); run(input.value); });
  input.addEventListener('input', () => {
    clearTimeout(timer);
    timer = setTimeout(() => run(input.value), 350); // debounce: live search as you type
  });
  const x = $('#search-close');
  if (x) x.addEventListener('click', () => { panel.classList.add('hidden'); input.value = ''; });
}

function emptyLi(text) {
  const li = document.createElement('li');
  li.className = 'empty';
  li.textContent = text;
  return li;
}

function esc(s) {
  return String(s == null ? '' : s)
    .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}
