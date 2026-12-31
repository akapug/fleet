// house.js — procedural low-poly houses for The Pack Commons.
// Every house is built from boxes/cones/cylinders only, flat-shaded, warm palette.
// A house knows how to react to vitals: chimney smoke (alive) + window light + grey-out (unreachable).
import * as THREE from 'three';
// Detailed cartoony-realism chassis models (the biggest-swing rebuild — real proportions, PBR
// metal/glass, spinning RGB fans, beveled detail). Keyed by their nodes.toml hardware slug.
import * as chCorsair from './chassis/corsair-4000d-am5.js';
import * as chZ840 from './chassis/hp-z840.js';
import * as chZ8 from './chassis/hp-z8.js';
import * as chThinkpad from './chassis/lenovo-chassisA-p14s.js';
const CHASSIS = {};
[chCorsair, chZ840, chZ8, chThinkpad].forEach((m) => { if (m && m.meta) CHASSIS[m.meta.kind] = m; });

// Warm 12-color palette. Earthy clay, ember, wheat, dusk. No external assets.
export const PALETTE = [
  0xc06b3e, // clay
  0xd98e4a, // amber
  0xe7b75f, // wheat
  0xb5532f, // brick
  0x8c4a32, // umber
  0xe9d7a8, // cream
  0xa3613c, // cedar
  0xcf7d4d, // terracotta
  0x7d4a2e, // walnut
  0xdba65b, // honey
  0x9c5a3c, // chestnut
  0xeac98e, // sand
];

// Roof tints, slightly cooled so roofs read against walls.
const ROOF_PALETTE = [0x8a5538, 0x96603c, 0x7e4d33, 0xa46741, 0x744730];

// ---- hardware houses: each box stylized as its real chassis (Smurfs-for-hardware) ----
// operator: "make them look like the actual boxes they represent." Sourced from per-machine
// appearance research + the real Corsair 4000D photo. A house with `hardware` set uses this
// palette + proportions and gets iconic-feature meshes; unknown/unset => the generic house.
function lam(color, opts) { return new THREE.MeshLambertMaterial({ color, flatShading: true, ...(opts || {}) }); }
function glow(color) { return new THREE.MeshBasicMaterial({ color }); } // emissive-look, no lights

// HSL->hex for the RGB-fan cycle (Corsair). h in [0,1].
function hsl(h, s, l) {
  const c = new THREE.Color(); c.setHSL(h, s, l); return c;
}

const HARDWARE = {
  // Lenovo chassisA P14s (the hub) — low wide matte-black slab, two crimson dots.
  'lenovo-chassisA-p14s': {
    w: 2.7, d: 2.1, h: 1.05, wall: 0x1a1a1c, roof: 0x2b2b2e, accent: 0xe42022,
    features(g, c) {
      const { w, d, wallH } = c;
      // red TrackPoint nub on a short chimney post, dead-center on the roof
      const post = new THREE.Mesh(new THREE.CylinderGeometry(0.12, 0.14, 0.22, 8), lam(0x2b2b2e));
      post.position.set(0, wallH + wallH * 0.42 + 0.11, 0); g.add(post);
      const nub = new THREE.Mesh(new THREE.IcosahedronGeometry(0.12, 0), glow(0xe42022));
      nub.position.set(0, wallH + wallH * 0.42 + 0.28, 0); g.add(nub);
      g.userData.statusGlow = [nub.material]; // pulse with "alive"
      // silver chassisA plaque beside the door + a tiny red 'i' dot
      const plaque = new THREE.Mesh(new THREE.BoxGeometry(w * 0.34, wallH * 0.2, 0.05), lam(0xb8bbbf));
      plaque.position.set(-w * 0.26, wallH * 0.5, d / 2 + 0.03); g.add(plaque);
      const idot = new THREE.Mesh(new THREE.IcosahedronGeometry(0.035, 0), glow(0xe42022));
      idot.position.set(-w * 0.12, wallH * 0.56, d / 2 + 0.06); g.add(idot);
      // a tidy row of three small keyboard-grid windows
      const winMat = new THREE.MeshBasicMaterial({ color: 0x3a3a3d });
      for (let i = 0; i < 3; i++) {
        const win = new THREE.Mesh(new THREE.PlaneGeometry(0.34, 0.26), winMat);
        win.position.set((i - 1) * 0.5, wallH * 0.62, d / 2 + 0.015); g.add(win);
        const frame = new THREE.Mesh(new THREE.PlaneGeometry(0.4, 0.32), lam(0xb8bbbf, { side: THREE.DoubleSide }));
        frame.position.set((i - 1) * 0.5, wallH * 0.62, d / 2 + 0.008); g.add(frame);
      }
    },
  },
  // Corsair 4000D Airflow (spot/AM5) — black mesh tower, 3 stacked RGB fans, glass side.
  'corsair-4000d-am5': {
    w: 1.9, d: 2.1, h: 2.5, wall: 0x121214, roof: 0x1a1a1d, accent: 0x33ccff, keep3d: true,
    features(g, c) {
      const { w, d, wallH } = c;
      // the hero cue: three vertically-stacked RGB fans behind the mesh front (+Z)
      const fans = [];
      for (let i = 0; i < 3; i++) {
        const ring = new THREE.Mesh(new THREE.TorusGeometry(0.26, 0.05, 8, 20), lam(0x2a2a2e));
        ring.position.set(0, wallH * (0.26 + i * 0.26), d / 2 + 0.02); g.add(ring);
        const disc = new THREE.Mesh(new THREE.CircleGeometry(0.24, 20), glow(0x33ccff));
        disc.position.set(0, wallH * (0.26 + i * 0.26), d / 2 + 0.015); g.add(disc);
        // a little hub + blades hint
        const hub = new THREE.Mesh(new THREE.IcosahedronGeometry(0.06, 0), lam(0x101012));
        hub.position.set(0, wallH * (0.26 + i * 0.26), d / 2 + 0.03); g.add(hub);
        fans.push(disc.material);
      }
      g.userData.rgbFans = fans; // hue-cycled in updateHardware
      // smoked tempered-glass side panel (the left window)
      const glass = new THREE.Mesh(
        new THREE.PlaneGeometry(d * 0.7, wallH * 0.7),
        new THREE.MeshBasicMaterial({ color: 0x3a4a55, transparent: true, opacity: 0.5, side: THREE.DoubleSide }),
      );
      glass.position.set(-w / 2 - 0.01, wallH * 0.52, 0); glass.rotation.y = -Math.PI / 2; g.add(glass);
    },
  },
  // HP Z840 (the tall one) — tall narrow big-iron, aluminum handle, slotted grille, blue Z.
  'hp-z840': {
    w: 1.7, d: 1.9, h: 2.6, wall: 0x1c1c1e, roof: 0x9ca3aa, accent: 0x2d6cdf,
    features(g, c) { hpTower(g, c, { handle: 0x9ca3aa, badge: 0x2d6cdf, slots: 4 }); },
  },
  // HP Z8 G4 (lowears) — tall vertical-fin tower, silver handle, cyan Z + status lights.
  'hp-z8': {
    w: 2.0, d: 2.0, h: 3.0, wall: 0x23262b, roof: 0x34383e, accent: 0x0096d6,
    features(g, c) { hpTower(g, c, { handle: 0x8a9099, badge: 0x0096d6, slots: 4, statusDots: true }); },
  },
};

// ---- painted chassis "faces": a procedural CanvasTexture of each machine's real front, so
// the house reads as THAT box to anyone (operator: "recognizable to me but not others"). Flat +
// detailed = the 2.5D-game feel. Drawn with canvas primitives only (offline). ------------------
function hex(n) { return '#' + (n >>> 0).toString(16).padStart(6, '0'); }
function roundedRect(x, rx, ry, w, h, r) { x.beginPath(); x.moveTo(rx + r, ry);
  x.arcTo(rx + w, ry, rx + w, ry + h, r); x.arcTo(rx + w, ry + h, rx, ry + h, r);
  x.arcTo(rx, ry + h, rx, ry, r); x.arcTo(rx, ry, rx + w, ry, r); x.closePath(); }

function makeFaceTexture(kind, wall, accent) {
  const c = document.createElement('canvas'); c.width = 256; c.height = 256;
  const x = c.getContext('2d');
  x.fillStyle = hex(wall); x.fillRect(0, 0, 256, 256);
  const acc = hex(accent);
  if (kind === 'corsair-4000d-am5') {
    // fine airflow mesh (dot grid) + 3 RGB fan rings + sail logo
    x.fillStyle = 'rgba(255,255,255,0.05)';
    for (let yy = 14; yy < 256; yy += 12) for (let xx = 14; xx < 256; xx += 12) { x.beginPath(); x.arc(xx, yy, 1.6, 0, 7); x.fill(); }
    const fanCols = ['#ff5a5a', '#5aff8c', '#5a8cff'];
    [70, 138, 206].forEach((cy, i) => { x.strokeStyle = '#2a2a2e'; x.lineWidth = 8; x.beginPath(); x.arc(128, cy, 30, 0, 7); x.stroke();
      x.fillStyle = fanCols[i]; x.globalAlpha = 0.85; x.beginPath(); x.arc(128, cy, 24, 0, 7); x.fill(); x.globalAlpha = 1;
      x.fillStyle = '#101012'; x.beginPath(); x.arc(128, cy, 7, 0, 7); x.fill(); });
    x.fillStyle = '#e8e8ea'; x.font = 'bold 13px system-ui'; x.textAlign = 'center'; x.fillText('CORSAIR', 128, 248);
  } else if (kind === 'hp-z840' || kind === 'hp-z8') {
    // vertical slot grille + bright Z badge
    x.fillStyle = 'rgba(0,0,0,0.35)';
    for (let xx = 22; xx < 234; xx += 16) x.fillRect(xx, 30, 7, 170);
    x.strokeStyle = 'rgba(255,255,255,0.08)'; x.lineWidth = 1;
    for (let xx = 22; xx < 234; xx += 16) x.strokeRect(xx, 30, 7, 170);
    roundedRect(x, 92, 206, 72, 40, 8); x.fillStyle = acc; x.fill();
    x.fillStyle = '#fff'; x.font = 'italic bold 30px Georgia'; x.textAlign = 'center'; x.fillText('Z', 128, 236);
    x.fillStyle = '#9ca3aa'; x.fillRect(40, 12, 176, 10); // handle hint
  } else if (kind === 'lenovo-chassisA-p14s') {
    // a laptop face: screen band + keyboard deck + red TrackPoint + wordmark
    x.fillStyle = '#0a0a0c'; roundedRect(x, 24, 18, 208, 96, 8); x.fill();         // screen
    x.fillStyle = '#1c1c1f'; roundedRect(x, 16, 124, 224, 116, 10); x.fill();      // deck
    x.fillStyle = '#2b2b2e';
    for (let r = 0; r < 4; r++) for (let cc = 0; cc < 11; cc++) { roundedRect(x, 30 + cc * 18, 134 + r * 20, 14, 15, 3); x.fill(); }
    x.fillStyle = '#e42022'; x.beginPath(); x.arc(128, 178, 6, 0, 7); x.fill();    // TrackPoint
    x.fillStyle = '#c9ccd0'; x.font = 'bold 12px system-ui'; x.textAlign = 'left'; x.fillText('chassisA', 30, 105);
    x.fillStyle = '#e42022'; x.beginPath(); x.arc(95, 101, 2.4, 0, 7); x.fill();   // the red 'i' dot
  }
  const t = new THREE.CanvasTexture(c); t.needsUpdate = true; return t;
}

// A 3D doorbell beside the door of a WAKEABLE box: a little brass bell on a post that you can
// click to RING (a real Wake-on-LAN packet). Placed at the house's front edge from its bbox so it
// works for any chassis/house size. Tagged userData.doorbell so the village raycast rings it.
function addDoorbell(group) {
  let box; try { box = new THREE.Box3().setFromObject(group); } catch (_) { return; }
  const fz = Number.isFinite(box.max.z) ? box.max.z : 1;
  const fx = Number.isFinite(box.max.x) ? box.max.x * 0.5 : 0.6;
  const bell = new THREE.Group(); bell.name = 'doorbell';
  const postMat = new THREE.MeshStandardMaterial({ color: 0x6e5a3c, roughness: 0.7, metalness: 0.3 });
  const post = new THREE.Mesh(new THREE.CylinderGeometry(0.03, 0.03, 0.95, 6), postMat);
  post.position.y = 0.47; bell.add(post);
  const arm = new THREE.Mesh(new THREE.BoxGeometry(0.18, 0.03, 0.03), postMat);
  arm.position.set(0.08, 0.92, 0); bell.add(arm);
  const swing = new THREE.Group(); swing.position.set(0.16, 0.92, 0); bell.add(swing); // pivot for the ring
  const bellMat = new THREE.MeshStandardMaterial({ color: 0xd9a441, roughness: 0.3, metalness: 0.85, emissive: 0x6a4410, emissiveIntensity: 0.7 });
  const dome = new THREE.Mesh(new THREE.SphereGeometry(0.13, 14, 10, 0, Math.PI * 2, 0, Math.PI / 2), bellMat);
  dome.rotation.x = Math.PI; dome.position.y = -0.02; swing.add(dome);
  const clap = new THREE.Mesh(new THREE.SphereGeometry(0.035, 8, 6), bellMat);
  clap.position.y = -0.14; swing.add(clap);
  bell.position.set(fx + 0.12, 0, fz + 0.05);
  bell.traverse((o) => { o.userData.doorbell = group.userData.houseId; });
  group.add(bell);
  group.userData.doorbellSwing = swing; // the village swings this when rung
}

// A bold dark cartoon outline: an inverted-hull clone (BackSide, scaled out) behind a mesh.
function addOutline(group, mesh, scale) {
  const o = new THREE.Mesh(mesh.geometry, new THREE.MeshBasicMaterial({ color: 0x140f0a, side: THREE.BackSide }));
  o.position.copy(mesh.position); o.rotation.copy(mesh.rotation);
  o.scale.copy(mesh.scale).multiplyScalar(scale || 1.05);
  group.add(o);
}

// Shared HP-workstation styling (Z840 / Z8): top carry-handle bar, vertical-slot grille
// front (door + windows in one), and a bright Z badge under the eave.
function hpTower(g, c, o) {
  const { w, d, wallH } = c;
  // carry-handle bar across the top-front, just under the eave
  const handle = new THREE.Mesh(new THREE.CylinderGeometry(0.07, 0.07, w * 0.92, 8), lam(o.handle));
  handle.rotation.z = Math.PI / 2;
  handle.position.set(0, wallH + 0.06, d / 2 - 0.1); g.add(handle);
  // vertical-slot grille on the front face (the perforated intake)
  const panel = new THREE.Mesh(new THREE.BoxGeometry(w * 0.74, wallH * 0.74, 0.06), lam(0x141417));
  panel.position.set(0, wallH * 0.46, d / 2 + 0.02); g.add(panel);
  for (let i = 0; i < o.slots; i++) {
    const slot = new THREE.Mesh(new THREE.BoxGeometry(0.07, wallH * 0.6, 0.04), lam(o.handle));
    slot.position.set((i - (o.slots - 1) / 2) * (w * 0.62 / o.slots), wallH * 0.46, d / 2 + 0.06);
    g.add(slot);
  }
  // bright Z badge under the eave
  const badge = new THREE.Mesh(new THREE.BoxGeometry(0.34, 0.26, 0.05), glow(o.badge));
  badge.position.set(w * 0.22, wallH * 0.84, d / 2 + 0.05); g.add(badge);
  g.userData.statusGlow = [badge.material];
  if (o.statusDots) {
    const dots = [];
    for (let i = 0; i < 3; i++) {
      const dot = new THREE.Mesh(new THREE.IcosahedronGeometry(0.04, 0), glow(i === 0 ? o.badge : 0xc9cdd2));
      dot.position.set(-w * 0.28, wallH * (0.3 + i * 0.1), d / 2 + 0.05); g.add(dot);
      dots.push(dot.material);
    }
    g.userData.statusGlow = [badge.material, ...dots];
  }
}

const WINDOW_LIT = 0xffe7a3;   // warm lamp glow
const WINDOW_DARK = 0x2b2018;  // unlit pane
const SMOKE_COLOR = 0xb9a89a;

// Deterministic per-id pseudo-random so a house keeps the same look between polls.
function hashStr(s) {
  let h = 2166136261;
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return (h >>> 0);
}
function rng(seed) {
  let x = seed || 1;
  return () => {
    x ^= x << 13; x ^= x >>> 17; x ^= x << 5;
    return ((x >>> 0) % 100000) / 100000;
  };
}

// Headless-safe canvas factory shared with residents.js so Node unit tests never need DOM.
export function makeCanvas(w, h) {
  if (typeof document !== 'undefined' && document.createElement) {
    const c = document.createElement('canvas');
    c.width = w; c.height = h;
    return c;
  }
  const noop = () => {};
  return {
    width: w, height: h,
    getContext: () => ({
      clearRect: noop, fillRect: noop, beginPath: noop, closePath: noop, moveTo: noop,
      lineTo: noop, arcTo: noop, arc: noop, fill: noop, stroke: noop, fillText: noop,
      createRadialGradient: () => ({ addColorStop: noop }),
      fillStyle: '', strokeStyle: '', lineWidth: 1, font: '', textAlign: '', textBaseline: '', globalAlpha: 1,
    }),
  };
}

// One smoke puff billboard sprite drawn procedurally (no texture file).
function makeSmokeTexture() {
  const c = makeCanvas(64, 64);
  const ctx = c.getContext('2d');
  const g = ctx.createRadialGradient(32, 32, 2, 32, 32, 30);
  g.addColorStop(0, 'rgba(220,210,200,0.9)');
  g.addColorStop(1, 'rgba(220,210,200,0)');
  ctx.fillStyle = g;
  ctx.fillRect(0, 0, 64, 64);
  const tex = new THREE.CanvasTexture(c);
  tex.needsUpdate = true;
  return tex;
}
let SMOKE_TEX = null;

// Build one house Group. `house` is a /api/world houses[] entry.
export function buildHouse(house) {
  const group = new THREE.Group();
  group.name = `house:${house.id}`;
  group.userData.houseId = house.id;
  group.userData.kind = house.kind;

  const seed = hashStr(house.id || 'x');
  const rand = rng(seed);
  const isHub = house.kind === 'hub';

  // Detailed chassis model (the real machine, cartoony-realism) — supersedes the box+painted
  // path for any node with a known hardware slug. Self-contained group (base y=0, faces +Z).
  const chassis = CHASSIS[house.hardware];
  if (chassis) {
    const model = chassis.build({ rand, seed });
    // The hub laptop is the agents' OFFICE: enlarge it so its keyboard is a walkable floor and
    // its screen is the town jumbotron (operator: "a much larger laptop relative to them").
    const HUB_OFFICE_SCALE = 2.6;
    if (isHub) model.scale.setScalar(HUB_OFFICE_SCALE);
    group.add(model);
    group.userData.chassis = model;          // fans/rgb/leds + office/screen for the animator
    const h = ((chassis.meta && chassis.meta.height) || 3.2) * (isHub ? HUB_OFFICE_SCALE : 1);
    const plate = makeLabel(house.id, isHub);
    plate.position.set(0, h + 0.6, 0);
    group.add(plate);
    group.userData.plate = plate;
    group.userData.maxWallH = h;
    group.userData.alive = true;
    applyVitals(group, house.vitals); // sets alive; chassis dim handled in applyVitals
    if (house.wakeable) addDoorbell(group); // ringable 3D doorbell (real WoL)
    return group;
  }

  // Caps drive scale a touch: more threads -> a slightly taller, wider house.
  const threads = (house.caps && house.caps.threads) || 8;
  const scale = THREE.MathUtils.clamp(0.8 + threads / 48, 0.85, 1.7);
  const hw = HARDWARE[house.hardware] || null; // this box's real chassis, if known

  let w, d, wallH, wallColor, roofColor;
  if (hw) {
    // Chassis-true proportions + palette (a touch larger for the hub).
    const f = isHub ? 1.4 : 1.25;
    w = hw.w * f; d = hw.d * f; wallH = hw.h * f;
    wallColor = hw.wall; roofColor = hw.roof;
  } else {
    w = (isHub ? 3.4 : 2.4) * scale;
    d = (isHub ? 3.4 : 2.4) * scale;
    wallH = (isHub ? 2.6 : 1.9) * scale;
    wallColor = PALETTE[seed % PALETTE.length];
    // NOTE: >>> (unsigned), NOT >> — hashStr returns an unsigned uint32; a SIGNED shift
    // goes negative when the high bit is set, and JS `negative % len` stays negative,
    // so ROOF_PALETTE[neg] === undefined -> baseRoofColor null -> setHex(null) -> BLACK roof.
    // (Bit it 3/4 houses whose hash had the high bit set; lowears's didn't, so it looked fine.)
    roofColor = ROOF_PALETTE[(seed >>> 3) % ROOF_PALETTE.length];
  }

  // Walls (box).
  const wallMat = new THREE.MeshLambertMaterial({ color: wallColor, flatShading: true });
  const walls = new THREE.Mesh(new THREE.BoxGeometry(w, wallH, d), wallMat);
  walls.position.y = wallH / 2;
  group.add(walls);
  group.userData.wallMat = wallMat;
  group.userData.baseWallColor = wallColor;

  // Roof (cone, 4-sided => a pyramid; flat shaded reads low-poly).
  const roofMat = new THREE.MeshLambertMaterial({ color: roofColor, flatShading: true, side: THREE.DoubleSide });
  const roof = new THREE.Mesh(
    new THREE.ConeGeometry(Math.max(w, d) * 0.78, wallH * 0.85, 4),
    roofMat,
  );
  roof.position.y = wallH + (wallH * 0.85) / 2;
  roof.rotation.y = Math.PI / 4;
  group.add(roof);
  group.userData.roofMat = roofMat;
  group.userData.baseRoofColor = roofColor;

  // Door (a thin dark box on the +Z face).
  const doorMat = new THREE.MeshLambertMaterial({ color: 0x3a2a1c, flatShading: true });
  const door = new THREE.Mesh(new THREE.BoxGeometry(w * 0.26, wallH * 0.55, 0.08), doorMat);
  door.position.set(0, (wallH * 0.55) / 2, d / 2 + 0.02);
  group.add(door);

  // Windows (emissive-ish via Basic material so they "glow" without lights).
  // Count scales with residents so a busy house literally has more lit windows.
  const winMat = new THREE.MeshBasicMaterial({ color: WINDOW_DARK });
  group.userData.winMat = winMat;
  if (hw) {
    // A painted, recognizable machine FACE on the +Z front (the 2.5D detail) ...
    const faceMat = new THREE.MeshBasicMaterial({
      map: makeFaceTexture(house.hardware, hw.wall, hw.accent), transparent: true,
    });
    const face = new THREE.Mesh(new THREE.PlaneGeometry(w * 0.94, wallH * 0.9), faceMat);
    face.position.set(0, wallH * 0.5, d / 2 + 0.03);
    group.add(face);
    // ... bold cartoon OUTLINES on the silhouette (the "cartoonier" edge) ...
    addOutline(group, walls, 1.06);
    addOutline(group, roof, 1.05);
    // ... and keep animated 3D accents only where they earn it (Corsair's RGB fans).
    if (hw.keep3d) hw.features(group, { w, d, wallH });
  } else {
    const winCount = Math.min(6, 1 + Math.round((house.residents_count || 0) / 3) + (isHub ? 2 : 0));
    const winGeo = new THREE.PlaneGeometry(0.32 * scale, 0.32 * scale);
    const faces = [
      { axis: 'z', sign: 1 }, { axis: 'z', sign: -1 },
      { axis: 'x', sign: 1 }, { axis: 'x', sign: -1 },
    ];
    for (let i = 0; i < winCount; i++) {
      const f = faces[i % faces.length];
      const win = new THREE.Mesh(winGeo, winMat);
      const lift = 0.55 + (Math.floor(i / faces.length) * 0.5);
      const along = (rand() - 0.5) * (f.axis === 'z' ? w : d) * 0.55;
      if (f.axis === 'z') {
        win.position.set(along, wallH * lift, f.sign * (d / 2 + 0.01));
        win.rotation.y = f.sign > 0 ? 0 : Math.PI;
      } else {
        win.position.set(f.sign * (w / 2 + 0.01), wallH * lift, along);
        win.rotation.y = f.sign > 0 ? Math.PI / 2 : -Math.PI / 2;
      }
      group.add(win);
    }
  }

  // Chimney (small box) + smoke anchor. Hardware houses skip the brick chimney (a computer
  // vents heat, not woodsmoke) but keep the rising "alive" plume from the top.
  const chimX = w * 0.28, chimZ = -d * 0.28;
  if (!hw) {
    const chimMat = new THREE.MeshLambertMaterial({ color: 0x4a3324, flatShading: true });
    const chimney = new THREE.Mesh(new THREE.BoxGeometry(0.3, wallH * 0.6, 0.3), chimMat);
    chimney.position.set(chimX, wallH + wallH * 0.3, chimZ);
    group.add(chimney);
  }

  // Smoke puffs: a column of billboard sprites that drift up and fade. Pre-built,
  // animated each frame by updateSmoke(); visibility toggled by vitals.
  if (!SMOKE_TEX) SMOKE_TEX = makeSmokeTexture();
  const smoke = new THREE.Group();
  smoke.position.set(chimX, wallH + wallH * 0.62, chimZ);
  const PUFFS = 5;
  for (let i = 0; i < PUFFS; i++) {
    const mat = new THREE.SpriteMaterial({
      map: SMOKE_TEX, color: SMOKE_COLOR, transparent: true, opacity: 0, depthWrite: false,
    });
    const sp = new THREE.Sprite(mat);
    sp.userData.phase = i / PUFFS + rand() * 0.1;
    sp.scale.setScalar(0.5);
    smoke.add(sp);
  }
  group.add(smoke);
  group.userData.smoke = smoke;

  // Hub gets a small flag pole (cylinder) so the center reads as the seat.
  if (isHub) {
    const poleMat = new THREE.MeshLambertMaterial({ color: 0x6a5038, flatShading: true });
    const pole = new THREE.Mesh(new THREE.CylinderGeometry(0.05, 0.05, wallH * 1.6, 6), poleMat);
    pole.position.set(0, wallH + (wallH * 0.85) + wallH * 0.8, 0);
    group.add(pole);
    const flagMat = new THREE.MeshLambertMaterial({ color: 0xe7b75f, flatShading: true, side: THREE.DoubleSide });
    const flag = new THREE.Mesh(new THREE.PlaneGeometry(0.7, 0.4), flagMat);
    flag.position.set(0.35, wallH + (wallH * 0.85) + wallH * 1.35, 0);
    group.add(flag);
  }

  // Nameplate sprite (procedural canvas — no font files needed beyond system UI font).
  const plate = makeLabel(house.id, isHub);
  plate.position.set(0, wallH + (wallH * 0.85) + 0.55, 0);
  group.add(plate);
  group.userData.plate = plate;

  group.userData.maxWallH = wallH;
  group.userData.frontZ = d / 2; // door is on the +Z face; residents cluster just outside it
  applyVitals(group, house.vitals);
  if (house.wakeable) addDoorbell(group); // ringable 3D doorbell (real WoL)
  return group;
}

// Procedural text label as a sprite (canvas texture, system font, no downloads).
export function makeLabel(text, isHub) {
  const c = makeCanvas(256, 64);
  const ctx = c.getContext('2d');
  ctx.clearRect(0, 0, 256, 64);
  ctx.fillStyle = isHub ? 'rgba(40,28,18,0.82)' : 'rgba(40,28,18,0.62)';
  roundRect(ctx, 8, 14, 240, 36, 10);
  ctx.fill();
  ctx.font = '600 26px system-ui, sans-serif';
  ctx.textAlign = 'center';
  ctx.textBaseline = 'middle';
  ctx.fillStyle = isHub ? '#ffe7a3' : '#ead9b8';
  ctx.fillText(String(text || ''), 128, 33);
  const tex = new THREE.CanvasTexture(c);
  tex.needsUpdate = true;
  const mat = new THREE.SpriteMaterial({ map: tex, transparent: true, depthTest: false });
  const sp = new THREE.Sprite(mat);
  sp.scale.set(2.2, 0.55, 1);
  sp.renderOrder = 10;
  return sp;
}

// Resting-occupant badge mounted over the house front door ("40 resting") so resting agents
// live inside the house (with lit windows + a clear door count) instead of crowding the doorstep.
function makeDoorBadge(restingCount) {
  const c = makeCanvas(220, 64);
  const ctx = c.getContext('2d');
  ctx.clearRect(0, 0, 220, 64);
  ctx.fillStyle = 'rgba(26,34,54,0.92)';
  roundRect(ctx, 8, 10, 204, 44, 20);
  ctx.fill();
  ctx.strokeStyle = 'rgba(231,196,120,0.85)';
  ctx.lineWidth = 2.5;
  roundRect(ctx, 8, 10, 204, 44, 20);
  ctx.stroke();
  ctx.font = '700 22px system-ui, sans-serif';
  ctx.textAlign = 'center';
  ctx.textBaseline = 'middle';
  ctx.fillStyle = '#ffe7a3';
  ctx.fillText(`${restingCount} at rest`, 110, 33);
  const tex = new THREE.CanvasTexture(c);
  tex.needsUpdate = true;
  const mat = new THREE.SpriteMaterial({ map: tex, transparent: true, depthTest: false });
  const sp = new THREE.Sprite(mat);
  sp.scale.set(1.55, 0.45, 1);
  sp.renderOrder = 12;
  sp.userData.doorBadge = true;
  sp.userData.restingCount = restingCount;
  sp.userData.text = `${restingCount} at rest`;
  return sp;
}

// Update a house's lit windows and resting-agent door badge. Disposes prior badge cleanly.
export function updateHouseOccupancy(group, restingCount, activeCount, needsHelpCount) {
  if (!group || !group.userData) return;
  const ud = group.userData;
  const resting = Math.max(0, Number(restingCount) || 0);
  const active = Math.max(0, Number(activeCount) || 0);
  const help = Math.max(0, Number(needsHelpCount) || 0);
  ud.restingCount = resting;
  ud.activeCount = active;
  ud.needsHelpCount = help;

  // Lit windows: warm amber glow whenever resting residents are home (or box is alive & busy);
  // softer lamp when reachable and empty; dark when unreachable.
  if (ud.winMat) {
    if (ud.alive === false) {
      ud.winMat.color.setHex(WINDOW_DARK);
    } else if (resting > 0) {
      ud.winMat.color.setHex(0xffd98a);
    } else if (active > 0 || help > 0) {
      ud.winMat.color.setHex(WINDOW_LIT);
    } else {
      ud.winMat.color.setHex(0x6e5a42);
    }
  }

  const prev = ud.doorBadge;
  if (prev && prev.userData && prev.userData.restingCount === resting && resting > 0) return;
  if (prev) {
    group.remove(prev);
    if (prev.material && prev.material.map && prev.material.map.dispose) prev.material.map.dispose();
    if (prev.material && prev.material.dispose) prev.material.dispose();
    ud.doorBadge = null;
  }
  if (resting > 0) {
    const badge = makeDoorBadge(resting);
    const fz = ud.frontZ || (ud.chassis ? 2.4 : 1.4);
    const fy = Math.min(ud.maxWallH ? ud.maxWallH * 0.72 : 1.4, 2.0);
    badge.position.set(0, fy, fz + 0.25);
    group.add(badge);
    ud.doorBadge = badge;
  }
}
function roundRect(ctx, x, y, w, h, r) {
  ctx.beginPath();
  ctx.moveTo(x + r, y);
  ctx.arcTo(x + w, y, x + w, y + h, r);
  ctx.arcTo(x + w, y + h, x, y + h, r);
  ctx.arcTo(x, y + h, x, y, r);
  ctx.arcTo(x, y, x + w, y, r);
  ctx.closePath();
}

// Apply (or re-apply) vitals to a built house. reachable:false => grey + dark + no smoke.
// vitals === null (e.g. hub with no pack row) => treated as "present but unprobed": warm, lit, gentle smoke.
export function applyVitals(group, vitals) {
  const reachable = vitals ? vitals.reachable !== false : true;
  const ud = group.userData;
  ud.alive = reachable;

  // Chassis houses carry their own PBR materials (no wallMat/winMat); dim the whole model when
  // the box is unreachable, otherwise leave it lit. (updateHardware reads ud.alive for glow.)
  if (ud.chassis) {
    if (ud.plate) ud.plate.material.opacity = reachable ? 1 : 0.5;
    return;
  }

  if (reachable) {
    ud.wallMat.color.setHex(ud.baseWallColor);
    ud.roofMat.color.setHex(ud.baseRoofColor);
    // Lit windows: a "free" claim glows fully; a busy claim glows steadier.
    const lit = vitals && vitals.claim && vitals.claim !== 'free' ? 0xffd27a : WINDOW_LIT;
    ud.winMat.color.setHex(lit);
    ud.plate.material.opacity = 1;
    ud.smokeRate = 1;
  } else {
    // Grey it out: desaturate toward stone, kill the lamps + smoke.
    ud.wallMat.color.setHex(0x6f6258);
    ud.roofMat.color.setHex(0x4c453e);
    ud.winMat.color.setHex(WINDOW_DARK);
    ud.plate.material.opacity = 0.5;
    ud.smokeRate = 0;
    // Hide smoke immediately.
    ud.smoke.children.forEach((sp) => { sp.material.opacity = 0; });
  }
}

// Advance hardware glows (Corsair RGB fans cycle; status badges pulse). Per-frame.
export function updateHardware(group, elapsed) {
  const ud = group.userData;
  const alive = ud.alive !== false;

  // Detailed chassis: spin the fans, hue-cycle the RGB, pulse the LEDs.
  const ch = ud.chassis;
  if (ch && ch.userData) {
    (ch.userData.fans || []).forEach((f, i) => { if (f && f.rotation) f.rotation.z += alive ? 0.16 + i * 0.02 : 0; });
    (ch.userData.rgb || []).forEach((m, i) => {
      if (m && m.emissive) m.emissive.setHSL(((elapsed * 0.12) + i * 0.13) % 1, 0.9, alive ? 0.55 : 0.12);
    });
    (ch.userData.leds || []).forEach((m, i) => {
      if (m && 'emissiveIntensity' in m) m.emissiveIntensity = alive ? (0.7 + 0.6 * Math.abs(Math.sin(elapsed * 2 + i))) : 0.1;
    });
  }
  if (ud.rgbFans) {
    ud.rgbFans.forEach((mat, i) => {
      if (alive) mat.color.setHSL(((elapsed * 0.11) + i * 0.16) % 1, 0.85, 0.58);
      else mat.color.setHex(0x2a2a2e); // box asleep: fans dark
    });
  }
  if (ud.statusGlow) {
    const k = alive ? 0.7 + 0.3 * Math.abs(Math.sin(elapsed * 1.6)) : 0.2;
    ud.statusGlow.forEach((mat) => {
      if (mat.userData.__base == null) mat.userData.__base = mat.color.getHex();
      mat.color.setHex(mat.userData.__base);
      mat.color.multiplyScalar(k);
    });
  }
}

// Advance smoke animation. Call once per frame with seconds-delta and elapsed.
export function updateSmoke(group, elapsed) {
  const ud = group.userData;
  if (!ud.smoke) return;
  const rate = ud.smokeRate || 0;
  const rise = ud.maxWallH * 1.4;
  ud.smoke.children.forEach((sp) => {
    let t = (elapsed * 0.18 + sp.userData.phase) % 1;
    sp.position.y = t * rise;
    sp.position.x = Math.sin((t + sp.userData.phase) * 6.0) * 0.15;
    const s = 0.4 + t * 0.9;
    sp.scale.setScalar(s);
    // Fade in then out across the rise; multiplied by rate (0 when dead).
    const fade = Math.sin(t * Math.PI);
    sp.material.opacity = rate * fade * 0.55;
  });
}
