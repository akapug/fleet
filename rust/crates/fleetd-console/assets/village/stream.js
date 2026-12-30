// stream.js — the Commons' realtime layer (Ember's "3rd viz of ongoing toolcalls +
// what's happening between agents"). One EventSource to /api/stream feeds two things:
//   - a live TOOL-CALL TICKER (every agent's tool_use as it lands), and
//   - PRESENCE: per-agent agent_status, aggregated per harness so the village can glow
//     the residents who are currently working.
// All sources are read-only server-side; this file only listens + renders.
import { withPass } from './auth.js';

// Harness tints — match avatars/index.js so a dot/glow reads as the same family.
const HARNESS_HEX = {
  claude: '#d9923e', codex: '#5fa86a', hermes: '#9a6bd0', gemini: '#5b86d4',
};
function hexFor(harness) { return HARNESS_HEX[String(harness || '').toLowerCase()] || '#b9aa90'; }

const WORK_RANK = { working: 3, blocked: 2, idle: 1, done: 1, unknown: 0 };

let _presence = {};            // label -> status (raw, per pane-label)
let _presenceListener = null;  // village hook, called with per-HARNESS aggregate
let _sayListeners = [];        // chat dock hooks, called with each `say` (transcript) event
let _msgListeners = [];        // village hooks, called with each `msg` (bb post) event
let _es = null;

// Register a callback for live chat-transcript events ({kind:'say', role, agent, session, text}).
export function onSay(cb) { if (typeof cb === 'function') _sayListeners.push(cb); }
// Register a callback for live bb-post events ({kind:'msg', sender, conv, intent, seq}) — arcs.
export function onMsg(cb) { if (typeof cb === 'function') _msgListeners.push(cb); }
// Register a callback for each tool-call ({agent, harness, tool}) — the village flickers the
// matching office desk so the bullpen visibly reacts when its team does work.
let _toolListeners = [];
export function onTool(cb) { if (typeof cb === 'function') _toolListeners.push(cb); }

// Aggregate raw per-label presence into a per-harness verdict (working if ANY of that
// family is working). Residents are per-harness on the hub, so this is what they glow by.
function presenceByHarness() {
  const out = {};
  for (const [label, status] of Object.entries(_presence)) {
    const h = harnessOfLabel(label);
    if (WORK_RANK[status] == null) continue;
    if (WORK_RANK[status] >= WORK_RANK[out[h] || 'unknown']) out[h] = status;
  }
  return out;
}
function harnessOfLabel(label) {
  const s = String(label || '').toLowerCase();
  for (const h of ['codex', 'claude', 'hermes', 'gemini']) if (s.includes(h)) return h;
  return s;
}

function notifyPresence() { if (_presenceListener) _presenceListener(presenceByHarness()); }

// --- the ticker -----------------------------------------------------------------------
const MAX_TICKS = 14;
// MCP tool ids are long (mcp__plugin_playwright_playwright__browser_evaluate); show just
// the meaningful verb (the segment after the last `__`), capped.
function prettyTool(name) {
  if (!name) return '?';
  const parts = String(name).split('__');
  const t = parts[parts.length - 1] || String(name);
  return t.length > 22 ? `${t.slice(0, 21)}…` : t;
}
function pushTick(ev) {
  const list = document.getElementById('ticker-list');
  if (!list) return;
  const li = document.createElement('li');
  li.className = 'tick';
  const dot = document.createElement('span');
  dot.className = 'tick-dot';
  dot.style.background = hexFor(ev.harness);
  const who = document.createElement('span');
  who.className = 'tick-who';
  who.textContent = ev.agent || ev.harness || 'someone';
  const tool = document.createElement('span');
  tool.className = 'tick-tool';
  tool.textContent = prettyTool(ev.tool);
  li.appendChild(dot); li.appendChild(who); li.appendChild(tool);
  list.insertBefore(li, list.firstChild);
  // trim + reveal
  while (list.children.length > MAX_TICKS) list.removeChild(list.lastChild);
  requestAnimationFrame(() => li.classList.add('in'));
  const panel = document.getElementById('ticker');
  if (panel) panel.classList.remove('idle');
  // notify the village so it can flicker the agent's office desk (the bullpen reacts to work).
  _toolListeners.forEach((cb) => { try { cb(ev); } catch (_) { /* listener is best-effort */ } });
}

// Let an external realtime source (the ember firehose adapter, ?backend=ember) push
// tool-call rows into the SAME ticker — so the panel shows the whole team's live tool activity,
// not just the local panes. ev = { agent, harness, tool }.
export function pushToolTick(ev) { pushTick(ev || {}); }

// --- wiring ---------------------------------------------------------------------------
export function wireStream(opts) {
  const o = opts || {};
  _presenceListener = o.onPresence || null;

  // Seed presence immediately (so glow is right before the first SSE event).
  fetch('/api/presence', { cache: 'no-store' })
    .then((r) => r.json())
    .then((d) => { _presence = d.presence || {}; notifyPresence(); })
    .catch(() => { /* stream will fill it in */ });

  const stage = typeof document !== 'undefined' ? document.getElementById('village-stage') : null;
  if (stage && stage.dataset && stage.dataset.noStream === '1') return; // console read-only adapter serves no SSE
  if (typeof EventSource === 'undefined') return; // ancient browser: ticker just stays empty
  _es = new EventSource(withPass('/api/stream'));  // EventSource can't set a header -> ?pass= (public mode)

  _es.addEventListener('presence-snapshot', (e) => {
    try { _presence = JSON.parse(e.data) || {}; notifyPresence(); } catch (_) { /* ignore */ }
  });
  _es.addEventListener('presence', (e) => {
    try {
      const ev = JSON.parse(e.data);
      if (ev.agent) { _presence[ev.agent] = ev.status; notifyPresence(); }
    } catch (_) { /* ignore */ }
  });
  _es.addEventListener('tool', (e) => {
    try { pushTick(JSON.parse(e.data)); } catch (_) { /* ignore */ }
  });
  _es.addEventListener('say', (e) => {
    try { const ev = JSON.parse(e.data); _sayListeners.forEach((cb) => cb(ev)); } catch (_) { /* ignore */ }
  });
  _es.addEventListener('msg', (e) => {
    try { const ev = JSON.parse(e.data); _msgListeners.forEach((cb) => cb(ev)); } catch (_) { /* ignore */ }
  });
  // EventSource auto-reconnects (server sends `retry:`); nothing to do on error.
}

export { presenceByHarness };
