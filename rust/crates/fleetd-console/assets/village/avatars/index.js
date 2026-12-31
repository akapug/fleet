// avatars/index.js — the avatar registry + shared idle animator for Pack Commons residents.
//
// operator's model: residents are people by DEFAULT; an agent may CHOOSE another avatar from
// a curated set ("within reason"). The server reads each agent's choice (kind + optional
// tint) and puts it on the resident record; here we resolve kind -> builder, build a
// deterministic spec, and hand back a THREE.Group. One shared animateAvatar() drives every
// kind via a common userData contract (parts:{head,tail,arms[],ears[]} + bob/sway phases),
// so adding a new avatar is: drop a `{kind}.js` exporting {meta, build} + register it below.
import * as THREE from 'three';
import * as human from './human.js';
import * as dog from './dog.js';
// Curated creature set — same {meta, build} contract, authored as separate modules.
import * as cat from './cat.js';
import * as owl from './owl.js';
import * as fox from './fox.js';
import * as robot from './robot.js';

const MODULES = [human, dog, cat, owl, fox, robot];
const REGISTRY = {};
for (const m of MODULES) {
  if (m && m.meta && typeof m.build === 'function') REGISTRY[m.meta.kind] = m;
}
export const DEFAULT_KIND = 'human';
export const AVATAR_KINDS = Object.keys(REGISTRY);

// Harness -> default tint, used only when an agent hasn't chosen its own. Keeps the
// nice per-harness coloring while letting humans be the default SHAPE.
const HARNESS_TINT = {
  claude: 0xd9923e, // warm amber
  codex:  0x5fa86a, // cool green
  hermes: 0x9a6bd0, // violet
  gemini: 0x5b86d4, // blue
};
const STONE = 0x9c948a;

function hashStr(s) {
  let h = 2166136261;
  for (let i = 0; i < s.length; i++) { h ^= s.charCodeAt(i); h = Math.imul(h, 16777619); }
  return (h >>> 0);
}
function rngFrom(seed) {
  let x = seed || 1;
  return () => { x ^= x << 13; x ^= x >>> 17; x ^= x << 5; return ((x >>> 0) % 100000) / 100000; };
}
function darken(hex, f) {
  const r = ((hex >> 16) & 0xff) * f, g = ((hex >> 8) & 0xff) * f, b = (hex & 0xff) * f;
  return (Math.round(r) << 16) | (Math.round(g) << 8) | Math.round(b);
}
function parseColor(v, fallback) {
  if (v == null) return fallback;
  if (typeof v === 'number') return v;
  const s = String(v).trim().replace(/^#/, '');
  const n = parseInt(s, 16);
  return Number.isFinite(n) ? n : fallback;
}

// Resolve a resident record -> the avatar Group. `r` = { agent, harness, sessions,
// avatar?, tint?, accent? }. Unknown/blank kind falls back to the human default.
export function buildAvatar(r) {
  const rec = r || {};
  const kindReq = String(rec.avatar || '').toLowerCase().trim();
  const mod = REGISTRY[kindReq] || REGISTRY[DEFAULT_KIND];

  const seedKey = `${rec.agent || rec.harness || 'someone'}:${mod.meta.kind}`;
  const seed = hashStr(seedKey);
  const rand = rngFrom(seed);

  const harness = String(rec.harness || '').toLowerCase().trim();
  const coat = parseColor(rec.tint, HARNESS_TINT[harness] != null ? HARNESS_TINT[harness] : STONE);
  const accent = parseColor(rec.accent, darken(coat, 0.66));

  const spec = {
    rand, seed,
    sessions: Math.max(0, Number(rec.sessions) || 0),
    coat, accent, nose: 0x2a211b,
  };
  const g = mod.build(spec);
  g.userData.kind = mod.meta.kind;
  return g;
}

// One idle animator for every kind. Reads the common userData contract.
// Blocked residents hold an upright alert stance; sleeping residents breathe slowly with a drooped head.
export function animateAvatar(group, t, opts) {
  const ud = group && group.userData;
  if (!ud || ud.bobPhase == null) return;
  const blocked = !!(opts && opts.blocked);
  const asleep = !blocked && !!(opts && opts.asleep);
  const p = ud.parts || {};
  if (blocked) {
    const bob = Math.sin(t * 3.2 + ud.bobPhase) * 0.012;
    group.position.y = (ud.baseY || 0) + bob;
    if (p.head) {
      p.head.rotation.x = -0.06;
      p.head.rotation.y = Math.sin(t * 7.5 + ud.bobPhase) * 0.22;
      p.head.rotation.z = 0;
    }
    if (p.tail) p.tail.rotation.y = 0;
    if (p.arms && p.arms.length) {
      p.arms.forEach((arm, i) => {
        arm.rotation.x = -0.65 + Math.sin(t * 5.0 + ud.bobPhase + i) * 0.12;
      });
    }
    return;
  }
  if (asleep) {
    const bob = Math.sin(t * 0.7 + ud.bobPhase) * 0.008;
    group.position.y = (ud.baseY || 0) + bob;
    if (p.head) {
      p.head.rotation.x = 0.32;
      p.head.rotation.y = 0;
      p.head.rotation.z = 0.14 + Math.sin(t * 0.5 + ud.bobPhase) * 0.02;
    }
    if (p.tail) p.tail.rotation.y = 0;
    if (p.arms && p.arms.length) p.arms.forEach((arm) => { arm.rotation.x = 0; });
    return;
  }
  const bob = Math.sin(t * 1.8 + ud.bobPhase) * 0.018;
  group.position.y = (ud.baseY || 0) + bob; // gentle breathing
  if (p.head) {
    p.head.rotation.x = 0;
    p.head.rotation.y = 0;
    p.head.rotation.z = Math.sin(t * 1.5 + ud.bobPhase) * 0.06; // curious nod
  }
  if (p.tail) p.tail.rotation.y = Math.sin(t * (ud.swaySpeed || 4) + ud.bobPhase) * 0.5; // wag
  if (p.arms && p.arms.length) {
    p.arms.forEach((arm, i) => {
      const dir = i % 2 === 0 ? 1 : -1; // opposite sway reads as shifting weight
      arm.rotation.x = Math.sin(t * (ud.swaySpeed || 1.6) + ud.bobPhase + i) * 0.14 * dir;
    });
  }
}
