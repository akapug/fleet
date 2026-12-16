// The Actuators page's own script: the owner's switches and oversight modes, and the sampler's rate, in place.
// Sent only with a page the loopback listener drew with its token (console.py `_shell`), so the phone's page carries
// none of it. A press posts to this console's own listener, which runs the door's handler for the route (console.py
// `_write`): a switch or mode goes to the resident's one setter (`/api/owner/toggle`), and the rate goes to
// fleetd/ownerweb.py `actuators_route` -> the fleet settings product's one locked writer, so every write is one logged
// settings-changes.jsonl row naming him, and the page reads the change back after it.
(() => {
const key = document.body.dataset.key;
if (!key) return;
const val = s => (document.querySelector(s)?.value || "").trim();
const say = (text, bad) => { const out = document.getElementById('said'); if (out) { out.textContent = text; out.className = bad ? 'said bad' : 'said'; } };
let busy = false;
document.addEventListener('click', async ev => {
  const rateButton = ev.target.closest('button[data-actuators]');
  if (rateButton) {
    if (busy || rateButton.dataset.actuators !== 'rate') return;
    const rate = val('#sample-rate'), because = val('#sample-why');
    if (!/^\d+$/.test(rate) || Number(rate) > 100) { say('A rate is a whole percent, 0 to 100.', true); return; }
    if (!because) { say('Say why: the ledger keeps it.', true); return; }
    busy = true; say('…');
    let ok = false, unknown = false, message = '';
    try {
      const resp = await fetch('/api/owner/actuators', {method: 'POST', headers: {'Content-Type': 'application/json', 'X-Fleet-Page': key}, body: JSON.stringify({action: 'rate', rate: Number(rate), because})});
      const a = await resp.json().catch(() => ({error: 'Outcome UNKNOWN: the console reply was incomplete (' + resp.status + ').', code: 'unknown'}));
      ok = resp.ok && !a.error; unknown = a.code === 'unknown';
      message = ok ? (a.said || 'Saved.') : (a.error || 'Not saved.');
      say(message, !ok);
    } catch (_e) { unknown = true; say('Outcome UNKNOWN: no answer from the console. It may already have saved; check the refreshed page before pressing again.', true); }
    if (ok || unknown) {
      if (ok) { const why = document.getElementById('sample-why'); if (why) why.value = ''; }
      try { if (typeof refresh === 'function') await refresh(); else location.reload(); } catch (_e) { location.reload(); }
      if (message) say(message, !ok);
    }
    busy = false;
    return;
  }
  const b = ev.target.closest('button[data-toggle]');
  if (!b || b.disabled) return;
  const row = b.closest('[data-actuator]');
  const body = {action: b.dataset.toggle, name: row.dataset.actuator, because: 'actuators console switch'};
  if (b.dataset.kind) { body.kind = 'mode'; body.id = row.dataset.actuator; body.action = row.querySelector('select[data-kind="level"]').value; delete body.name; }
  b.disabled = true; say('…');
  let ok = false, unknown = false, message;
  try {
    const resp = await fetch('/api/owner/toggle', {method: 'POST', headers: {'Content-Type': 'application/json', 'X-Fleet-Page': key}, body: JSON.stringify(body)});
    const a = await resp.json().catch(() => ({error: 'Outcome UNKNOWN: incomplete console answer.', code: 'unknown'}));
    ok = resp.ok && !a.error; unknown = a.code === 'unknown'; message = a.said || a.error || 'Saved.'; say(message, !ok);
  } catch (_e) { unknown = true; say('Outcome UNKNOWN: no answer. Read the refreshed page before pressing again.', true); }
  if (ok || unknown) {
    try { if (typeof refresh === 'function') await refresh(); else location.reload(); } catch (_e) { location.reload(); }
    if (message) say(message, !ok);
  }
  b.disabled = false;
});
})();
