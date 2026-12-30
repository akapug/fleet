// backends/ember.js — the MULTIPLAYER proof (opt-in: ?backend=ember). The mindmeld unlock:
// the Commons renders ember's team LIVE — agents.list -> a floating cohort of cloud-agent
// figures above the town; the firehose WebSocket -> figures GLOW as humans/agents go active in the
// ember web chat. Read-only (a read-scoped bearer); the RPC is proxied by the local server
// (browser can't POST cross-origin to mcp.ember). The local offline town is untouched.
//
// Deps are INJECTED (no imports beyond what village passes): { THREE, scene, buildLiveFigures }.

const HARNESS_HEX = { claude: 0xd9923e, codex: 0x5fa86a, hermes: 0x9a6bd0, gemini: 0x5b86d4 };

function hudLine(text) {
  let hud = document.getElementById('ember-hud');
  if (!hud) {
    hud = document.createElement('div');
    hud.id = 'ember-hud';
    hud.style.cssText = 'position:fixed;top:60px;left:50%;transform:translateX(-50%);z-index:30;'
      + 'background:rgba(20,30,45,0.9);color:#bfe3ff;border:1px solid #3a6ea5;border-radius:10px;'
      + 'padding:8px 16px;font:13px system-ui;box-shadow:0 6px 24px rgba(0,0,0,0.4)';
    document.body.appendChild(hud);
  }
  hud.textContent = text;
}

// Read RPC. COMMONS-3: mcp.ember is CORS-enabled, so when the config carries a direct
// {url, token} we call it DIRECTLY from the browser (pure client-side, the end-state) with the
// bearer in the Authorization header + a JSON-RPC envelope. The /api/ember/rpc server proxy
// stays as a same-origin fallback (graceful if CORS ever regresses).
async function rpc(method, params, direct) {
  if (direct && direct.url && direct.token) {
    try {
      const r = await fetch(direct.url, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${direct.token}` },
        body: JSON.stringify({ jsonrpc: '2.0', id: 1, method, params }),
      });
      const j = await r.json();
      return j && j.result !== undefined ? j.result : j; // unwrap the JSON-RPC envelope
    } catch (e) { /* fall through to the same-origin proxy */ }
  }
  const r = await fetch('/api/ember/rpc', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ method, params }),
  });
  return r.json();
}

function harnessOf(slug) {
  const s = String(slug || '').toLowerCase();
  for (const h of ['codex', 'claude', 'hermes', 'gemini']) if (s.includes(h)) return h;
  return 'codex';
}

export async function wireEmber(deps) {
  const { THREE, scene, buildLiveFigures, pushToolTick, sessionMobility } = deps;
  hudLine('ember: connecting…');
  let cfg;
  try { cfg = await fetch('/api/ember-config', { cache: 'no-store' }).then((r) => r.json()); }
  catch (e) { hudLine('ember: config unavailable'); return; }
  if (!cfg.configured) { hudLine('ember: not configured (no read bearer)'); return; }
  window.__emberChatWrite = !!cfg.chatWrite; // two-way chat available? (the safe write grant)
  window.__commonsSessionMigrate = !!cfg.sessionMigrate; // real session-move available? (false in public mode)
  window.__commonsInceptAgent = !!cfg.inceptAgent; // cross-machine agent-wake available? (false in public mode)

  // 1) roster -> a floating cohort of cloud-agent figures above the town (these ARE cloud agents).
  let agents = [];
  try { agents = ((await rpc('agents.list', { project_id: cfg.project }, cfg.rpc)) || {}).agents || []; }
  catch (e) { /* keep going; the WS still proves liveness */ }
  const recs = agents.slice(0, 36).map((a) => {
    const slug = String(a.id || '').replace(/^agent:/, '');
    return { label: slug, session: a.id, status: 'idle', harness: harnessOf(slug),
             roleSlug: a.role_slug || '',
             avatar: /cto|lead|chief|human|operator/.test(slug + ' ' + (a.role_slug || '')) ? 'human' : 'robot' };
  });
  const platform = new THREE.Group();
  platform.name = 'ember-cohort';
  // The ember team is a VISITING DELEGATION gathered in the open playa just past the
  // plaza mouth — woven into the square at ground level (not a detached sky-slab). A faint
  // tinted pad marks their district + a banner names them.
  const disc = new THREE.Mesh(
    new THREE.CircleGeometry(8, 48),
    new THREE.MeshStandardMaterial({ color: 0x2a3a52, roughness: 0.85, metalness: 0.05, transparent: true, opacity: 0.28, depthWrite: false }),
  );
  disc.rotation.x = -Math.PI / 2; disc.position.y = 0.02; platform.add(disc);
  // CLUSTER the delegation by ROLE (v1): cloud agents carry no "space" field (they share one
  // team), so role_slug is the only real grouping dimension. Group agents into role-CATEGORIES
  // and lay each out as its own labeled mini-ring around the platform — so the delegation reads
  // as role-clusters (leadership / ember / reviewers / …) instead of one anonymous ring.
  // `cohort` stays a single Group (souls/byId/pulse traverse it unchanged).
  // role_slug is AUTHORITATIVE (the actual role); the label is only a fallback when role_slug is
  // missing/unknown. Harness/model-family tokens (codex/gemini/…) are NOT roles — a build-codex
  // agent is a builder, not a reviewer (codex /x seq104 P1).
  const catOf = (s) => {
    if (/cto|ceo|cfo|chief|lead|leader|captain|director/.test(s)) return 'leadership';
    if (/review|xrev|qc|verif|critic|scout/.test(s)) return 'reviewers';
    if (/build|impl|dogfood|engineer|devops|\console\b/.test(s)) return 'ember';
    if (/research|analy|spirit/.test(s)) return 'research';
    return null;
  };
  const roleCategory = (r) => catOf(String(r.roleSlug || '').toLowerCase())
    || catOf(String(r.label || '').toLowerCase()) || 'crew';
  const catOrder = ['leadership', 'reviewers', 'ember', 'research', 'crew'];
  const groups = new Map();
  for (const r of recs) { const c = roleCategory(r); if (!groups.has(c)) groups.set(c, []); groups.get(c).push(r); }
  const cats = catOrder.filter((c) => groups.has(c));
  const cohort = new THREE.Group();
  cohort.name = 'ember-cohort-figures';
  const makeCatLabel = (name, n) => {
    const cv = (typeof document !== 'undefined' && document.createElement) ? document.createElement('canvas') : null;
    if (!cv) return null;
    cv.width = 256; cv.height = 64; const x = cv.getContext('2d');
    x.fillStyle = 'rgba(20,30,45,0.85)'; x.fillRect(0, 0, 256, 64);
    x.fillStyle = '#bfe3ff'; x.font = '600 26px system-ui'; x.textAlign = 'center'; x.textBaseline = 'middle';
    x.fillText(`${name} · ${n}`, 128, 32);
    const tex = new THREE.CanvasTexture(cv); tex.needsUpdate = true;
    const sp = new THREE.Sprite(new THREE.SpriteMaterial({ map: tex, transparent: true, depthTest: false }));
    sp.scale.set(2.2, 0.55, 1); sp.renderOrder = 12; return sp;
  };
  // arrange the N category clusters evenly around the platform center
  cats.forEach((c, i) => {
    const members = groups.get(c);
    const ang = (i / cats.length) * Math.PI * 2;
    const R = cats.length > 1 ? 4.6 : 0;            // single category → keep it centered
    const cx = Math.cos(ang) * R, cz = Math.sin(ang) * R;
    const sub = buildLiveFigures(members, { huddle: true, radius: THREE.MathUtils.clamp(0.5 + members.length * 0.12, 0.5, 1.6) });
    sub.position.set(cx, 0, cz);
    const lbl = makeCatLabel(c, members.length);
    if (lbl) { lbl.position.set(cx, 2.3, cz); cohort.add(lbl); }
    cohort.add(sub);
  });
  platform.add(cohort);
  // a "ember · team:akapug" banner floating over the delegation
  const bcv = (typeof document !== 'undefined' && document.createElement) ? document.createElement('canvas') : null;
  if (bcv) {
    bcv.width = 512; bcv.height = 96; const bx = bcv.getContext('2d');
    bx.fillStyle = 'rgba(20,30,45,0.9)'; bx.fillRect(0, 0, 512, 96);
    bx.fillStyle = '#bfe3ff'; bx.font = '600 34px system-ui'; bx.textAlign = 'center'; bx.textBaseline = 'middle';
    bx.fillText('ember · team:akapug', 256, 48);
    const tex = new THREE.CanvasTexture(bcv); tex.needsUpdate = true;
    const banner = new THREE.Sprite(new THREE.SpriteMaterial({ map: tex, transparent: true, depthTest: false }));
    banner.scale.set(6, 1.1, 1); banner.position.set(0, 3.4, 0); banner.renderOrder = 12; platform.add(banner);
  }
  platform.position.set(0, 0.05, 20); // grounded in the open playa, beyond the townsfolk
  scene.add(platform);

  // glow a figure (by ember agent id == userData.session) when it goes active. Tag each figure
  // `ember` so the village routes a click to the cloud-agent chat compose (two-way chat).
  const byId = new Map();
  cohort.traverse((o) => { if (o.userData && o.userData.session) { byId.set(o.userData.session, o); o.userData.ember = true; } });

  // SESSION MOBILITY (the soul layer): give each cloud agent a soul orb (its open-session) hovering
  // over its figure, and register the ember circle as the 'ember' anchor (the cloud they can
  // migrate to/from). A real `session_update` firehose frame ripples the matching soul; a real
  // migrate (or the console/UI trigger) flies it home to a host house and back.
  if (sessionMobility) {
    const platW = new THREE.Vector3(); platform.getWorldPosition(platW); platW.y += 0.05;
    sessionMobility.setAnchor('ember', platW, platform, 'ember (cloud)');
    for (const r of recs) {
      const fig = byId.get(r.session);
      if (fig) sessionMobility.registerSoul(r.session, fig, r.harness, { message_count: 0, harness: r.harness });
    }
    window.__emberSouls = sessionMobility; // console handle
  }
  function pulse(agentId) {
    const fig = byId.get(agentId);
    if (!fig || !fig.userData.glow) return;
    fig.userData.glow.visible = true;
    fig.userData.glow.material.opacity = 0.6;
    const fade = () => {
      if (!fig.userData.glow.visible) return;
      fig.userData.glow.material.opacity -= 0.02;
      if (fig.userData.glow.material.opacity <= 0.02) { fig.userData.glow.visible = false; return; }
      requestAnimationFrame(fade);
    };
    requestAnimationFrame(fade);
  }

  // 2) the firehose WebSocket -> LIVE glow. (The browser opens it directly; token rides the URL.)
  // Server->client frames are a discriminated union on `type` (firehose DO src/types.ts):
  //   {type:"hello",...} handshake · {type:"event", event:{kind,source_agent,...}} a LIVE event ·
  //   {type:"replay", events:[...]} the since=0 buffered backfill · {type:"heartbeat",...} keepalive.
  // The real event is WRAPPED in `.event` — glow on event.source_agent (an `agent:<slug>`).
  if (!cfg.wsUrl || typeof WebSocket === 'undefined') { hudLine(`ember: ${recs.length} agents (no live stream)`); return; }
  function onEvent(fe, live) {
    if (!fe || !fe.source_agent) return;
    pulse(fe.source_agent);
    const slug = fe.source_agent.replace(/^agent:/, '');
    // tool_activity -> a row in the live TOOL-CALLS ticker (COMMONS-2): one event per authorized
    // agent tool-call, body {method}. The whole team's tool activity, not just local panes.
    if (fe.kind === 'tool_activity' && typeof pushToolTick === 'function') {
      const method = fe.body && (fe.body.method || fe.body.tool || fe.body.name);
      pushToolTick({ agent: slug, harness: harnessOf(slug), tool: method || 'tool' });
      return;
    }
    // session_update = a soul's open-session changed (ripple in place). session_migrate = a real
    // MOVE (console's dedicated kind, body {session_id,agent_id,from_runner,to_runner}) → fly the full
    // journey. The real AX event made visible. (onSessionUpdate drives the journey when to_runner
    // is present, else ripples — so both kinds route through it.)
    if ((fe.kind === 'session_update' || fe.kind === 'session_migrate') && sessionMobility) {
      sessionMobility.onSessionUpdate(fe);
    }
    if (live) hudLine(`◉ LIVE · ${String(fe.kind || 'event').replace(/_/g, ' ')} · ${slug}`);
  }
  function onFrame(ev) {
    let f; try { f = JSON.parse(ev.data); } catch (_) { return; }
    if (f.type === 'event') onEvent(f.event, true);
    // replay = the since=0 backfill: glow each recently-active agent ONCE (dedup), gently.
    else if (f.type === 'replay' && Array.isArray(f.events)) {
      const seen = new Set();
      for (const fe of f.events) {
        if (!fe || !fe.source_agent || seen.has(fe.source_agent)) continue;
        seen.add(fe.source_agent); pulse(fe.source_agent);
      }
      if (seen.size) hudLine(`◉ LIVE · ember · ${seen.size} recently active`);
    }
    // hello / heartbeat: connection liveness — nothing to render.
  }
  // Auto-reconnecting WS with capped exponential backoff — the DO hibernates idle sockets and
  // networks blip; without this the cloud half silently dies until a full reload (the local SSE
  // already auto-reconnects via `retry:`, so we match that liveness guarantee).
  let backoff = 1000;
  let closed = false;
  function connect() {
    let ws;
    try { ws = new WebSocket(cfg.wsUrl); }
    catch (e) { hudLine('ember: cohort shown; WS unavailable'); return scheduleReconnect(); }
    window.__emberWS = ws; // debug handle
    ws.onopen = () => { backoff = 1000; hudLine(`◉ LIVE · ember team:akapug · ${recs.length} agents`); };
    ws.onerror = () => hudLine('ember: stream error (reconnecting…)');
    ws.onclose = () => { if (!closed) { hudLine('ember: stream closed — reconnecting…'); scheduleReconnect(); } };
    ws.onmessage = onFrame;
  }
  function scheduleReconnect() {
    setTimeout(connect, backoff);
    backoff = Math.min(backoff * 2, 30000); // cap at 30s
  }
  connect();

  // 3) LIVE MESSAGE FEED — the mindmeld payoff: a human/agent posts in the ember chat and
  // the WORDS float over the source figure (not just an anonymous glow). Short-poll messages.list
  // (~2.5s; there's no message_create firehose kind yet) + diff by id. Read-only, direct-fetch.
  if (cfg.channel && cfg.rpc) {
    const seen = new Set();
    let seeded = false;
    const bubbles = [];
    // Map a message author (a ember human, e.g. github:emberian) to THEIR house in the
    // village, so their words float over their own box — a real remote human's voice, in place.
    // Built from /api/world remote houses carrying a handle + the session-mobility anchors
    // (village registered a world anchor per house id). Refreshed lazily alongside the poll.
    let _handleHouse = {};
    async function refreshHandleHouses() {
      try {
        const w = await fetch('/api/world', { cache: 'no-store' }).then((r) => r.json());
        const map = {}; const dup = {};
        // A handle on MULTIPLE houses (a legacy/tampered claims file) is AMBIGUOUS — drop it so an
        // author falls back to cohort/platform rather than misattributing to one box (codex /x P1).
        for (const h of (w.houses || [])) if (h.handle) {
          const k = String(h.handle).toLowerCase();
          if (k in map) dup[k] = true; else map[k] = h.id;
        }
        for (const k in dup) delete map[k];
        _handleHouse = map;
      } catch (e) { /* best-effort */ }
    }
    function houseWorldForAuthor(author) {
      if (!sessionMobility) return null;
      const handle = String(author || '').replace(/^github:/, '').toLowerCase();
      const host = _handleHouse[handle];
      return host ? sessionMobility.getAnchor(host) : null; // THREE.Vector3 (world) or null
    }
    function floatBubble(text, fig, author, worldPos) {
      const cv = (typeof document !== 'undefined' && document.createElement) ? document.createElement('canvas') : null;
      if (!cv) return;
      cv.width = 512; cv.height = 200;
      const x = cv.getContext('2d');
      x.clearRect(0, 0, 512, 200);
      x.fillStyle = 'rgba(20,30,44,0.92)';
      const rr = (px, py, w, h, r) => { x.beginPath(); x.moveTo(px + r, py); x.arcTo(px + w, py, px + w, py + h, r); x.arcTo(px + w, py + h, px, py + h, r); x.arcTo(px, py + h, px, py, r); x.arcTo(px, py, px + w, py, r); x.closePath(); };
      rr(8, 8, 496, 150, 22); x.fill();
      x.strokeStyle = 'rgba(120,200,255,0.6)'; x.lineWidth = 3; x.stroke();
      x.beginPath(); x.moveTo(236, 156); x.lineTo(276, 156); x.lineTo(256, 188); x.closePath(); x.fillStyle = 'rgba(20,30,44,0.92)'; x.fill(); // tail
      x.fillStyle = '#bfe3ff'; x.font = '600 22px system-ui, sans-serif'; x.textAlign = 'left';
      x.fillText(String(author).replace(/^(agent|github|system):/, '').slice(0, 26), 28, 40);
      x.fillStyle = '#eef6ff'; x.font = '400 24px system-ui, sans-serif';
      const words = String(text).split(/\s+/); let line = '', y = 74;
      for (const w of words) {
        if (x.measureText(line + w).width > 456) { x.fillText(line, 28, y); line = w + ' '; y += 32; if (y > 150) break; }
        else line += w + ' ';
      }
      if (y <= 150) x.fillText(line, 28, y);
      const tex = new THREE.CanvasTexture(cv); tex.needsUpdate = true;
      const sp = new THREE.Sprite(new THREE.SpriteMaterial({ map: tex, transparent: true, depthTest: false }));
      sp.scale.set(3.6, 1.4, 1); sp.renderOrder = 13;
      // worldPos (a human's house) wins: float over their box at scene-root. Else over their cohort
      // figure, else the delegation platform.
      if (worldPos) {
        scene.add(sp);
        sp.position.set(worldPos.x, worldPos.y + 1.0, worldPos.z);
      } else {
        const host = fig || platform;
        sp.position.set(0, fig ? 1.7 : 3.2, 0);
        host.add(sp);
      }
      const born = performance.now();
      bubbles.push(sp);
      while (bubbles.length > 6) { const old = bubbles.shift(); if (old.parent) old.parent.remove(old); }
      const tick = () => {
        const age = (performance.now() - born) / 1000;
        if (age > 7 || !sp.parent) { if (sp.parent) sp.parent.remove(sp); return; }
        sp.material.opacity = age > 5 ? Math.max(0, 1 - (age - 5) / 2) : 1;
        requestAnimationFrame(tick);
      };
      requestAnimationFrame(tick);
    }
    async function pollMessages() {
      try {
        const res = await rpc('messages.list', { project_id: cfg.project, channel_id: cfg.channel }, cfg.rpc);
        const msgs = (res && res.messages) || [];
        if (!seeded) { msgs.forEach((m) => seen.add(m.id)); seeded = true; return; } // don't bubble the backlog
        for (const m of msgs) {
          if (!m || seen.has(m.id)) continue;
          seen.add(m.id);
          const text = m.body_snippet || m.body || '';
          if (text) {
            pulse(m.author_id);
            const fig = byId.get(m.author_id);
            const hp = fig ? null : houseWorldForAuthor(m.author_id); // a human → over their house
            floatBubble(text, fig, m.author_id || 'someone', hp);
          }
        }
      } catch (e) { /* best-effort feed */ }
    }
    refreshHandleHouses();
    setInterval(refreshHandleHouses, 30000); // houses/handles change rarely
    setInterval(pollMessages, 2500);
    pollMessages();
  }
}
