// fire's model bridge: ONE request from a cure-a-red to the local model, and its answer.
//
// prior's fire/bridge.mjs drove a whole Agent SDK session (a "step" op, then decide/call/preflight rounds with a
// driver). current's step runner (fire.rs run_step) is one exchange: the request on stdin, the answer on stdout, a
// non-zero exit with the reason on stderr. So this bridge keeps prior's shape (one step, nothing held between steps,
// no hooks, no tools, no session store) and drops the SDK: the cure's context is built before the request, so the
// model reads it in one prompt and answers once.
//
//   in  (stdin, one JSON document)  {"url", "model", "system", "prompt", "max_tokens", "effort", "timeout_s", "again_ms"}
//        effort is the model maker's own level (high, low, none), sent as reasoning_effort.
//        url: an OpenAI-compatible base (http://host:port, .../v1, or the full .../chat/completions), as
//        console.voice_front_url names it.
//   out (stdout, one JSON line)     {"answer", "model", "prompt_tokens", "completion_tokens", "finish", "ms", "thought"}
//        thought is the end of the endpoint's reasoning_content when the answer is empty (all of it went to thinking).
//        model is the endpoint's own word for what answered, null when it names none; never the name asked for.
//   exit 2: the request is malformed; 3: the endpoint did not answer; 4: it answered an error or no JSON.

const fail = (code, why) => { process.stderr.write('bridge: ' + why + '\n'); process.exit(code); };

let body = '';
for await (const chunk of process.stdin) body += chunk;
let req;
try { req = JSON.parse(body); } catch (e) { fail(2, 'the request is not JSON: ' + e.message); }
const base = String(req.url || '').trim().replace(/\/+$/, '');
if (!/^https?:\/\/[^\s]+$/.test(base)) fail(2, 'the request names no http(s) url: ' + JSON.stringify(req.url ?? null));
if (!req.model || !req.prompt) fail(2, 'the request names no model or no prompt');
const endpoint = /\/chat\/completions$/.test(base) ? base : /\/v1$/.test(base) ? base + '/chat/completions' : base + '/v1/chat/completions';

const started = Date.now();
const ctl = new AbortController();
const timer = setTimeout(() => ctl.abort(), Math.max(1, Number(req.timeout_s) || 240) * 1000);
const sent = JSON.stringify({
  model: req.model,
  messages: [...(req.system ? [{ role: 'system', content: String(req.system) }] : []), { role: 'user', content: String(req.prompt) }],
  max_tokens: Number(req.max_tokens) || 4096,
  // The maker's own sampling, by whether the model thinks.
  ...(req.effort === 'none' ? { temperature: 0.7, top_p: 0.8, top_k: 20 } : { temperature: 1.0, top_p: 0.95, top_k: 20 }),
  stream: false,
  ...(req.effort ? { reasoning_effort: String(req.effort) } : {}),
});
// A model server that restarts drops its connections for under a minute: asked again for that long, then it is down.
let res;
for (let left = 6; !res; left--) {
  try {
    res = await fetch(endpoint, { method: 'POST', headers: { 'content-type': 'application/json' }, body: sent, signal: ctl.signal });
  } catch (e) {
    const late = ctl.signal.aborted;
    if (late || left <= 1) fail(3, endpoint + ' did not answer: ' + String(late ? 'timed out' : e?.message || e));
    await new Promise((go) => setTimeout(go, Number(req.again_ms) || 10000));
  }
}
const text = await res.text();
clearTimeout(timer);
if (!res.ok) fail(4, endpoint + ' answered ' + res.status + ': ' + text.slice(0, 600));
let doc;
try { doc = JSON.parse(text); } catch { fail(4, endpoint + ' answered no JSON: ' + text.slice(0, 300)); }
const choice = (doc.choices || [])[0] || {};
process.stdout.write(JSON.stringify({
  answer: String(choice.message?.content ?? ''),
  model: doc.model ?? null,
  prompt_tokens: doc.usage?.prompt_tokens ?? null,
  completion_tokens: doc.usage?.completion_tokens ?? null,
  finish: choice.finish_reason ?? null,
  ms: Date.now() - started,
  ...(choice.message?.content ? {} : { thought: String(choice.message?.reasoning_content ?? '').slice(-6000) }),
}) + '\n');
