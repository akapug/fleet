// fire's model bridge: ONE request from a cure-a-red to the local model, and its answer.
//
// prior's fire/bridge.mjs drove a whole Agent SDK session (a "step" op, then decide/call/preflight rounds with a
// driver). current's step runner (fire.rs run_step) is one exchange: the request on stdin, the answer on stdout, a
// non-zero exit with the reason on stderr. So this bridge keeps prior's shape (one step, nothing held between steps,
// no hooks, no tools, no session store) and drops the SDK: the cure's context is built before the request, so the
// model reads it in one prompt and answers once.
//
//   in  (stdin, one JSON document)  {"url", "model", "system", "prompt", "max_tokens", "timeout_s"}
//        url: an OpenAI-compatible base (http://host:port, .../v1, or the full .../chat/completions), as
//        console.voice_front_url names it.
//   out (stdout, one JSON line)     {"answer", "model", "prompt_tokens", "completion_tokens", "finish", "ms"}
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
let res;
try {
  res = await fetch(endpoint, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      model: req.model,
      messages: [...(req.system ? [{ role: 'system', content: String(req.system) }] : []), { role: 'user', content: String(req.prompt) }],
      max_tokens: Number(req.max_tokens) || 4096,
      temperature: 0.2,
      stream: false,
    }),
    signal: ctl.signal,
  });
} catch (e) {
  fail(3, endpoint + ' did not answer: ' + String(e?.name === 'AbortError' ? 'timed out' : e?.message || e));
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
}) + '\n');
