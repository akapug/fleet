(() => {
const key = document.body.dataset.key;
if (!key) return;
const val = s => (document.querySelector(s)?.value || "").trim();
// The answer stands where he pressed: `by` names that place, so it is found again after the page is read again.
let by = '';
const say = (text, bad) => { const out = document.getElementById('said'); if (!out) return; out.textContent = text; out.className = bad ? 'said bad' : 'said'; document.querySelector(by)?.append(out); out.scrollIntoView({block: 'nearest'}); };
let busy = false;
document.addEventListener('click', async ev => {
  const rateButton = ev.target.closest('button[data-actuators]');
  if (rateButton) {
    if (busy || rateButton.dataset.actuators !== 'rate') return;
    by = '.sampling';
    const rate = val('#sample-rate'), because = val('#sample-why');
    if (!/^\d+$/.test(rate) || Number(rate) > 100) { say('A rate is a whole percent, 0 to 100.', true); return; }
    if (!because) { say('Say why: the ledger keeps it.', true); return; }
    busy = true; say('…');
    let ok = false, unknown = false, message = '';
    try {
      const resp = await fetch('/api/owner/actuators', {method: 'POST', headers: {'Content-Type': 'application/json', 'X-Fleet-Page': key}, body: JSON.stringify({action: 'rate', rate: Number(rate), because})});
      const a = await resp.json().catch(() => ({error: 'The answer was cut off, so it is not known whether this was done. Look here again before pressing twice.', code: 'unknown'}));
      ok = resp.ok && !a.error; unknown = a.code === 'unknown';
      message = ok ? (a.said || 'Saved.') : (a.error || 'Not saved.');
      say(message, !ok);
    } catch (_e) { unknown = true; message = 'No answer from fleet, so it is not known whether this was done. Look here again before pressing twice.'; say(message, true); }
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
  by = `[data-actuator="${CSS.escape(row.dataset.actuator)}"] td:last-child`;
  const body = {action: b.dataset.toggle, name: row.dataset.actuator, because: 'actuators console switch'};
  b.disabled = true; say('…');
  let ok = false, unknown = false, message;
  try {
    const resp = await fetch('/api/owner/toggle', {method: 'POST', headers: {'Content-Type': 'application/json', 'X-Fleet-Page': key}, body: JSON.stringify(body)});
    const a = await resp.json().catch(() => ({error: 'The answer was cut off, so it is not known whether this was done. Look here again before pressing twice.', code: 'unknown'}));
    ok = resp.ok && !a.error; unknown = a.code === 'unknown'; message = a.said || a.error || 'Saved.'; say(message, !ok);
  } catch (_e) { unknown = true; message = 'No answer from fleet, so it is not known whether this was done. Look here again before pressing twice.'; say(message, true); }
  if (ok || unknown) {
    try { if (typeof refresh === 'function') await refresh(); else location.reload(); } catch (_e) { location.reload(); }
    if (message) say(message, !ok);
  }
  b.disabled = false;
});
})();
