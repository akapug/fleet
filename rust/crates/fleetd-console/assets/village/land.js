// land.js — the land: one card per box from box-booking's box map (labhome docs/48, hl/308), as plain HTML so it
// needs no WebGL and no imports (the 3D village stays optional; node renders it in the tests). boxmap.js fetches and
// mounts it.
//
// Drawing rules (docs/48): unknown is its own state, never idle or free; maint and research holds are booked, not
// broken; a stale block says its age and why; `projected` is a prediction and is labelled so, beside `now` (measured).

const STATE_LABEL = { up: 'up', maint: 'maint (booked)', asleep: 'asleep', down: 'down', unknown: 'UNKNOWN' };
const BLOCKS = ['hardware', 'vitals', 'booking', 'now', 'projected'];

export const esc = (s) => String(s ?? '').replace(/[&<>"']/g,
  (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

export function age(s) {
  if (s == null) return 'age unknown';
  if (s < 90) return `${s} s old`;
  return s < 5400 ? `${Math.round(s / 60)} min old` : `${Math.round(s / 3600)} h old`;
}

const tok = (v) => (v == null ? '?' : `${v} tok/s`);

// The old source (/api/world houses: nodes.toml + pack) in the box shape. Everything pack cannot say is unknown.
export function fromWorld(world) {
  return (world.houses || []).filter((h) => h.kind !== 'remote').map((h) => {
    const v = h.vitals;
    const state = !v || v.reachable == null ? 'unknown' : v.reachable === false ? 'down' : 'up';
    return {
      id: h.id, state, state_source: 'pack status (degraded fallback)', state_age_s: null,
      vitals: v ? { load: v.load ?? null, ram_free: v.ram_free ?? null } : null,
      serving: [], booking: null, now: null, projected: null,
      unknown: [...(state === 'unknown' ? ['state'] : []), 'serving', 'booking', 'now', 'projected'],
    };
  });
}

function vitalsLine(b) {
  const v = b.vitals;
  if (!v) return '';
  const cardTotal = Object.fromEntries(((b.hardware && b.hardware.cards) || []).map((c) => [c.id, c.vram_gib]));
  const bits = [];
  if (v.load != null) bits.push(`load ${esc(v.load)}`);
  if (v.mem_available_gib != null) bits.push(`${esc(v.mem_available_gib)} GiB free`);
  if (v.ram_free != null) bits.push(`${esc(v.ram_free)} free`);
  Object.entries(v.cards || {}).forEach(([g, c]) => bits.push(
    `${esc(g)} ${esc(c.util_pct ?? '?')}% ${esc(c.vram_used_gib ?? '?')}/${esc(cardTotal[g] ?? '?')} GiB`));
  return bits.length ? `<div class="land-vitals">${bits.join(' · ')} <small>${esc(age(v.age_s))}</small></div>` : '';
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
  return `<article class="land-box state-${st}" data-box="${esc(b.id)}" data-state="${st}">`
    + `<header><b>${esc(b.id)}</b> <span class="land-state">${STATE_LABEL[st]}</span>`
    + ` <small>${esc(b.state_source || 'no source answered')}${b.state_age_s != null ? ` · ${esc(age(b.state_age_s))}` : ''}</small></header>`
    + vitalsLine(b) + servingList(b) + bookingList(b) + nowVsProjected(b)
    + (stale.length ? `<div class="land-stale">last good: ${stale.join('; ')}</div>` : '')
    + ((b.unknown || []).length ? `<div class="land-unknown">unknown: ${b.unknown.map(esc).join(', ')}</div>` : '')
    + '</article>';
}

// The banner: DEGRADED when the box map did not answer; a softer note naming the sources one pass could not read.
export function bannerFor(record, degraded) {
  if (degraded) return { cls: 'degraded', text: `DEGRADED: ${degraded}` };
  const failed = Object.entries((record && record.sources) || {}).filter(([, s]) => !s.ok);
  if (!failed.length) return null;
  return { cls: 'warn', text: `not read this pass: ${failed.map(([k, s]) => `${k} (${s.error})`).join('; ')}; their boxes show the last good values with their age` };
}

export function landHTML(boxes, banner, generated) {
  return (banner ? `<div class="land-banner ${esc(banner.cls)}" role="status">${esc(banner.text)}</div>` : '')
    + (generated ? `<div class="land-generated">box map ${esc(generated)}</div>` : '')
    + (boxes.length ? boxes.map(boxCard).join('') : '<div class="land-unknown">no boxes to draw</div>');
}
