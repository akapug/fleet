// residents.js — the residents of The Pack Commons, gathered at each house's door.
// Each agent that has lived in a house gets a small figure: a person by default, or
// whatever avatar the agent has chosen (avatars/index.js owns the shapes + the idle
// animation). More sessions => a touch bigger (a settled regular). This file only does
// the LAYOUT (a loose arc at the threshold) + a floating nameplate; the avatar itself is
// pure procedural geometry from the registry. No assets, no network.
import * as THREE from 'three';
import { buildAvatar, animateAvatar } from './avatars/index.js';
import { classifyResident } from './land.js';
import { makeCanvas } from './house.js';

export { classifyResident };

const STATE_RANK = { blocked: 0, awake: 1, asleep: 2 };
const TEXTURE_KEYS = [
  'map', 'alphaMap', 'aoMap', 'bumpMap', 'displacementMap', 'emissiveMap',
  'envMap', 'lightMap', 'metalnessMap', 'normalMap', 'roughnessMap',
  'specularMap', 'gradientMap', 'clearcoatMap', 'clearcoatNormalMap',
  'clearcoatRoughnessMap', 'sheenColorMap', 'sheenRoughnessMap',
  'transmissionMap', 'thicknessMap',
];

// Sort residents deterministically: blocked FIRST, then awake, then asleep, then name.
export function sortResidents(residents) {
  return (Array.isArray(residents) ? residents : [])
    .slice()
    .sort((a, b) => {
      const ra = STATE_RANK[classifyResident(a)] ?? 2;
      const rb = STATE_RANK[classifyResident(b)] ?? 2;
      if (ra !== rb) return ra - rb;
      const na = String((a && (a.agent || a.label || a.harness)) || '').toLowerCase();
      const nb = String((b && (b.agent || b.label || b.harness)) || '').toLowerCase();
      return na < nb ? -1 : na > nb ? 1 : 0;
    });
}

// Recursively dispose every geometry, material (array or single), and material texture
// (including CanvasTextures) held by a removed scene subtree so polls never leak GPU memory.
export function disposeObject(obj) {
  if (!obj) return { geometries: 0, materials: 0, textures: 0 };
  const seenGeo = new Set();
  const seenMat = new Set();
  const seenTex = new Set();
  const visit = (node) => {
    if (!node) return;
    if (node.geometry && typeof node.geometry.dispose === 'function' && !seenGeo.has(node.geometry)) {
      seenGeo.add(node.geometry);
      node.geometry.dispose();
    }
    const mats = Array.isArray(node.material) ? node.material : (node.material ? [node.material] : []);
    for (const mat of mats) {
      if (!mat || seenMat.has(mat)) continue;
      seenMat.add(mat);
      for (const key of TEXTURE_KEYS) {
        const tex = mat[key];
        if (tex && typeof tex.dispose === 'function' && !seenTex.has(tex)) {
          seenTex.add(tex);
          tex.dispose();
        }
      }
      if (typeof mat.dispose === 'function') mat.dispose();
    }
    if (Array.isArray(node.children)) {
      for (const child of node.children) visit(child);
    }
  };
  visit(obj);
  return { geometries: seenGeo.size, materials: seenMat.size, textures: seenTex.size };
}

function hashStr(s) {
  let h = 2166136261;
  for (let i = 0; i < s.length; i++) { h ^= s.charCodeAt(i); h = Math.imul(h, 16777619); }
  return (h >>> 0);
}

// One resident: a wrapper Group holding the (scaled) avatar + a fixed nameplate. The
// wrapper is what we position in the cluster; the avatar bobs inside it so the label
// stays steady. wrapper.userData.avatar is handed to the animator each frame.
const _SLEEP_TINT = new THREE.Color(0x52607c);
const _BLOCKED_TINT = new THREE.Color(0xd9483b);

function tintAvatar(avatar, targetColor, amount) {
  const cloned = new Map();
  avatar.traverse((o) => {
    if (!o.isMesh || !o.material || !o.material.color) return;
    const orig = o.material;
    if (!cloned.has(orig)) {
      const next = orig.clone();
      next.color.lerp(targetColor, amount);
      cloned.set(orig, next);
    }
    o.material = cloned.get(orig);
  });
  for (const orig of cloned.keys()) {
    if (typeof orig.dispose === 'function') orig.dispose();
  }
}

function buildResident(r, idx) {
  const who = r.agent || r.label || r.harness || `someone${idx}`;
  const state = classifyResident(r);
  const blocked = state === 'blocked';
  const asleep = state === 'asleep';
  const awake = state === 'awake';
  const rawState = String(r.state || r.status || '').trim();
  const working = awake && (r.working === true || rawState.toLowerCase() === 'working' || rawState.toLowerCase() === 'burning');
  const wrap = new THREE.Group();
  wrap.name = `resident:${who}`;
  wrap.userData.agent = who;
  wrap.userData.harness = String(r.harness || '').toLowerCase();
  wrap.userData.glowPhase = (hashStr(who) % 100) / 100 * Math.PI * 2;
  wrap.userData.session = r.session || null;       // live agents: the chat/inject join key
  wrap.userData.state = state;
  wrap.userData.stateWord = rawState || (blocked ? 'Down' : asleep ? 'At rest' : working ? 'Burning' : 'Idle');
  wrap.userData.project = String(r.project || r.workspace || '').trim();
  wrap.userData.box = String(r.box || '').trim();
  wrap.userData.blocked = blocked;
  wrap.userData.needsHelp = blocked;
  wrap.userData.asleep = asleep;
  wrap.userData.resting = asleep;
  wrap.userData.awake = awake;
  wrap.userData.active = awake;
  wrap.userData.working = working;
  wrap.userData.status = rawState || (blocked ? 'Down' : asleep ? 'At rest' : 'Idle');
  wrap.userData.face = r.face || '';

  const avatar = buildAvatar(r);
  // Proportioned to the house door (~0.9u tall) so figures and faces read clearly at 390px and 1440px.
  const sessions = Math.max(0, Number(r.sessions) || 0);
  const baseScale = blocked ? 1.64 : asleep ? 1.38 : 1.58;
  const scale = THREE.MathUtils.clamp(baseScale + sessions / 80, 1.35, 1.9);
  avatar.scale.setScalar(scale);
  if (asleep) {
    avatar.userData.baseY = -0.05; // settled / resting lower than upright awake figures
    avatar.position.y = -0.05;
    tintAvatar(avatar, _SLEEP_TINT, 0.34);
  } else if (blocked) {
    avatar.userData.baseY = 0;
    tintAvatar(avatar, _BLOCKED_TINT, 0.24);
  }
  wrap.add(avatar);
  wrap.userData.avatar = avatar;

  // Nameplate sits just above the avatar's actual top (measured, so it fits any kind).
  let top = 0.95;
  try { top = new THREE.Box3().setFromObject(avatar).max.y || top; } catch (_) { /* keep default */ }
  const label = makeNameLabel(who, r, state);
  label.position.set(0, top + (blocked ? 0.42 : 0.28), 0);
  wrap.add(label);
  wrap.userData.label = label; // the floating name tag (capNameTags may hide it)

  if (blocked) {
    const beaconMat = new THREE.MeshBasicMaterial({ color: 0xff5a4a });
    const beacon = new THREE.Mesh(new THREE.OctahedronGeometry(0.11, 0), beaconMat);
    beacon.name = 'blocked-beacon';
    beacon.position.set(0, top + 0.14, 0);
    beacon.userData.baseY = top + 0.14;
    wrap.add(beacon);
    wrap.userData.alertBeacon = beacon;
  }

  // Ground ring: crimson alert pulse for blocked, warm golden for working, sage-gold for awake idle, cool moon-blue for asleep.
  const ringColor = blocked ? 0xff5a4a : working ? 0xffe7a3 : asleep ? 0x6f84ad : 0xcfe89a;
  const glowMat = new THREE.MeshBasicMaterial({
    color: ringColor,
    transparent: true,
    opacity: blocked ? 0.62 : working ? 0.52 : asleep ? 0.26 : 0.32,
    depthWrite: false,
  });
  const glow = new THREE.Mesh(
    new THREE.RingGeometry(
      blocked ? 0.32 : asleep ? 0.26 : 0.30,
      blocked ? 0.54 : asleep ? 0.38 : 0.48,
      28,
    ),
    glowMat,
  );
  glow.rotation.x = -Math.PI / 2;
  glow.position.y = 0.02;
  glow.visible = true;
  wrap.add(glow);
  wrap.userData.glow = glow;

  return wrap;
}

// Build the whole gathering: sorted with blocked FIRST, then awake, then asleep, then name.
// Blocked and awake residents stand forward in the active arc; sleeping/quiet residents rest
// slightly back. When more than `max` live here, attach a visible "+N more" badge sprite so no
// resident vanishes silently.
export function buildResidents(residents, opts) {
  const o = opts || {};
  const max = Math.min(o.max || 8, 8);
  const spread = o.spread || 1.25;
  const facing = o.facing || 0;

  const group = new THREE.Group();
  group.name = 'residents';

  const sorted = sortResidents(residents);
  const total = sorted.length;
  const list = sorted.slice(0, max);
  const overflow = Math.max(0, total - list.length);
  group.userData.count = list.length;
  group.userData.total = total;
  group.userData.overflow = overflow;
  group.userData.blockedCount = sorted.filter((r) => classifyResident(r) === 'blocked').length;
  group.userData.awakeCount = sorted.filter((r) => classifyResident(r) === 'awake').length;
  group.userData.asleepCount = sorted.filter((r) => classifyResident(r) === 'asleep').length;
  if (!list.length) return group; // empty house: a valid, empty gathering

  const frontList = list.filter((r) => classifyResident(r) !== 'asleep'); // blocked first, then awake
  const asleepList = list.filter((r) => classifyResident(r) === 'asleep');

  const placeArc = (items, zOffset, arcSpread, startIdx) => {
    const n = items.length;
    items.forEach((r, i) => {
      const res = buildResident(r, startIdx + i);
      const t = n === 1 ? 0 : (i / (n - 1)) * 2 - 1;
      const angle = t * 0.72;
      const x = n === 1 ? 0 : Math.sin(angle) * arcSpread;
      const z = zOffset + (n === 1 ? 0 : Math.cos(angle) * 0.35 - 0.15);
      res.position.set(x, 0, z);
      const jitter = (hashStr(res.userData.agent) % 100 / 100 - 0.5) * 0.28;
      res.rotation.y = facing + angle * 0.3 + jitter; // face outward toward the plaza/camera
      group.add(res);
    });
  };

  if (frontList.length && asleepList.length) {
    placeArc(frontList, 0.55, spread, 0);
    placeArc(asleepList, -0.35, Math.max(0.8, spread * 0.85), frontList.length);
  } else if (frontList.length) {
    placeArc(frontList, 0.45, spread, 0);
  } else {
    placeArc(asleepList, 0.25, spread * 0.9, 0);
  }

  if (overflow > 0) {
    const badgeText = `+${overflow} more`;
    const badge = makeOverflowBadge(badgeText);
    badge.name = 'residents-overflow';
    badge.position.set(0, 2.35, 0.75);
    badge.userData.overflowBadge = true;
    badge.userData.overflow = overflow;
    badge.userData.text = badgeText;
    group.add(badge);
    group.userData.overflowBadge = badge;
  }

  group.rotation.y = facing;
  return group;
}

const PROJECT_TINTS = [0xd9923e, 0x5fa86a, 0x5b86d4, 0x9a6bd0, 0xc86b54, 0x46b3a3, 0xd4a44a, 0x7c8fd6];

function makeProjectSign(name, count) {
  const c = makeCanvas(280, 68);
  const ctx = c.getContext('2d');
  ctx.clearRect(0, 0, 280, 68);
  ctx.fillStyle = 'rgba(34,25,18,0.88)';
  roundRect(ctx, 6, 8, 268, 52, 14);
  ctx.fill();
  ctx.strokeStyle = 'rgba(231,183,95,0.72)';
  ctx.lineWidth = 2;
  roundRect(ctx, 6, 8, 268, 52, 14);
  ctx.stroke();
  ctx.font = '700 22px system-ui, sans-serif';
  ctx.textAlign = 'center';
  ctx.textBaseline = 'middle';
  ctx.fillStyle = '#ffe7a3';
  ctx.fillText(truncate(`${name} · ${count}`, 22), 140, 35);
  const tex = new THREE.CanvasTexture(c);
  tex.needsUpdate = true;
  const sp = new THREE.Sprite(new THREE.SpriteMaterial({ map: tex, transparent: true, depthTest: false }));
  sp.scale.set(2.05, 0.5, 1);
  sp.renderOrder = 10;
  return sp;
}

function layoutClusterOffsets(n, step) {
  if (n <= 0) return [];
  if (n === 1) return [{ x: 0, z: 0 }];
  if (n <= 6) {
    const r = Math.max(step * 0.65, step / (2 * Math.sin(Math.PI / n)));
    return Array.from({ length: n }, (_, i) => {
      const a = (i / n) * Math.PI * 2 + Math.PI / 2;
      return { x: Math.cos(a) * r, z: Math.sin(a) * r };
    });
  }
  const out = [{ x: 0, z: 0 }];
  let ring = 1;
  while (out.length < n) {
    const r = ring * step;
    const cap = Math.max(6, Math.floor((2 * Math.PI * r) / step));
    const take = Math.min(cap, n - out.length);
    for (let i = 0; i < take; i++) {
      const a = (i / take) * Math.PI * 2 + (ring * 0.35);
      out.push({ x: Math.cos(a) * r, z: Math.sin(a) * r });
    }
    ring += 1;
  }
  return out;
}

function placeClusterCenters(clusters) {
  const g = clusters.length;
  if (g === 0) return [];
  if (g === 1) return [{ x: 0, z: 0 }];
  if (g === 2) {
    const sep = clusters[0].radius + clusters[1].radius + 1.5;
    return [{ x: -sep / 2, z: 0 }, { x: sep / 2, z: 0 }];
  }
  const ringCenters = (items, minR, phase) => {
    const k = items.length;
    if (k === 1) return [{ x: 0, z: 0 }];
    let needed = minR;
    for (let i = 0; i < k; i++) {
      const j = (i + 1) % k;
      const chord = items[i].radius + items[j].radius + 1.25;
      const rForChord = chord / (2 * Math.sin(Math.PI / k));
      if (rForChord > needed) needed = rForChord;
    }
    return items.map((_, i) => {
      const a = phase + (i / k) * Math.PI * 2;
      return { x: Math.cos(a) * needed, z: Math.sin(a) * needed };
    });
  };
  if (g <= 7) return ringCenters(clusters, 2.8, Math.PI * 0.15);
  const innerN = Math.min(3, Math.floor(g / 3));
  const inner = clusters.slice(0, innerN);
  const outer = clusters.slice(innerN);
  const innerPos = ringCenters(inner, 2.0, 0);
  const innerExtent = inner.reduce((mx, c, idx) => Math.max(mx, Math.hypot(innerPos[idx].x, innerPos[idx].z) + c.radius), 0);
  const outerMaxR = outer.reduce((mx, c) => Math.max(mx, c.radius), 0);
  const outerPos = ringCenters(outer, innerExtent + outerMaxR + 1.35, Math.PI / Math.max(1, outer.length));
  return innerPos.concat(outerPos);
}

export function buildSquareCrowd(agents, opts) {
  const o = opts || {};
  const step = o.step || 1.15;
  const root = new THREE.Group();
  root.name = 'square-crowd';
  const raw = Array.isArray(agents) ? agents : [];
  const activeList = raw.filter((a) => a && (a.agent || a.label) && a.resting !== true && classifyResident(a) !== 'asleep');

  const byProj = new Map();
  for (const a of activeList) {
    const proj = String(a.project || a.workspace || '').trim() || 'no project';
    if (!byProj.has(proj)) byProj.set(proj, []);
    byProj.get(proj).push(a);
  }
  const projectNames = Array.from(byProj.keys()).sort((a, b) => {
    if (a === 'no project') return 1;
    if (b === 'no project') return -1;
    return a.localeCompare(b);
  });

  const clusters = projectNames.map((proj) => {
    const members = sortResidents(byProj.get(proj));
    const offsets = layoutClusterOffsets(members.length, step);
    const maxOff = offsets.reduce((mx, p) => Math.max(mx, Math.hypot(p.x, p.z)), 0);
    return { proj, members, offsets, radius: maxOff + 0.72 };
  });
  const centers = placeClusterCenters(clusters);
  const figureByAgent = new Map();

  clusters.forEach((cl, ci) => {
    const center = centers[ci];
    const cg = new THREE.Group();
    cg.name = `project:${cl.proj}`;
    cg.position.set(center.x, 0, center.z);
    cg.userData.project = cl.proj;
    cg.userData.count = cl.members.length;

    const padColor = PROJECT_TINTS[hashStr(cl.proj) % PROJECT_TINTS.length];
    const pad = new THREE.Mesh(
      new THREE.CircleGeometry(cl.radius + 0.25, 36),
      new THREE.MeshBasicMaterial({ color: padColor, transparent: true, opacity: 0.16, depthWrite: false }),
    );
    pad.rotation.x = -Math.PI / 2;
    pad.position.y = 0.025;
    cg.add(pad);

    const rim = new THREE.Mesh(
      new THREE.RingGeometry(cl.radius + 0.20, cl.radius + 0.29, 36),
      new THREE.MeshBasicMaterial({ color: padColor, transparent: true, opacity: 0.42, depthWrite: false }),
    );
    rim.rotation.x = -Math.PI / 2;
    rim.position.y = 0.028;
    cg.add(rim);

    cl.members.forEach((m, mi) => {
      const fig = buildResident(m, mi);
      const off = cl.offsets[mi];
      fig.position.set(off.x, 0, off.z);
      fig.rotation.y = Math.atan2(-center.x - off.x, 12 - (center.z + off.z)) * 0.35;
      cg.add(fig);
      figureByAgent.set(fig.userData.agent, fig);
    });

    const sign = makeProjectSign(cl.proj, cl.members.length);
    sign.position.set(0, 0.55, cl.radius + 0.48);
    sign.userData.projectSign = cl.proj;
    cg.add(sign);

    root.add(cg);
  });

  root.userData.count = activeList.length;
  root.userData.projects = projectNames;
  root.userData.figureByAgent = figureByAgent;
  return root;
}

const TAG_NEAR_DIST = 11;
let _selectedAgent = null;
const _tagDir = new THREE.Vector3();
const _tagPos = new THREE.Vector3();

export function selectVillageResident(name) {
  _selectedAgent = name ? String(name) : null;
}

export function getSelectedVillageResident() {
  return _selectedAgent;
}

// A press on a 3D resident figure selects that resident so its label pins clearly.
export function pressVillageTags(hitObject) {
  for (let o = hitObject; o; o = o.parent) {
    if (o.userData && o.userData.avatar && o.userData.agent) {
      _selectedAgent = o.userData.agent;
      return;
    }
  }
}

export function layoutVillageTags(scene, camera) {
  if (!scene || !camera) return;
  const figs = [];
  scene.traverse((o) => {
    if (o.userData && o.userData.avatar && o.userData.label) figs.push(o);
  });
  const camPos = camera.position;
  camera.getWorldDirection(_tagDir);
  let nearest = null;
  let nearestD = Infinity;
  let chosen = null;

  for (const f of figs) {
    if (f.userData.tagMore) f.userData.tagMore.visible = false;
    const isChosen = !!(_selectedAgent && f.userData.agent === _selectedAgent);
    f.userData.selected = isChosen;
    if (isChosen) chosen = f;
    f.getWorldPosition(_tagPos);
    _tagPos.sub(camPos);
    const d = _tagPos.length();
    if (d > 0 && d <= TAG_NEAR_DIST && d < nearestD && _tagPos.normalize().dot(_tagDir) > 0.15) {
      nearestD = d;
      nearest = f;
    }
  }

  for (const f of figs) {
    const show = (f === chosen) || (f === nearest);
    f.userData.label.visible = show;
    if (f.userData.glow) {
      if (f === chosen) {
        f.userData.glow.scale.setScalar(1.38);
      } else {
        f.userData.glow.scale.setScalar(1.0);
      }
    }
  }
}

// Build the LIVE agents as a courtyard of clickable figures (one per agent record).
export function buildLiveFigures(agents, opts) {
  const o = opts || {};
  const group = new THREE.Group();
  group.name = 'live-agents';
  const list = sortResidents((Array.isArray(agents) ? agents : []).filter((a) => a && (a.label || a.agent)));
  group.userData.count = list.length;

  // Huddle mode (office desks): a tight cluster of a team around its desk, facing it (+Z).
  if (opts && opts.huddle) {
    const r = opts.radius || 0.85;
    const n = list.length;
    list.forEach((a, k) => {
      const fig = buildResident({ agent: a.label || a.agent, harness: a.harness, sessions: 0,
        avatar: a.avatar, tint: a.tint, accent: a.accent, face: a.face, session: a.session,
        status: a.status, awake: a.awake, blocked: a.blocked }, k);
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
      const rec = { agent: a.label || a.agent, harness: a.harness, sessions: 0,
                    avatar: a.avatar, tint: a.tint, accent: a.accent, face: a.face, session: a.session,
                    status: a.status, awake: a.awake, blocked: a.blocked };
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
    if (ud.avatar) animateAvatar(ud.avatar, t, { asleep: !!ud.asleep, blocked: !!ud.blocked });
    if (ud.alertBeacon) {
      ud.alertBeacon.rotation.y = t * 2.4;
      ud.alertBeacon.position.y = (ud.alertBeacon.userData.baseY || 1.1) + Math.sin(t * 4.5 + (ud.glowPhase || 0)) * 0.04;
    }
    // Presence glow: urgent crimson pulse when blocked, warm pulse while working, calm ring when awake idle or asleep.
    const glow = ud.glow;
    if (glow) {
      if (ud.blocked) {
        glow.visible = true;
        glow.material.opacity = 0.48 + 0.30 * Math.sin(t * 5.2 + (ud.glowPhase || 0));
      } else if (ud.working) {
        glow.visible = true;
        glow.material.opacity = 0.42 + 0.22 * Math.sin(t * 3.0 + (ud.glowPhase || 0));
      } else if (ud.asleep) {
        glow.visible = true;
        glow.material.opacity = 0.20 + 0.06 * Math.sin(t * 0.9 + (ud.glowPhase || 0));
      } else if (ud.awake) {
        glow.visible = true;
        glow.material.opacity = 0.32;
      } else if (glow.visible) {
        glow.material.opacity = Math.max(0, glow.material.opacity - 0.03);
        if (glow.material.opacity <= 0.01) glow.visible = false;
      }
    }
  });
}

// --- Resident nameplate (face + name + exact Agents page state badge) --------
function makeNameLabel(name, r, stateHint) {
  const c = makeCanvas(360, 96);
  const ctx = c.getContext('2d');
  ctx.clearRect(0, 0, 360, 96);
  const state = typeof stateHint === 'string'
    ? stateHint
    : stateHint === true
      ? 'asleep'
      : r
        ? classifyResident(r)
        : 'awake';
  const isBlocked = state === 'blocked';
  const isAsleep = state === 'asleep';
  const isWorking = state === 'awake' && r && String(r.status || '').trim().toLowerCase() === 'working';
  ctx.fillStyle = isBlocked
    ? 'rgba(64,18,16,0.94)'
    : isAsleep
      ? 'rgba(24,30,48,0.88)'
      : 'rgba(38,26,16,0.90)';
  roundRect(ctx, 8, 8, 344, 80, 16);
  ctx.fill();
  ctx.strokeStyle = isBlocked
    ? 'rgba(255,106,90,0.92)'
    : isAsleep
      ? 'rgba(130,162,216,0.72)'
      : isWorking
        ? 'rgba(141,240,160,0.82)'
        : 'rgba(231,183,95,0.75)';
  ctx.lineWidth = 2.5;
  roundRect(ctx, 8, 8, 344, 80, 16);
  ctx.stroke();

  const face = r && r.face ? String(r.face).trim() : '';
  const title = face ? `${face}  ${String(name || '')}` : String(name || '');
  ctx.font = '700 26px system-ui, sans-serif';
  ctx.textAlign = 'center';
  ctx.textBaseline = 'middle';
  ctx.fillStyle = isBlocked ? '#ffd8d2' : isAsleep ? '#d4e2fa' : '#fff2c2';
  ctx.fillText(truncate(title, 22), 180, 36);

  const bits = [];
  const stateWord = r && (r.state || r.status) ? String(r.state || r.status).trim() : '';
  if (stateWord || isBlocked) {
    bits.push(stateWord || (isBlocked ? 'Down' : isAsleep ? 'At rest' : isWorking ? 'Burning' : 'Idle'));
  }
  if (r && (r.project || r.workspace)) bits.push(String(r.project || r.workspace));
  else if (r && r.harness) bits.push(String(r.harness));
  if (bits.length) {
    ctx.font = '600 18px system-ui, sans-serif';
    ctx.fillStyle = isBlocked ? '#ff9a8a' : isAsleep ? '#9ab6e8' : isWorking ? '#8df0a0' : '#ebd09a';
    ctx.fillText(truncate(bits.join(' · '), 30), 180, 66);
  }
  const tex = new THREE.CanvasTexture(c);
  tex.needsUpdate = true;
  const mat = new THREE.SpriteMaterial({ map: tex, transparent: true, depthTest: false });
  const sp = new THREE.Sprite(mat);
  sp.scale.set(1.75, 0.47, 1);
  sp.renderOrder = 11;
  return sp;
}

// Visible "+N more" badge sprite above a house's resident arc when residents exceed the 8-figure cap.
function makeOverflowBadge(text) {
  const c = makeCanvas(220, 64);
  const ctx = c.getContext('2d');
  ctx.clearRect(0, 0, 220, 64);
  ctx.fillStyle = 'rgba(48,30,16,0.92)';
  roundRect(ctx, 8, 8, 204, 48, 22);
  ctx.fill();
  ctx.strokeStyle = 'rgba(255,215,128,0.88)';
  ctx.lineWidth = 2.5;
  roundRect(ctx, 8, 8, 204, 48, 22);
  ctx.stroke();
  ctx.font = '700 24px system-ui, sans-serif';
  ctx.textAlign = 'center';
  ctx.textBaseline = 'middle';
  ctx.fillStyle = '#ffe7a3';
  ctx.fillText(String(text || ''), 110, 33);
  const tex = new THREE.CanvasTexture(c);
  tex.needsUpdate = true;
  const mat = new THREE.SpriteMaterial({ map: tex, transparent: true, depthTest: false });
  const sp = new THREE.Sprite(mat);
  sp.scale.set(1.35, 0.4, 1);
  sp.renderOrder = 12;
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
