// auth.js — the write-token helper. The Commons is read-mostly; the two write routes
// (/api/wake, /api/say) require a per-server-start token delivered to the same-origin page
// via /api/auth (which sends NO wildcard CORS, so a cross-origin page can't read it). This
// closes the CSRF-into-live-agents hole (codex xrev P0). All writes go through writeFetch().
let _token = null;
let _pending = null;
let _readonly = false; // server says this page is read-only (non-loopback caller / public mode)

// PUBLIC/funnel mode: the server gates every /api/* request on a public pass (header X-Commons-Pass
// or ?pass=<token>). The join link is https://<funnel-host>/?pass=<token>. On first load we read it
// off the URL and persist it to sessionStorage (so it survives in-app navigation without re-keying
// the URL); thereafter every /api/* fetch carries it as a header, and non-fetch URLs (SSE, the book
// iframe) get ?pass= appended via withPass(). In trusted mode there's no ?pass= and no stored pass,
// so getPass() is '' and every wrapper below is a no-op — behavior is identical to before.
function _capturePass() {
  try {
    const p = new URLSearchParams(window.location.search).get('pass');
    if (p) sessionStorage.setItem('commonsPass', p);
    return sessionStorage.getItem('commonsPass') || '';
  } catch (e) { return ''; }
}
const _pass = _capturePass();

export function getPass() { return _pass; }

// The server flags a read-only page (any caller that isn't loopback, or public mode) by
// answering /api/auth with {token:null, readonly:true} and /api/world + /api/house/* with
// readonly:true. Writes are refused server-side regardless; this lets the UI hide them.
export function isReadOnly() { return _readonly; }

// Append ?pass= to a same-origin URL that can't carry a header (EventSource, iframe src, asset).
export function withPass(url) {
  if (!_pass) return url;
  return url + (url.includes('?') ? '&' : '?') + 'pass=' + encodeURIComponent(_pass);
}

// Install a global fetch interceptor: stamp X-Commons-Pass on every same-origin /api/* request so
// the existing bare fetch('/api/...') calls scattered across the app need no edits. Idempotent.
if (_pass && typeof window !== 'undefined' && !window.__commonsPassWrap) {
  window.__commonsPassWrap = true;
  const _origFetch = window.fetch.bind(window);
  window.fetch = function (input, init) {
    try {
      const url = typeof input === 'string' ? input : (input && input.url) || '';
      // only same-origin /api/* (a relative '/api/..' or an absolute same-origin one)
      const path = url.startsWith('/') ? url : (url.startsWith(window.location.origin) ? url.slice(window.location.origin.length) : '');
      if (path.startsWith('/api/')) {
        const o = init || {};
        const h = new Headers(o.headers || (typeof input !== 'string' && input.headers) || {});
        if (!h.has('X-Commons-Pass')) h.set('X-Commons-Pass', _pass);
        return _origFetch(input, { ...o, headers: h });
      }
    } catch (e) { /* fall through to a plain fetch */ }
    return _origFetch(input, init);
  };
}

function getToken() {
  if (_token) return Promise.resolve(_token);
  if (!_pending) {
    _pending = fetch('/api/auth', { cache: 'no-store' })
      .then((r) => r.json())
      .then((d) => { _token = d.token || null; _readonly = !!d.readonly; return _token; })
      .catch(() => null);
  }
  return _pending;
}

// Clear the cached token so the next write refetches a fresh one. The write token rotates on
// every server start (intentional CSRF defense — it must match the CURRENT start), so a tab that
// stays open across a server restart/deploy holds a stale token and every write 403s until the
// user hard-reloads. _resetToken() lets writeFetch self-heal on that exact 403 (see below).
function _resetToken() { _token = null; _pending = null; }

// Was a 403 specifically the rotating write-token (stale across a restart), as opposed to a
// CORS/pass rejection? Only then is refetch-and-retry worthwhile. Reads a clone so the caller's
// response body stays consumable.
async function _isStaleWriteToken(resp) {
  if (resp.status !== 403) return false;
  try {
    const j = await resp.clone().json();
    return !!(j && j.source === 'auth' && /write token/i.test(String(j.error || '')));
  } catch (e) { return false; }
}

// Prefetch on load so the first write isn't delayed.
getToken();

export async function writeFetch(url, opts) {
  const o = opts || {};
  const method = o.method || 'POST';
  const send = (tok) => fetch(url, {
    method,
    headers: { ...(o.headers || {}), 'Content-Type': 'application/json', 'X-Commons-Write': tok || '' },
    body: o.body,
  });
  let r = await send(await getToken());
  // Self-heal across a server restart: refetch the current token once and retry, so a long-open
  // tab's writes survive deploys instead of dying with a silent 403.
  if (await _isStaleWriteToken(r)) { _resetToken(); r = await send(await getToken()); }
  return r;
}

// POST a raw binary body (e.g. recorded audio to /api/stt) with the write token.
export async function writeFetchRaw(url, blob) {
  const send = (tok) => fetch(url, {
    method: 'POST',
    headers: { 'Content-Type': blob.type || 'application/octet-stream', 'X-Commons-Write': tok || '' },
    body: blob,
  });
  let r = await send(await getToken());
  if (await _isStaleWriteToken(r)) { _resetToken(); r = await send(await getToken()); }
  return r;
}
