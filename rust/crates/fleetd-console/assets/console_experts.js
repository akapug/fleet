(() => {
const key = document.body.dataset.key;
if (!key) return;
const say = (text, bad) => { const out = document.getElementById('said'); if (out) { out.textContent = text; out.className = bad ? 'said bad' : 'said'; } };
let busy = false;
document.addEventListener('click', async ev => {
  const b = ev.target.closest('button[data-expert-action]');
  if (!b || b.disabled || busy) return;
  const body = {action: b.dataset.expertAction, topic: b.dataset.expertTopic || ''};
  if (body.action === 'ask') {
    const input = b.closest('.expert-ask')?.querySelector('input[name="question"]');
    body.question = (input?.value || '').trim();
    if (!body.question) { say('Write the question first.', true); return; }
  }
  const sentence = b.dataset.agentConfirm || '';
  if (sentence && typeof window.confirm === 'function' && !window.confirm(sentence)) return;
  busy = true; b.disabled = true; say('…');
  let ok = false, unknown = false, message = '';
  try {
    const resp = await fetch('/api/owner/experts', {method: 'POST', headers: {'Content-Type': 'application/json', 'X-Fleet-Page': key}, body: JSON.stringify(body)});
    const a = await resp.json().catch(() => ({error: 'The answer was cut off, so it is not known whether this was done. Look here again before pressing twice.', code: 'unknown'}));
    ok = resp.ok && !a.error; unknown = a.code === 'unknown';
    message = ok ? (a.said || 'Done.') : (a.error || 'Not done.');
    say(message, !ok);
  } catch (_e) { unknown = true; message = 'No answer from fleet, so it is not known whether this was done. Look here again before pressing twice.'; say(message, true); }
  if (ok || unknown) {
    try { if (typeof refresh === 'function') await refresh(); else location.reload(); } catch (_e) { location.reload(); }
    if (message) say(message, !ok);
  }
  b.disabled = false; busy = false;
});
})();
