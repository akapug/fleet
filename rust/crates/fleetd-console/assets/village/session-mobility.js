// session-mobility.js — the AX made visible: an agent's SOUL (its open-session: context window +
// transcript + recoverable history) travels between the physical hardware it lives on. A local
// agent on the chassisA (the hub house) can pack its OpenSession bundle, migrate it to a
// ember container, and resume there — in this world that reads as the soul TELEPORTING,
// WALKING, or FLYING from its home house to the ember delegation circle (and back).
//
// What's REAL underneath (ember F-PORTABLE-AGENT-SESSIONS, verified in source):
//   sessions.ingest(OpenSession{harness,id,cwd,messages[]})  — register the soul; emits a
//                                                               `session_update` firehose frame.
//   sessions.pack(agent_id,kind,runner) -> R2 bundle         — bundle the soul.
//   sessions.unpack(bundle_id,target_runner)                 — restore into a target sandbox.
//   sessions.migrate(agent_id,kind,from_runner,to_runner)    — pack-then-unpack = THE MOVE.
// The soul format + transport + bundle store + the live event are all shipped. The last inch
// (materialize the target container + resume inside it) is a stubbed ember card. So this
// module VISUALIZES real `session_update` firehose frames as they happen, and TRIGGERS a real
// migrate via a server-side, scope-gated path (graceful "coming soon" until console mints the grant),
// always playing the journey so the UX is testable today.
//
// Deps are INJECTED: { THREE, scene }. Self-animates via requestAnimationFrame (matches the
// codebase's pulse/floatBubble pattern — no animate-loop coupling).

const HARNESS_HEX = { claude: 0xd9923e, codex: 0x5fa86a, hermes: 0x9a6bd0, gemini: 0x5b86d4 };
const EASE = (t) => (t < 0.5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2); // easeInOutCubic

function harnessHex(h) { return HARNESS_HEX[String(h || '').toLowerCase()] || 0xbfe3ff; }

// A radial-gradient sprite texture for the soul glow / comet motes (cached per color).
const _glowTexCache = new Map();
function glowTexture(THREE, hex) {
  if (_glowTexCache.has(hex)) return _glowTexCache.get(hex);
  const c = document.createElement('canvas'); c.width = c.height = 64;
  const x = c.getContext('2d');
  const r = `${(hex >> 16) & 255},${(hex >> 8) & 255},${hex & 255}`;
  const g = x.createRadialGradient(32, 32, 0, 32, 32, 32);
  g.addColorStop(0, `rgba(${r},1)`); g.addColorStop(0.4, `rgba(${r},0.55)`); g.addColorStop(1, `rgba(${r},0)`);
  x.fillStyle = g; x.fillRect(0, 0, 64, 64);
  const tex = new THREE.CanvasTexture(c); tex.needsUpdate = true;
  _glowTexCache.set(hex, tex); return tex;
}

export function wireSessionMobility(deps) {
  const { THREE, scene } = deps;
  const anchors = new Map();   // name -> { vec:Vector3, host:Object3D|null, label }
  const souls = new Map();     // agentId -> { orb, host, harness, meta, where }
  let toast = null;

  // An anchor is a named destination: a world position + (optionally) the Object3D the soul
  // re-homes onto when it lands there. e.g. 'ember' -> the delegation circle, 'hub' -> the
  // local host house (the chassisA), house-ids -> each physical machine.
  function setAnchor(name, vec, host, label) {
    const v = vec && vec.clone ? vec.clone() : new THREE.Vector3(vec.x, vec.y, vec.z);
    anchors.set(name, { vec: v, host: host || null, label: label || name });
  }
  function getAnchor(name) { const a = anchors.get(name); return a ? a.vec : null; }
  function anchorNames() { return Array.from(anchors.keys()); }

  function emitToast(text) {
    if (typeof document === 'undefined') return;
    if (!toast) {
      toast = document.createElement('div'); toast.id = 'soul-toast';
      toast.style.cssText = 'position:fixed;top:54px;left:50%;transform:translateX(-50%);z-index:45;'
        + 'background:rgba(18,22,40,0.95);color:#e7ddff;border:1px solid #6a5acd;border-radius:11px;'
        + 'padding:9px 17px;font:13px system-ui;box-shadow:0 8px 30px rgba(0,0,0,0.5)';
      document.body.appendChild(toast);
    }
    toast.textContent = text; toast.style.display = 'block'; toast.style.opacity = '1';
    clearTimeout(toast._t); toast._t = setTimeout(() => { toast.style.display = 'none'; }, 3600);
  }

  // Build a soul orb: harness-tinted emissive core + additive halo + a "transcript ring" whose
  // tick-density reads the message_count (a fuller history = a denser ring). The orb is the
  // visual identity of the open-session — the thing that travels.
  function buildOrb(harness, meta) {
    const hex = harnessHex(harness);
    const g = new THREE.Group(); g.name = 'soul';
    const core = new THREE.Mesh(
      new THREE.SphereGeometry(0.16, 16, 16),
      new THREE.MeshStandardMaterial({ color: hex, emissive: hex, emissiveIntensity: 1.4, roughness: 0.3, metalness: 0.1 }),
    );
    g.add(core); g.userData.core = core;
    const halo = new THREE.Sprite(new THREE.SpriteMaterial({ map: glowTexture(THREE, hex), transparent: true, opacity: 0.85, depthWrite: false, blending: THREE.AdditiveBlending }));
    halo.scale.set(0.95, 0.95, 1); g.add(halo); g.userData.halo = halo;
    // transcript ring — opacity + thickness scale with how much history the soul carries.
    const msgc = Math.max(0, (meta && meta.message_count) || 0);
    const dens = Math.min(1, Math.log10(msgc + 1) / 3); // 0..1 over ~0..1000 msgs
    const ring = new THREE.Mesh(
      new THREE.TorusGeometry(0.28, 0.012 + dens * 0.02, 8, 40),
      new THREE.MeshBasicMaterial({ color: hex, transparent: true, opacity: 0.25 + dens * 0.55, blending: THREE.AdditiveBlending }),
    );
    ring.rotation.x = Math.PI / 2; g.add(ring); g.userData.ring = ring;
    g.userData.born = performance.now();
    g.userData.hex = hex;
    return g;
  }

  // Register a soul hovering above its current host object (a cohort figure or a house group).
  function registerSoul(agentId, hostObj, harness, meta) {
    if (!agentId || !hostObj) return;
    let s = souls.get(agentId);
    if (s) { if (meta) s.meta = meta; return s; }
    const orb = buildOrb(harness, meta);
    orb.position.set(0, 1.95, 0); // float above the figure's head
    hostObj.add(orb);
    s = { orb, host: hostObj, harness, meta: meta || {}, where: 'home', traveling: false };
    souls.set(agentId, s);
    idleBob(s);
    return s;
  }

  // gentle idle: bob + ring spin while resident.
  function idleBob(s) {
    const tick = () => {
      if (!s.orb || !s.orb.parent) return;
      if (!s.traveling) {
        const t = performance.now() / 1000;
        s.orb.position.y = 1.95 + Math.sin(t * 1.6) * 0.06;
        if (s.orb.userData.ring) s.orb.userData.ring.rotation.z = t * 0.5;
        if (s.orb.userData.halo) s.orb.userData.halo.material.opacity = 0.55 + Math.sin(t * 2.2) * 0.18;
      }
      requestAnimationFrame(tick);
    };
    requestAnimationFrame(tick);
  }

  // World-position of a soul's current host (figure/house) + a small head offset.
  function hostWorld(s) {
    const v = new THREE.Vector3();
    s.host.getWorldPosition(v); v.y += 1.95; return v;
  }

  // THE JOURNEY. mode ∈ {teleport, walk, fly}. Detaches the orb to the scene root, animates it
  // along the chosen path, then re-homes it onto destHost (or leaves it at destVec).
  function migrate(agentId, destVec, opts) {
    const s = souls.get(agentId);
    if (!s || s.traveling) return Promise.resolve(false);
    const o = opts || {};
    const mode = o.mode || 'fly';
    const from = hostWorld(s);
    const to = destVec.clone ? destVec.clone() : new THREE.Vector3(destVec.x, destVec.y, destVec.z);
    s.traveling = true;
    // detach orb to scene root, preserving world transform.
    s.host.remove(s.orb);
    scene.add(s.orb);
    s.orb.position.copy(from);
    const hex = s.orb.userData.hex;
    const dur = mode === 'teleport' ? 900 : mode === 'walk' ? 3000 : 2200;
    const t0 = performance.now();
    const trail = [];
    const name = agentId.replace(/^agent:/, '');
    emitToast(`⇄ ${name} — packing session, ${mode === 'teleport' ? 'teleporting' : mode === 'walk' ? 'walking' : 'flying'} to ${o.destLabel || 'destination'}…`);

    return new Promise((resolve) => {
      const step = () => {
        const raw = Math.min(1, (performance.now() - t0) / dur);
        const t = EASE(raw);
        const orb = s.orb;
        if (mode === 'teleport') {
          // shrink+flare at A (0..0.35), streak to B (0.35..0.65), grow at B (0.65..1)
          if (raw < 0.35) {
            orb.position.copy(from);
            const k = raw / 0.35; orb.scale.setScalar(Math.max(0.05, 1 - k));
            orb.userData.core.material.emissiveIntensity = 1.4 + k * 4;
          } else if (raw < 0.65) {
            const k = (raw - 0.35) / 0.3; orb.position.lerpVectors(from, to, k); orb.scale.setScalar(0.05);
          } else {
            const k = (raw - 0.65) / 0.35; orb.position.copy(to); orb.scale.setScalar(Math.min(1, k));
            orb.userData.core.material.emissiveIntensity = 1.4 + (1 - k) * 4;
          }
        } else if (mode === 'walk') {
          orb.position.lerpVectors(from, to, t);
          orb.position.y = 0.55 + Math.abs(Math.sin(raw * Math.PI * 9)) * 0.18; // ground-hug bob (footsteps)
        } else { // fly — high parabolic arc over the town
          orb.position.lerpVectors(from, to, t);
          orb.position.y = from.y * (1 - t) + to.y * t + Math.sin(raw * Math.PI) * 7.5;
        }
        // comet trail (skip during teleport's invisible streak)
        if (mode !== 'teleport' || (raw >= 0.65)) {
          const mote = new THREE.Sprite(new THREE.SpriteMaterial({ map: glowTexture(THREE, hex), transparent: true, opacity: 0.7, depthWrite: false, blending: THREE.AdditiveBlending }));
          mote.scale.set(0.5, 0.5, 1); mote.position.copy(orb.position); scene.add(mote);
          trail.push({ sp: mote, born: performance.now() });
        }
        for (let i = trail.length - 1; i >= 0; i--) {
          const age = (performance.now() - trail[i].born) / 700;
          if (age >= 1) { scene.remove(trail[i].sp); trail.splice(i, 1); }
          else { trail[i].sp.material.opacity = 0.7 * (1 - age); trail[i].sp.scale.setScalar(0.5 * (1 - age * 0.6)); }
        }
        if (raw < 1) { requestAnimationFrame(step); return; }
        // ARRIVAL — clean the trail, re-home, ripple a "resumed" ring, pulse.
        trail.forEach((m) => scene.remove(m.sp));
        orb.scale.setScalar(1); orb.userData.core.material.emissiveIntensity = 1.4;
        if (o.destHost) {
          scene.remove(orb); o.destHost.add(orb); orb.position.set(0, 1.95, 0); s.host = o.destHost;
        } else { orb.position.copy(to); }
        s.where = o.where || s.where;
        s.traveling = false;
        resumeRing(to, hex);
        emitToast(`✓ ${name}'s session resumed on ${o.destLabel || 'destination'}`);
        resolve(true);
      };
      requestAnimationFrame(step);
    });
  }

  // an expanding ring at the arrival point = "session unpacked + resumed here".
  function resumeRing(at, hex) {
    const ring = new THREE.Mesh(
      new THREE.TorusGeometry(0.3, 0.04, 8, 48),
      new THREE.MeshBasicMaterial({ color: hex, transparent: true, opacity: 0.9, blending: THREE.AdditiveBlending }),
    );
    ring.position.copy(at); ring.rotation.x = Math.PI / 2; scene.add(ring);
    const t0 = performance.now();
    const grow = () => {
      const a = (performance.now() - t0) / 1100;
      if (a >= 1) { scene.remove(ring); return; }
      const sc = 1 + a * 7; ring.scale.set(sc, sc, sc); ring.material.opacity = 0.9 * (1 - a);
      requestAnimationFrame(grow);
    };
    requestAnimationFrame(grow);
  }

  // A real `session_update` firehose frame arrived (body: {session_id, harness, message_count}).
  // We can't always tell source/dest from this frame (migrate is currently silent — we asked console
  // to enrich it with from/to runner), so we RIPPLE the soul: a bright pulse + a brief ring at its
  // current spot = "this soul's history just changed / was captured." If the frame later carries
  // from_runner/to_runner, we drive a full journey instead.
  function onSessionUpdate(fe) {
    if (!fe) return;
    const agentId = fe.source_agent;
    const s = agentId && souls.get(agentId);
    if (s && s.orb) {
      const at = hostWorld(s); resumeRing(at, s.orb.userData.hex);
      if (fe.body && typeof fe.body.message_count === 'number') s.meta.message_count = fe.body.message_count;
    }
    // rich move event (console's session_migrate kind): drive the real journey end-to-end. The frame
    // carries a ember RUNNER id (cf-sandbox / fly-machine / herdr-local / …); map it to a
    // world anchor — a cloud runner → the ember circle, a local runner → the hub house — falling
    // back to a same-named anchor (a per-host runner id) then the cloud circle.
    const b = fe.body || {};
    if (s && b.to_runner) {
      const dest = runnerToAnchor(b.to_runner);
      moveTo(agentId, dest, 'fly', true);
    }
  }

  // runner id -> world anchor. Local runners land on the hub (this machine); cloud runners on the
  // ember circle; an exact host-named anchor wins if one exists.
  function runnerToAnchor(runner) {
    const r = String(runner || '').toLowerCase();
    if (anchors.has(runner)) return runner;
    if (/local|herdr|chassisA|laptop|host/.test(r)) return 'hub';
    if (/cloud|sandbox|fly|machine|container|cf-/.test(r)) return 'ember';
    return getAnchor('ember') ? 'ember' : 'hub';
  }

  // Move a soul to a NAMED anchor (resolves position + re-home host + label). The single entry
  // point the world UI + the console API + rich firehose frames all share.
  function moveTo(agentId, anchorName, mode, real) {
    const a = anchors.get(anchorName);
    if (!a) return Promise.resolve(false);
    return migrate(agentId, a.vec, { mode: mode || 'fly', destHost: a.host, destLabel: a.label, where: anchorName, real: !!real });
  }

  return { setAnchor, getAnchor, anchorNames, registerSoul, migrate, moveTo, onSessionUpdate, souls };
}
