// land.js — the land: one card per box from box-booking's box map (labhome docs/48, hl/308), as plain HTML so it
// needs no WebGL and no imports (the 3D village stays optional; node renders it in the tests). boxmap.js fetches and
// mounts it.
//
// Drawing rules (docs/48): unknown is its own state, never idle or free; maint and research holds are booked, not
// broken; a stale block says its age and why; `projected` is a prediction and is labelled so, beside `now` (measured).

const STATE_LABEL = { up: 'up', quiet: 'quiet', maint: 'maint (booked)', asleep: 'quiet', down: 'down', unknown: 'unknown' };
const BLOCKS = ['hardware', 'vitals', 'booking', 'now', 'projected'];

const BLOCKED_STATUSES = new Set([
  'blocked', 'crashed', 'stuck', 'walled', 'down', 'deaf', 'error', 'lost', 'unreachable', 'cut off', 'cutoff', 'gone', 'failed',
]);
const ASLEEP_STATUSES = new Set([
  'at rest', 'asleep', 'sleeping', 'quiet', 'resting', 'paused', 'parked', 'off', 'stopped',
  'unattended', 'saved only', 'not started', 'not read', 'unknown',
]);

// Classify a resident/agent record into 'blocked' (needs help) | 'awake' (active) | 'asleep' (resting).
// Exact Agents-page flags (`needs_help`, `active`, `resting`) win when present; `Not read` / `Unknown`
// rest quietly and are never mislabeled as blocked.
export function classifyResident(r) {
  if (!r || typeof r !== 'object') return 'asleep';
  const raw = String(r.state ?? r.status ?? '').trim().toLowerCase();
  if (r.needs_help === true || r.blocked === true || BLOCKED_STATUSES.has(raw)) return 'blocked';
  if (r.resting === true) return 'asleep';
  if (r.active === true || r.working === true || r.awake === true) return 'awake';
  if (ASLEEP_STATUSES.has(raw)) return 'asleep';
  if (r.active === false || r.awake === false) {
    if (raw === '' || raw === 'idle') return 'asleep';
    return 'blocked';
  }
  if (raw === '' || raw === 'burning' || raw === 'working' || raw === 'idle' || raw === 'awake' || raw === 'active' || raw === 'running' || raw === 'restarting') {
    return 'awake';
  }
  return 'asleep';
}

export const esc = (s) => String(s ?? '').replace(/[&<>"']/g,
  (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

export function age(s) {
  if (s == null) return '';
  if (s < 90) return `${s} s ago`;
  return s < 5400 ? `${Math.round(s / 60)} min ago` : `${Math.round(s / 3600)} h ago`;
}

const tok = (v) => (v == null ? '?' : `${v} tok/s`);

// Plain-language machine summary from /api/world houses: name, plain status (up / quiet / down / unknown),
// resident counts, and simple load / free RAM when present. No internal fallback jargon.
// Drawing rule: a machine whose vitals were not read (vitals == null) is always 'unknown', never 'quiet'.
export function fromWorld(world) {
  return (world.houses || []).filter((h) => h.kind !== 'remote').map((h) => {
    const v = h.vitals;
    const blocked = Number(h.needs_help_count ?? h.blocked_count ?? 0);
    const awake = Number(h.active_count ?? h.awake_count ?? 0);
    const asleep = Number(h.resting_count ?? h.asleep_count ?? 0);
    const residents = Number(h.residents_count || 0);
    let state = 'unknown';
    if (v != null) {
      if (v.reachable === false) {
        state = 'down';
      } else if (v.reachable === true) {
        state = (awake > 0 || (v.load != null && Number(v.load) >= 0.5)) ? 'up' : 'quiet';
      } else if (v.load != null) {
        state = (awake > 0 || Number(v.load) >= 0.5) ? 'up' : 'quiet';
      }
    }
    return {
      id: h.id,
      state,
      state_source: null,
      state_age_s: null,
      residents_count: residents,
      needs_help_count: blocked,
      active_count: awake,
      resting_count: asleep,
      blocked_count: blocked,
      awake_count: awake,
      asleep_count: asleep,
      vitals: v ? { load: v.load ?? null, ram_free: v.ram_free ?? null, disk_free: v.disk_free ?? null } : null,
      serving: [], booking: null, now: null, projected: null,
      unknown: [],
    };
  });
}

function vitalsLine(b) {
  const v = b.vitals;
  if (!v) return '';
  const cardTotal = Object.fromEntries(((b.hardware && b.hardware.cards) || []).map((c) => [c.id, c.vram_gib]));
  const bits = [];
  if (v.load != null) bits.push(`load ${esc(v.load)}`);
  if (v.mem_available_gib != null) bits.push(`${esc(v.mem_available_gib)} GiB RAM free`);
  if (v.ram_free != null) bits.push(`${esc(v.ram_free)} RAM free`);
  if (v.disk_free != null) bits.push(`${esc(v.disk_free)} disk free`);
  Object.entries(v.cards || {}).forEach(([g, c]) => bits.push(
    `${esc(g)} ${esc(c.util_pct ?? '?')}% ${esc(c.vram_used_gib ?? '?')}/${esc(cardTotal[g] ?? '?')} GiB`));
  const when = v.age_s != null ? ` <small>${esc(age(v.age_s))}</small>` : '';
  return bits.length ? `<div class="land-vitals">${bits.join(' · ')}${when}</div>` : '';
}

function residentsLine(b) {
  const help = Number(b.needs_help_count ?? b.blocked_count ?? 0);
  const active = Number(b.active_count ?? b.awake_count ?? 0);
  const resting = Number(b.resting_count ?? b.asleep_count ?? 0);
  const total = Number(b.residents_count || 0);
  if (!total) return '';
  const parts = [];
  if (help) parts.push(`${help} needs help`);
  if (active) parts.push(`${active} active`);
  if (resting) parts.push(`${resting} at rest`);
  if (!parts.length) parts.push(`${total} agent${total === 1 ? '' : 's'}`);
  return `<div class="land-residents">${esc(parts.join(' · '))}</div>`;
}

function servingList(b) {
  const rows = (b.serving || []).map((x) => `<li class="health-${esc(x.health)}">${esc(x.name)} :${esc(x.port)} `
    + `<span class="land-purpose">${esc(x.purpose)}</span> ${esc(x.health)}</li>`);
  return rows.length ? `<ul class="land-serving">${rows.join('')}</ul>` : '';
}

function bookingList(b) {
  const res = (b.booking && b.booking.resources) || {};
  const rows = Object.entries(res).map(([r, list]) => {
    if (!list.length) return `<li class="purpose-unknown">${esc(r)}: UNKNOWN</li>`;
    const top = list[0].purpose;
    const cell = list.map((x) => `${esc(x.purpose)}${x.holder ? ` (${esc(x.holder)})` : ''}`
      + (x.until ? ` until ${esc(x.until)}` : '')).join('; ');
    return `<li class="purpose-${esc(top)}">${esc(r)}: ${cell}</li>`;
  });
  return rows.length ? `<ul class="land-booking">${rows.join('')}</ul>` : '';
}

function nowVsProjected(b) {
  const now = (b.now && b.now.purposes) || {};
  const pr = (b.projected && b.projected.purposes) || {};
  const rows = [...new Set([...Object.keys(now), ...Object.keys(pr)])].map((p) => {
    const n = now[p];
    const q = pr[p];
    const m = n ? `now ${tok(n.tok_s)} ${esc(n.model)}/${esc(n.engine)} <small>(${esc(n.evidence)})</small>` : 'now: none measured';
    const f = q ? `projected ${tok(q.predicted_tok_s)} ${esc(q.model)}/${esc(q.engine)} <small>(prediction)</small>`
      + (q.bar_tok_s != null ? ` · bar ${esc(q.bar_tok_s)}` : '') : 'projected: none';
    return `<li><b>${esc(p)}</b>: ${m} · ${f}${modelRows(n, q)}</li>`;
  });
  return rows.length ? `<ul class="land-now">${rows.join('')}</ul>` : '';
}

// One line per model (docs/48 `models`), opportunity first as the record orders it: the projected rows, then models
// measured on the box that the planner does not project.
function modelRows(n, q) {
  const now = Object.fromEntries(((n && n.models) || []).map((x) => [x.model, x]));
  const proj = (q && q.models) || [];
  const status = (x) => esc((x.quality && x.quality.status) || 'UNKNOWN');
  const rows = proj.map((x) => `<li class="quality-${status(x)}">${esc(x.model)}/${esc(x.engine)} · quality ${status(x)} · `
    + `now ${x.now_tok_s != null ? tok(x.now_tok_s) : 'none'} · projected ${tok(x.predicted_tok_s)}`
    + (x.gap_tok_s != null ? ` (gap ${esc(x.gap_tok_s)})` : '')
    + (x.last_lever ? ` · last lever: ${esc(x.last_lever.lever)}` : '')
    + (x.blocker ? ` · blocker: ${esc(x.blocker)}` : '') + '</li>');
  const seen = new Set(proj.map((x) => x.model));
  Object.values(now).filter((x) => !seen.has(x.model)).forEach((x) => rows.push(
    `<li class="quality-${status(x)}">${esc(x.model)}/${esc(x.engine)} · quality ${status(x)} · now ${tok(x.tok_s)} · projected: none</li>`));
  return rows.length ? `<ul class="land-models">${rows.join('')}</ul>` : '';
}

export function boxCard(b) {
  const st = STATE_LABEL[b.state] ? b.state : 'unknown';
  const stale = BLOCKS.filter((k) => b[k] && b[k].stale)
    .map((k) => `${esc(k)} ${esc(age(b[k].age_s))} (${esc(b[k].stale)})`);
  const sourceBits = [];
  if (b.state_source) sourceBits.push(b.state_source);
  if (b.state_age_s != null) sourceBits.push(age(b.state_age_s));
  const sourceHtml = sourceBits.length ? ` <small>${esc(sourceBits.join(' · '))}</small>` : '';
  return `<article class="land-box state-${st}" data-box="${esc(b.id)}" data-state="${st}">`
    + `<header><b>${esc(b.id)}</b> <span class="land-state">${STATE_LABEL[st]}</span>${sourceHtml}</header>`
    + residentsLine(b) + vitalsLine(b) + servingList(b) + bookingList(b) + nowVsProjected(b)
    + (stale.length ? `<div class="land-stale">last good: ${stale.join('; ')}</div>` : '')
    + ((b.unknown || []).length ? `<div class="land-unknown">unknown: ${b.unknown.map(esc).join(', ')}</div>` : '')
    + '</article>';
}

// The banner: DEGRADED when the box map did not answer; a softer note naming the sources one pass could not read.
export function bannerFor(record, degraded) {
  if (degraded) return { cls: 'degraded', text: `Note: ${degraded}` };
  const failed = Object.entries((record && record.sources) || {}).filter(([, s]) => !s.ok);
  if (!failed.length) return null;
  return { cls: 'warn', text: `not read this pass: ${failed.map(([k, s]) => `${k} (${s.error})`).join('; ')}; their boxes show the last good values with their age` };
}

export function landHTML(boxes, banner, generated) {
  const genText = typeof generated === 'number'
    ? new Date(generated * 1000).toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' })
    : generated;
  return (banner ? `<div class="land-banner ${esc(banner.cls)}" role="status">${esc(banner.text)}</div>` : '')
    + (genText ? `<div class="land-generated">updated ${esc(genText)}</div>` : '')
    + (boxes.length ? boxes.map(boxCard).join('') : '<div class="land-unknown">no machines to show</div>');
}
