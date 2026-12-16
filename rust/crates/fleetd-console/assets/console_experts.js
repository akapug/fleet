// The Experts page's own script: ask, open, expire now and rebuild, each after its confirm sentence, in place.
// Sent only with a page the loopback listener drew with its token (console.py `_shell`). A press posts to this console's own
// listener, which runs the door's handler (fleetd/ownerweb.py `experts_route`): the `fleet expert` verb itself, run as him
// and receipted, so the page and the CLI never diverge. The sentence each press confirms is the button's data-agent-confirm,
// the same words an agent reads off the page.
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
    const a = await resp.json().catch(() => ({error: 'Outcome UNKNOWN: the console reply was incomplete (' + resp.status + ').', code: 'unknown'}));
    ok = resp.ok && !a.error; unknown = a.code === 'unknown';
    message = ok ? (a.said || 'Done.') : (a.error || 'Not done.');
    say(message, !ok);
  } catch (_e) { unknown = true; message = 'Outcome UNKNOWN: no answer from the console. Read the refreshed page before pressing again.'; say(message, true); }
  if (ok || unknown) {
    try { if (typeof refresh === 'function') await refresh(); else location.reload(); } catch (_e) { location.reload(); }
    if (message) say(message, !ok);
  }
  b.disabled = false; busy = false;
});
})();
