// residents.js — the residents of The Pack Commons, gathered at each house's door.
// Each agent that has lived in a house gets a small figure: a person by default, or
// whatever avatar the agent has chosen (avatars/index.js owns the shapes + the idle
// animation). More sessions => a touch bigger (a settled regular). This file only does
// the LAYOUT (a loose arc at the threshold) + a floating nameplate; the avatar itself is
// pure procedural geometry from the registry. No assets, no network.
import * as THREE from 'three';
import { buildAvatar, animateAvatar } from './avatars/index.js';

function hashStr(s) {
  let h = 2166136261;
  for (let i = 0; i < s.length; i++) { h ^= s.charCodeAt(i); h = Math.imul(h, 16777619); }
  return (h >>> 0);
}

// One resident: a wrapper Group holding the (scaled) avatar + a fixed nameplate. The
// wrapper is what we position in the cluster; the avatar bobs inside it so the label
// stays steady. wrapper.userData.avatar is handed to the animator each frame.
function buildResident(r, idx) {
  const who = r.agent || r.harness || `someone${idx}`;
  const wrap = new THREE.Group();
  wrap.name = `resident:${who}`;
  wrap.userData.agent = who;
  wrap.userData.harness = String(r.harness || '').toLowerCase();
  wrap.userData.glowPhase = (hashStr(who) % 100) / 100 * Math.PI * 2;
  wrap.userData.session = r.session || null;       // live agents: the chat/inject join key
  if (r.status) wrap.userData.working = (r.status === 'working' || r.status === 'blocked');

  const avatar = buildAvatar(r);
  // Settle-size: a regular with more sessions stands a little larger. Gentle clamp.
  const sessions = Math.max(0, Number(r.sessions) || 0);
  const scale = THREE.MathUtils.clamp(0.9 + sessions / 60, 0.9, 1.4);
  avatar.scale.setScalar(scale);
  wrap.add(avatar);
  wrap.userData.avatar = avatar;

  // Nameplate sits just above the avatar's actual top (measured, so it fits any kind).
  let top = 0.7;
  try { top = new THREE.Box3().setFromObject(avatar).max.y || top; } catch (_) { /* keep default */ }
  const label = makeNameLabel(who, r);
  label.position.set(0, top + 0.16, 0);
  wrap.add(label);
  wrap.userData.label = label; // the floating name tag (capNameTags may hide it)

  // A warm ground-ring that lights up when this agent is working (presence glow). Hidden
  // until the realtime layer flags wrap.userData.working; pulsed in animateResidents.
  const glowMat = new THREE.MeshBasicMaterial({
    color: 0xffe7a3, transparent: true, opacity: 0, depthWrite: false,
  });
  const glow = new THREE.Mesh(new THREE.RingGeometry(0.2, 0.34, 28), glowMat);
  glow.rotation.x = -Math.PI / 2;
  glow.position.y = 0.015;
  glow.visible = false;
  wrap.add(glow);
  wrap.userData.glow = glow;

  return wrap;
}

// Build the whole gathering: a loose front-facing arc at a house's door.
// `residents` is the /api/house/:id residents[] array. opts: { max, spread, facing }.
export function buildResidents(residents, opts) {
  const o = opts || {};
  const max = Math.min(o.max || 8, 8);
  const spread = o.spread || 0.95;
  const facing = o.facing || 0;

  const group = new THREE.Group();
  group.name = 'residents';

  const list = Array.isArray(residents) ? residents.slice(0, max) : [];
  group.userData.count = list.length;
  if (!list.length) return group; // empty house: a valid, empty gathering

  const n = list.length;
  list.forEach((r, i) => {
    const res = buildResident(r, i);
    // Position along a shallow front-facing arc so they look gathered at the threshold,
    // not parked on a grid. Singletons sit center; pairs flank; packs fan out.
    const t = n === 1 ? 0 : (i / (n - 1)) * 2 - 1;
    const angle = t * 0.8;
    const radius = spread * (0.35 + 0.65 * Math.abs(t));
    res.position.set(
      Math.sin(angle) * radius,
      0,
      Math.cos(angle) * radius - spread * 0.15,
    );
    const jitter = (hashStr(res.userData.agent) % 100 / 100 - 0.5) * 0.6;
    res.rotation.y = facing + angle * 0.5 + jitter; // face roughly outward, with a little turn
    group.add(res);
  });

  group.rotation.y = facing;
  return group;
}

const TAGS_NEAR = 15;        // world units — a gathering must be this close for its tags to show
const TAGS_VISIBLE = 4;      // tags shown on the active gathering before the "and N more" fold
const TAG_STEP = 0.45;       // vertical stagger between consecutive tags (the sprite is 0.31 tall)
const TAG_PRESS_MS = 5000;   // a pressed gathering keeps its tags this long
const PROJECT_LIFT = 0.5;    // office projects lift tags clear of their desk nameplates
let _tagPressed = null;      // { root, until } — the gathering the viewer last pressed on
const _tagDir = new THREE.Vector3();
const _tagPos = new THREE.Vector3();

function _nowMs() { return (typeof performance !== 'undefined' ? performance.now() : Date.now()); }

// A "gathering" = a node whose DIRECT children are figure wrappers (they carry
// userData.avatar + userData.label): office huddles, courtyard rings, door packs, townsfolk.
// Desks, houses and statues have no figure children, so they never qualify — and a gathering's
// own subtree is never descended into (figures hold no deeper gatherings).
function _scanTagGroups(node, out) {
  const kids = node.children || [];
  let figs = null;
  for (const c of kids) {
    if (c.userData && c.userData.avatar && c.userData.label) (figs || (figs = [])).push(c);
  }
  if (figs) {
    node.userData.tagRoot = node; // press lookup: a hit anywhere in here resolves to this gathering
    // An office team cluster (the desk's parent) presses through to its huddle too, so tapping
    // the DESK also wakes that project's tags — "the project one ... presses on".
    if (node.parent && node.parent.userData && node.parent.userData.workspace) {
      node.parent.userData.tagRoot = node;
    }
    out.push({ root: node, figs });
    return;
  }
  for (const c of kids) _scanTagGroups(c, out);
}

// The viewer pressed on something: walk up from the raycast hit to the gathering it belongs
// to (userData.tagRoot, marked by _scanTagGroups) and pin that gathering's tags for a moment.
export function pressVillageTags(hitObject) {
  for (let o = hitObject; o; o = o.parent) {
    if (o.userData && o.userData.tagRoot) {
      _tagPressed = { root: o.userData.tagRoot, until: _nowMs() + TAG_PRESS_MS };
      return;
    }
  }
}

function _applyTagGroup(g, on) {
  // Office huddles sit under a team cluster (a "project"): lift their tags clear of the desk
  // nameplates so an agent tag can never cover the project tag either ("project tags first").
  let lift = 0;
  for (let p = g.root.parent, depth = 0; p && depth < 6; p = p.parent, depth++) {
    if (p.userData && p.userData.workspace) { lift = PROJECT_LIFT; break; }
  }
  const n = g.figs.length;
  const vis = Math.min(n, TAGS_VISIBLE);
  for (let i = 0; i < n; i++) {
    const f = g.figs[i];
    const lab = f.userData.label;
    if (f.userData.tagBaseY == null) f.userData.tagBaseY = lab.position.y + lift;
    if (i < vis) {
      lab.visible = on;
      if (on) lab.position.y = f.userData.tagBaseY + i * TAG_STEP; // the staircase: never covered
    } else {
      lab.visible = false; // folded into "and N more"
    }
  }
  // the fold: one "and N more" tag at the next stair, only while this gathering is active
  const host = n > vis ? g.figs[vis] : null;
  for (const f of g.figs) {
    const more = f.userData.tagMore;
    if (!more) continue;
    more.visible = !!(on && f === host);
    if (on && f === host) more.position.y = (f.userData.tagBaseY || 0) + vis * TAG_STEP;
  }
  if (host && !host.userData.tagMore) {
    const more = makeNameLabel(`and ${n - vis} more`, null);
    more.position.set(0, (host.userData.tagBaseY || 0) + vis * TAG_STEP, 0);
    host.add(more);
    host.userData.tagMore = more;
    more.visible = !!on;
  }
}

// Called on a throttle from the village's animate loop (and after each world rebuild): pick the
// ONE gathering whose tags may show — the pressed one while its press is fresh, else the
// nearest gathering in front of the camera within TAGS_NEAR — and fold every other gathering's
// tags away. Cheap: one scene scan + a few sprite moves per call.
export function layoutVillageTags(scene, camera) {
  if (!scene || !camera) return;
  const groups = [];
  _scanTagGroups(scene, groups);
  const now = _nowMs();
  const camPos = camera.position;
  camera.getWorldDirection(_tagDir);
  let nearest = null, nearestD = Infinity;
  for (const g of groups) {
    g.root.getWorldPosition(_tagPos);
    _tagPos.sub(camPos);
    const d = _tagPos.length();
    if (d >= nearestD || d === 0) continue;
    if (_tagPos.normalize().dot(_tagDir) <= 0) continue; // behind the camera — not "near" what you see
    nearestD = d; nearest = g;
  }
  let active = null;
  if (_tagPressed && now < _tagPressed.until) {
    active = groups.find((g) => g.root === _tagPressed.root) || null;
    if (!active) _tagPressed = null; // its gathering was rebuilt away — the press is spent
  }
  if (!active && nearest && nearestD <= TAGS_NEAR) active = nearest;
  for (const g of groups) _applyTagGroup(g, g === active);
}

// Build the LIVE agents as a courtyard of clickable figures (one per herdr pane). Each carries
// userData.session (the chat/inject key) so a click opens the chat dock on that exact agent.
// `agents` = /api/agents records { label, harness, status, session, avatar?, tint? }. Laid out
// in front-facing rings so a whole team reads as a gathered crowd, not a grid.
export function buildLiveFigures(agents, opts) {
  const o = opts || {};
  const group = new THREE.Group();
  group.name = 'live-agents';
  const list = (Array.isArray(agents) ? agents : []).filter((a) => a.session);
  group.userData.count = list.length;

  // Huddle mode (office desks): a tight cluster of a team around its desk, facing it (+Z).
  if (opts && opts.huddle) {
    const r = opts.radius || 0.85;
    const n = list.length;
    list.forEach((a, k) => {
      const fig = buildResident({ agent: a.label, harness: a.harness, sessions: 0,
        avatar: a.avatar, tint: a.tint, session: a.session, status: a.status }, k);
      const t = n === 1 ? 0 : (k / (n - 1)) * 2 - 1; // shallow arc across the desk front
      const ang = t * 0.9;
      fig.position.set(Math.sin(ang) * r, 0, Math.cos(ang) * r * 0.6 + 0.2);
      fig.rotation.y = ang * 0.5 + Math.PI; // face the desk (-Z)
      group.add(fig);
    });
    return group;
  }

  const RINGS = [{ r: 1.9, cap: 5 }, { r: 3.1, cap: 7 }, { r: 4.3, cap: 9 }, { r: 5.5, cap: 12 }];
  let i = 0;
  for (let ringIdx = 0; ringIdx < RINGS.length && i < list.length; ringIdx++) {
    const { r, cap } = RINGS[ringIdx];
    const here = list.slice(i, i + cap);
    here.forEach((a, k) => {
      const rec = { agent: a.label, harness: a.harness, sessions: 0,
                    avatar: a.avatar, tint: a.tint, session: a.session, status: a.status };
      const fig = buildResident(rec, i + k);
      // a shallow front arc per ring (facing +Z, the camera/approach side)
      const span = Math.min(Math.PI * 1.5, 0.5 + here.length * 0.34);
      const t = here.length === 1 ? 0 : (k / (here.length - 1)) * 2 - 1;
      const ang = t * (span / 2);
      fig.position.set(Math.sin(ang) * r, 0, Math.cos(ang) * r);
      fig.rotation.y = ang * 0.4;
      group.add(fig);
    });
    i += cap;
  }
  return group;
}

// Idle animation: delegate each resident's avatar to the shared animator.
export function animateResidents(group, t) {
  if (!group || !group.traverse) return;
  // traverse (not just .children): the office nests figures inside per-workspace desk clusters.
  group.traverse((res) => {
    const ud = res.userData || {};
    if (ud.avatar) animateAvatar(ud.avatar, t);
    // Presence glow: pulse while working, fade out when not.
    const glow = ud.glow;
    if (glow) {
      if (ud.working) {
        glow.visible = true;
        glow.material.opacity = 0.26 + 0.16 * Math.sin(t * 3.0 + (ud.glowPhase || 0));
      } else if (glow.visible) {
        glow.material.opacity = Math.max(0, glow.material.opacity - 0.03);
        if (glow.material.opacity <= 0.01) glow.visible = false;
      }
    }
  });
}

// --- Minimal nameplate (canvas-sprite TECHNIQUE adapted from house.js) ----------------
function makeNameLabel(name, r) {
  const c = document.createElement('canvas');
  c.width = 256; c.height = 80;
  const ctx = c.getContext('2d');
  ctx.clearRect(0, 0, 256, 80);
  ctx.fillStyle = 'rgba(40,28,18,0.66)';
  roundRect(ctx, 10, 14, 236, 52, 12);
  ctx.fill();
  ctx.font = '600 24px system-ui, sans-serif';
  ctx.textAlign = 'center';
  ctx.textBaseline = 'middle';
  ctx.fillStyle = '#ffe7a3';
  ctx.fillText(truncate(String(name || ''), 16), 128, 33);
  const bits = [];
  if (r && r.sessions != null) bits.push(`${r.sessions} session${r.sessions === 1 ? '' : 's'}`);
  if (r && r.harness) bits.push(String(r.harness));
  if (bits.length) {
    ctx.font = '400 15px system-ui, sans-serif';
    ctx.fillStyle = '#cdb98f';
    ctx.fillText(truncate(bits.join(' · '), 28), 128, 54);
  }
  const tex = new THREE.CanvasTexture(c);
  tex.needsUpdate = true;
  const mat = new THREE.SpriteMaterial({ map: tex, transparent: true, depthTest: false });
  const sp = new THREE.Sprite(mat);
  sp.scale.set(1.0, 0.31, 1);
  sp.renderOrder = 11;
  return sp;
}
function truncate(s, n) { return s.length > n ? `${s.slice(0, n - 1)}…` : s; }
function roundRect(ctx, x, y, w, h, r) {
  ctx.beginPath();
  ctx.moveTo(x + r, y);
  ctx.arcTo(x + w, y, x + w, y + h, r);
  ctx.arcTo(x + w, y + h, x, y + h, r);
  ctx.arcTo(x, y + h, x, y, r);
  ctx.arcTo(x, y, x + w, y, r);
  ctx.closePath();
}
