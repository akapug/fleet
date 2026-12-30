// lenovo-chassisA-p14s.js — a cartoony-realism 3D chassis for The Pack Commons.
//
// THE MACHINE: a Lenovo chassisA P14s (scooby / the HUB). A LAPTOP, not a tower —
// low and wide, built OPEN like a clamshell: a keyboard-deck base + a hinged screen
// standing up at ~100°. Signature cues, all REAL geometry (not decals):
//   - matte-black soft-touch chassis (stylized-PBR, slightly chunky + beveled)
//   - an all-black backlit KEYBOARD: a grid of tiny beveled key boxes (faintly glowing)
//   - the red TrackPoint nub, dead-center deck, emissive crimson
//   - a glass trackpad (physical/transmissive)
//   - the lid chassisA wordmark with the glowing red dot over the i (emissive)
//   - the screen shows a faint terminal glow (emissive panel behind tinted glass)
//   - village nod: a small flag on a corner antenna (it's the HUB, so a touch larger)
// Hero read = stealthy matte black with the two crimson dots.
//
// MATERIALS are stylized-PBR (Pixar-ish): the scene provides lights + a PMREM env map,
// so MeshStandardMaterial/MeshPhysicalMaterial pick up real reflections. Glass uses
// transmission. RGB/LED/emissive materials are collected on group.userData so the village
// animator can hue-cycle (userData.rgb) and pulse (userData.leds) them each frame.
//
// CONTRACT (same shape as the chassis registry): export `meta` + `build(spec)`.
//   meta = { kind, label, height }
//   build(spec) -> THREE.Group sitting ON y=0, FACING +Z (front toward the viewer).
//   spec = { rand: ()=>float[0,1), seed }  — rand is the ONLY source of per-instance
//   variation (tiny jitter). No Math.random / Date — fully deterministic per seed.
//
// HARD LAW: the ONLY import is three (bare specifier resolved by the importmap).
// No external assets/models/textures, no fetch/CDN/url — procedural geometry +
// CanvasTexture only.
import * as THREE from 'three';

export const meta = { kind: 'lenovo-chassisA-p14s', label: 'chassisA P14s', height: 1.4 };

// ---- palette (the real machine) ----------------------------------------------------
const C_CHASSIS = 0x1a1a1c; // matte soft-touch black (deck + lid back)
const C_CHASSIS_HI = 0x242427; // a hair lighter for stacked bevel rims, so edges catch light
const C_DECK_FELT = 0x141416; // recessed keyboard well (darker than the deck top)
const C_KEY = 0x101012; // individual key caps (near-black)
const C_KEY_RIM = 0x202024; // key bevel rim
const C_BEZEL = 0x0c0c0e; // screen bezel
const C_CRIMSON = 0xe42022; // chassisA red (TrackPoint + i-dot)
const C_TERMINAL = 0x39ff8c; // faint phosphor-green terminal glow
const C_PORT = 0x2a2a2e; // I/O port plastic
const C_PORT_USB = 0x1b3a6b; // USB-A inner tongue (the classic blue USB-3 throat)
const C_PORT_USBC = 0x141416; // USB-C / HDMI throat (near-black)
const C_FOOT = 0x0a0a0b; // rubber feet
const C_FOOT_PAD = 0x050506; // the soft contact pad underside of a foot
const C_SILVER = 0xb8bbbf; // hinge / port-strip metal accents
const C_LABEL = 0xc8ccd2; // regulatory/spec silk-screen on the underside (cool grey)
const C_CABLE = 0x0c0c0e; // braided power cable hint
const C_RECESS = 0x040405; // deep recess / ambient-occlusion inset (near-black)
const C_FLAG = 0xe7b75f; // village flag (warm wheat, matches the town palette)
const C_AMBER = 0xffb22a; // sleep/charge amber status LED

// ---- material factories ------------------------------------------------------------
// Soft-touch matte black: low-ish metalness, mid roughness so it stays matte but still
// catches a soft sheen off the env map (the "soft-touch" look — not dead flat).
function matte(color, rough) {
  return new THREE.MeshStandardMaterial({
    color, metalness: 0.18, roughness: rough != null ? rough : 0.62,
  });
}
// Brushed metal accent (hinge, port strip): real metalness + lower roughness for reflections.
function metal(color, rough) {
  return new THREE.MeshStandardMaterial({
    color, metalness: 0.85, roughness: rough != null ? rough : 0.34,
  });
}
// A glowing emissive material. Collected into a bucket (rgb/leds) so the animator drives it.
function emissive(color, intensity) {
  return new THREE.MeshStandardMaterial({
    color: 0x050505, metalness: 0.1, roughness: 0.5,
    emissive: color, emissiveIntensity: intensity != null ? intensity : 1.4,
  });
}
// Real tinted glass: transmission + low roughness + ior — picks up env reflections AND
// lets the faint glow behind it bleed through.
function glass(color, opts) {
  const o = opts || {};
  return new THREE.MeshPhysicalMaterial({
    color, metalness: 0, roughness: o.roughness != null ? o.roughness : 0.08,
    transmission: o.transmission != null ? o.transmission : 0.9,
    transparent: true, opacity: o.opacity != null ? o.opacity : 0.35,
    ior: o.ior != null ? o.ior : 1.4, thickness: o.thickness != null ? o.thickness : 0.12,
    reflectivity: 0.5,
  });
}

// Deep matte recess: a near-black, rough, NON-reflective fill for slots/wells/seams so the
// env map doesn't make a "hole" glow. This is our cheap stand-in for ambient occlusion —
// a thin dark inset mesh tucked into a recess reads as shadow gathering in the crevice.
function recess(rough) {
  return new THREE.MeshStandardMaterial({
    color: C_RECESS, metalness: 0.0, roughness: rough != null ? rough : 0.95,
  });
}

// ---- a tiny machined screw/torx dot: a shallow dark cylinder with an even darker pip in
// the center (the driver-head recess catches a hard little shadow). Cheap, crisp, and reads
// as a real fastener at chassis scale. Returns a Group so callers just position it.
function screwDot(r, mat, pipMat) {
  const g = new THREE.Group();
  const head = new THREE.Mesh(new THREE.CylinderGeometry(r, r * 1.05, r * 0.5, 10), mat);
  g.add(head);
  // the recessed driver pip — a hair below the head face, in deep-recess black
  const pip = new THREE.Mesh(new THREE.CylinderGeometry(r * 0.42, r * 0.42, r * 0.55, 8), pipMat);
  pip.position.y = r * 0.08;
  g.add(pip);
  return g;
}

// Scatter a deterministic row of screw dots along a line in the X-Z plane (used on the
// underside + back). `at` is a callback (i,t) -> [x,z] so callers control the path.
function screwRow(parent, n, y, mat, pipMat, r, at) {
  for (let i = 0; i < n; i++) {
    const t = n > 1 ? i / (n - 1) : 0.5;
    const xz = at(i, t);
    const sd = screwDot(r, mat, pipMat);
    sd.position.set(xz[0], y, xz[1]);
    parent.add(sd);
  }
}

// ---- a beveled slab: stack three scaled boxes so the silhouette is chamfered, never a
// hard cube. Bottom + top are inset (the chamfer faces), the middle is the body. Returns a
// Group centered at its own origin (so callers position the Group).
function bevelSlab(w, h, d, mat, rimMat, opts) {
  const o = opts || {};
  const chamfer = o.chamfer != null ? o.chamfer : Math.min(w, d) * 0.06;
  const slab = new THREE.Group();
  const body = new THREE.Mesh(new THREE.BoxGeometry(w, h, d), mat);
  slab.add(body);
  // top chamfer cap (inset, sits just above the body's top face)
  const cap = new THREE.Mesh(
    new THREE.BoxGeometry(w - chamfer * 2, chamfer, d - chamfer * 2),
    rimMat || mat,
  );
  cap.position.y = h / 2;
  slab.add(cap);
  // bottom chamfer cap (inset)
  const base = new THREE.Mesh(
    new THREE.BoxGeometry(w - chamfer * 2, chamfer, d - chamfer * 2),
    rimMat || mat,
  );
  base.position.y = -h / 2;
  slab.add(base);
  // a thin rim band around the front edge so the seam reads (a panel seam highlight)
  const seam = new THREE.Mesh(
    new THREE.BoxGeometry(w - chamfer, chamfer * 0.5, chamfer * 0.5),
    rimMat || mat,
  );
  seam.position.set(0, -h / 2 + chamfer * 0.3, d / 2 - chamfer * 0.25);
  slab.add(seam);
  // matching seam bands down BOTH side edges + the back, unless suppressed — this is the
  // clamshell parting line where the top half meets the bottom half. Gives the SIDES and
  // BACK the same machined panel-line read the front already had.
  if (!o.frontOnlySeam) {
    const sideSeamGeo = new THREE.BoxGeometry(chamfer * 0.5, chamfer * 0.5, d - chamfer);
    const seamY = -h / 2 + chamfer * 0.3;
    const sl = new THREE.Mesh(sideSeamGeo, rimMat || mat);
    sl.position.set(-w / 2 + chamfer * 0.25, seamY, 0);
    slab.add(sl);
    const sr = new THREE.Mesh(sideSeamGeo, rimMat || mat);
    sr.position.set(w / 2 - chamfer * 0.25, seamY, 0);
    slab.add(sr);
    const back = new THREE.Mesh(
      new THREE.BoxGeometry(w - chamfer, chamfer * 0.5, chamfer * 0.5),
      rimMat || mat,
    );
    back.position.set(0, seamY, -d / 2 + chamfer * 0.25);
    slab.add(back);
  }
  return slab;
}

// ---- a CanvasTexture grille/seam pattern for the deck speaker strips (512px, crisp). The
// only thing that earns a texture here: the fine perforated speaker grille flanking the
// keyboard. The signature cues (keys, wordmark, trackpoint) are REAL geometry.
function makeGrilleTexture() {
  const cv = makeCanvas(512, 256);
  const x = cv.getContext('2d');
  x.fillStyle = '#141416';
  x.fillRect(0, 0, 512, 256);
  // dense perforation dot grid (the speaker mesh)
  x.fillStyle = 'rgba(255,255,255,0.045)';
  for (let yy = 10; yy < 256; yy += 11) {
    for (let xx = 10; xx < 512; xx += 11) {
      x.beginPath();
      x.arc(xx + (yy % 22 ? 5 : 0), yy, 2.2, 0, Math.PI * 2);
      x.fill();
    }
  }
  // a couple of faint seam lines so the deck reads as machined plastic
  x.strokeStyle = 'rgba(0,0,0,0.5)';
  x.lineWidth = 2;
  x.beginPath(); x.moveTo(0, 18); x.lineTo(512, 18); x.stroke();
  x.beginPath(); x.moveTo(0, 238); x.lineTo(512, 238); x.stroke();
  const tex = new THREE.CanvasTexture(cv);
  tex.colorSpace = THREE.SRGBColorSpace;
  tex.anisotropy = 4;
  tex.needsUpdate = true;
  return tex;
}

// CanvasTexture helper that works both in the browser (document) and under node --check
// (no DOM): node never RUNS this — it only parses — but we guard so a stray call elsewhere
// degrades gracefully instead of throwing on a missing `document`.
function makeCanvas(w, h) {
  if (typeof document !== 'undefined' && document.createElement) {
    const c = document.createElement('canvas');
    c.width = w; c.height = h;
    return c;
  }
  // Headless fallback: a minimal canvas-like object with a no-op 2d context. Lets the
  // module be imported/instantiated in a non-DOM context without crashing.
  const noop = () => {};
  const ctx = {
    fillStyle: '#000', strokeStyle: '#000', lineWidth: 1, font: '', textAlign: 'left', textBaseline: 'top',
    fillRect: noop, strokeRect: noop, clearRect: noop, beginPath: noop, closePath: noop,
    moveTo: noop, lineTo: noop, arc: noop, arcTo: noop, fill: noop, stroke: noop,
    fillText: noop, save: noop, restore: noop, translate: noop, rotate: noop, scale: noop,
    measureText: () => ({ width: 0 }),
  };
  return { width: w, height: h, getContext: () => ctx };
}

// ---- the wordmark: "chassisA" carved on the lid as a CanvasTexture (crisp 512px), with
// the red dot over the i built as REAL emissive geometry on top (per brief). The texture is
// applied to a thin plate; the glowing dot is a separate emissive mesh so it cycles.
function makeWordmarkTexture() {
  const cv = makeCanvas(512, 160);
  const x = cv.getContext('2d');
  // transparent base (so the matte lid shows through around the letters)
  x.clearRect(0, 0, 512, 160);
  x.textAlign = 'left';
  x.textBaseline = 'middle';
  // the wordmark, lower-case stylized, in a soft off-white that reads on matte black
  x.fillStyle = '#d4d6da';
  x.font = '700 92px Helvetica, Arial, system-ui, sans-serif';
  x.fillText('chassisA', 24, 86);
  const tex = new THREE.CanvasTexture(cv);
  tex.colorSpace = THREE.SRGBColorSpace;
  tex.anisotropy = 4;
  tex.needsUpdate = true;
  return tex;
}

// ---- the underside regulatory/spec label: the silk-screened block of fine print + a faux
// barcode + model line you'd find on the bottom of a real chassisA. Crisp CanvasTexture on a
// thin plate tucked under the deck. Adds "this is a real machined object" believability.
function makeSpecLabelTexture() {
  const cv = makeCanvas(512, 256);
  const x = cv.getContext('2d');
  x.fillStyle = '#0e0e10';
  x.fillRect(0, 0, 512, 256);
  // a faint printed border
  x.strokeStyle = 'rgba(200,204,210,0.5)';
  x.lineWidth = 3;
  x.strokeRect(10, 10, 492, 236);
  // model line
  x.fillStyle = '#c8ccd2';
  x.font = '700 30px Helvetica, Arial, sans-serif';
  x.textAlign = 'left'; x.textBaseline = 'top';
  x.fillText('chassisA P14s', 26, 26);
  x.font = '400 18px Helvetica, Arial, sans-serif';
  x.fillStyle = '#9aa0a8';
  x.fillText('Type 21BR  ·  scooby / HUB', 26, 66);
  x.fillText('Made in The Pack Commons', 26, 92);
  x.fillText('100-240V ~ 1.5A  65W USB-C', 26, 118);
  // a faux barcode (vertical bars of varying width)
  x.fillStyle = '#c8ccd2';
  let bx = 26;
  for (let i = 0; bx < 300 && i < 60; i++) {
    const bw = 2 + ((i * 37) % 7);   // deterministic pseudo-random bar widths
    if (i % 2 === 0) x.fillRect(bx, 152, bw, 56);
    bx += bw + 2;
  }
  x.font = '400 14px monospace';
  x.fillText('S/N PA-2026-06-SCOOBY', 26, 214);
  // a few small regulatory glyph squares on the right
  x.strokeStyle = 'rgba(200,204,210,0.6)';
  x.lineWidth = 2;
  [0, 1, 2].forEach((i) => x.strokeRect(360 + i * 44, 40, 36, 36));
  const tex = new THREE.CanvasTexture(cv);
  tex.colorSpace = THREE.SRGBColorSpace;
  tex.anisotropy = 4;
  tex.needsUpdate = true;
  return tex;
}

// ---- build -------------------------------------------------------------------------
export function build(spec) {
  const s = spec || {};
  const rand = typeof s.rand === 'function' ? s.rand : () => 0.5;
  const j = (amt) => (rand() - 0.5) * 2 * amt; // symmetric deterministic jitter

  const group = new THREE.Group();
  group.name = 'chassis:lenovo-chassisA-p14s';

  // Animation buckets the village animator drives each frame.
  const fans = [];      // spinning fan groups (Z-rotation about their axle)
  const rgbMats = [];   // emissive materials, hue-cycled
  const ledMats = [];   // emissive materials, gently pulsed

  // --- overall sizing. It's the HUB, so a touch larger. Footprint ~2.7 wide. The deck is
  // low; the screen stands up behind it, so total reach in Z stays within footprint. ---
  const DECK_W = 2.7 + j(0.04);      // keyboard-deck width (X)
  const DECK_D = 1.75 + j(0.03);     // keyboard-deck depth (Z)
  const DECK_H = 0.16;               // deck thickness (low, like a real laptop base)
  const FOOT_H = 0.05;               // rubber feet lift
  const deckTopY = FOOT_H + DECK_H;  // y of the deck's top surface

  // ============================ RUBBER FEET (stand) ============================
  // Four chunky rubber feet so the chassis sits ON y=0 with a tiny lift (reads as a real
  // laptop on a desk, not a floating slab).
  // Real ThinkPads don't use four pucks — they use two long rubber RAILS (front + back).
  // We build chunky rounded rails (more realistic than discs), each with a soft matte pad
  // on the very bottom (the grippy contact surface) and a thin recess seam where the rail
  // meets the chassis underside (the AO-ish gap the env map shouldn't fill in).
  const footMat = matte(C_FOOT, 0.92);          // hard-ish rubber body, almost no sheen
  const footPadMat = matte(C_FOOT_PAD, 0.98);   // the grippy contact pad (deepest matte)
  const railLen = DECK_W * 0.78, railW = 0.13;
  const railZ = DECK_D * 0.36;
  [-railZ, railZ].forEach((pz) => {
    const rail = new THREE.Mesh(new THREE.BoxGeometry(railLen, FOOT_H, railW), footMat);
    rail.position.set(0, FOOT_H / 2, pz);
    group.add(rail);
    // rounded end-caps so the rail isn't a hard box
    [-railLen / 2, railLen / 2].forEach((ex) => {
      const cap = new THREE.Mesh(
        new THREE.CylinderGeometry(railW / 2, railW / 2, FOOT_H, 12),
        footMat,
      );
      cap.position.set(ex, FOOT_H / 2, pz);
      group.add(cap);
    });
    // the soft contact pad on the very bottom face
    const pad = new THREE.Mesh(
      new THREE.BoxGeometry(railLen * 0.94, FOOT_H * 0.18, railW * 0.8),
      footPadMat,
    );
    pad.position.set(0, FOOT_H * 0.09, pz);
    group.add(pad);
  });

  // ============================ KEYBOARD DECK (base) ============================
  // A beveled slab — chamfered silhouette, not a hard cube — in matte soft-touch black.
  const deckMat = matte(C_CHASSIS);
  const deckRim = matte(C_CHASSIS_HI, 0.5);
  const deck = bevelSlab(DECK_W, DECK_H, DECK_D, deckMat, deckRim, { chamfer: 0.07 });
  deck.position.set(0, FOOT_H + DECK_H / 2, 0);
  group.add(deck);

  // ---- UNDERSIDE detail: the bottom of a real chassisA is a removable maintenance panel
  // held by a ring of screws, with a silk-screened spec label. Visible at low/orbit angles.
  const underY = FOOT_H + 0.002;                 // just below the deck bottom face
  const screwMat = metal(0x3a3c40, 0.35);        // a dull machined-steel screw head
  const pipMat = recess(0.95);                   // the deep driver-recess pip
  // perimeter screw ring (8 fasteners hugging the deck edges)
  const sInX = DECK_W * 0.42, sInZ = DECK_D * 0.4;
  const screwSpots = [
    [-sInX, -sInZ], [0, -sInZ], [sInX, -sInZ],
    [-sInX, sInZ], [0, sInZ], [sInX, sInZ],
    [-sInX, 0], [sInX, 0],
  ];
  screwSpots.forEach(([sx, sz]) => {
    const sd = screwDot(0.022, screwMat, pipMat);
    sd.position.set(sx, underY, sz);
    sd.rotation.x = Math.PI; // head faces DOWN
    group.add(sd);
  });
  // the spec label, face-down on the underside
  const specLabel = new THREE.Mesh(
    new THREE.PlaneGeometry(DECK_W * 0.34, DECK_W * 0.34 * (256 / 512)),
    new THREE.MeshStandardMaterial({ map: makeSpecLabelTexture(), metalness: 0.1, roughness: 0.85 }),
  );
  specLabel.position.set(0, underY - 0.001, DECK_D * 0.05);
  specLabel.rotation.x = Math.PI / 2; // lie flat, facing down
  group.add(specLabel);
  // a faint maintenance-panel parting seam scored around the underside center
  const panelSeamMat = recess(0.9);
  [[DECK_W * 0.72, 0.006, 'x', DECK_D * 0.3], [DECK_W * 0.72, 0.006, 'x', -DECK_D * 0.3]].forEach(([len, t, , pz]) => {
    const sm = new THREE.Mesh(new THREE.BoxGeometry(len, 0.004, t), panelSeamMat);
    sm.position.set(0, underY, pz);
    group.add(sm);
  });

  // Recessed keyboard well: a slightly darker, slightly inset plate the keys sit in.
  const wellW = DECK_W * 0.82, wellD = DECK_D * 0.6;
  const well = new THREE.Mesh(
    new THREE.BoxGeometry(wellW, 0.02, wellD),
    matte(C_DECK_FELT, 0.7),
  );
  // The well sits toward the BACK of the deck (closer to the hinge); the front strip is
  // palm-rest + trackpad. +Z is front, so the well is at negative-ish Z (toward hinge).
  const wellZ = -DECK_D * 0.12;
  well.position.set(0, deckTopY + 0.005, wellZ);
  group.add(well);

  // A thin dark recess LIP framing the well — a near-black inset ring just proud of the deck
  // top, so the keyboard reads as sitting in a real shadowed trough (cheap AO). Built as four
  // thin bars hugging the well edges (a frame), in the non-reflective recess material.
  const lipMat = recess(0.92);
  const lipH = 0.012, lipT = 0.03;
  const lipY = deckTopY + 0.008;
  // front/back bars (run along X)
  [wellD / 2, -wellD / 2].forEach((dz) => {
    const bar = new THREE.Mesh(new THREE.BoxGeometry(wellW + lipT * 2, lipH, lipT), lipMat);
    bar.position.set(0, lipY, wellZ + dz);
    group.add(bar);
  });
  // left/right bars (run along Z)
  [wellW / 2, -wellW / 2].forEach((dx) => {
    const bar = new THREE.Mesh(new THREE.BoxGeometry(lipT, lipH, wellD), lipMat);
    bar.position.set(dx, lipY, wellZ);
    group.add(bar);
  });

  // ---- the KEYBOARD: a grid of tiny beveled key boxes, all-black, faintly backlit. Each
  // key is a stacked-box (cap + rim) so it has a real chamfered top, not a flat tile. The
  // backlight bleeds through as a faint emissive underglow plate beneath the grid. ----
  const backlight = emissive(0x10242a, 0.5); // dim cool backlight wash
  ledMats.push(backlight);
  const blPlate = new THREE.Mesh(
    new THREE.BoxGeometry(wellW * 0.99, 0.008, wellD * 0.99),
    backlight,
  );
  blPlate.position.set(0, deckTopY + 0.012, wellZ);
  group.add(blPlate);

  const COLS = 14, ROWS = 5;
  const padX = 0.06, padZ = 0.05;
  const cellW = (wellW - padX * 2) / COLS;
  const cellD = (wellD - padZ * 2) / ROWS;
  const keyW = cellW * 0.82, keyD = cellD * 0.8, keyH = 0.04;
  const keyMat = matte(C_KEY, 0.55);
  const keyRimMat = matte(C_KEY_RIM, 0.45);
  const keyGeo = new THREE.BoxGeometry(keyW, keyH, keyD);
  const keyCapGeo = new THREE.BoxGeometry(keyW * 0.78, keyH * 0.5, keyD * 0.78);
  const keyTopY = deckTopY + 0.016 + keyH / 2;
  for (let r = 0; r < ROWS; r++) {
    for (let c = 0; c < COLS; c++) {
      // top row (function keys) is shorter in Z so the layout reads as a real keyboard.
      const isFnRow = r === 0;
      const thisD = isFnRow ? keyD * 0.62 : keyD;
      const key = new THREE.Mesh(isFnRow ? new THREE.BoxGeometry(keyW, keyH * 0.8, thisD) : keyGeo, keyMat);
      const kx = -wellW / 2 + padX + cellW * (c + 0.5);
      const kz = wellZ - wellD / 2 + padZ + cellD * (r + 0.5);
      key.position.set(kx, keyTopY, kz);
      group.add(key);
      // beveled cap on top so each key catches a little light on its chamfer
      const cap = new THREE.Mesh(keyCapGeo, keyRimMat);
      cap.position.set(kx, keyTopY + keyH * 0.5, kz);
      group.add(cap);
    }
  }

  // The "G/H/B" home keys flank the TrackPoint — give the center three a faint red rim to
  // echo the crimson hero (subtle). Find the center column on the home row (~row 2).
  const homeRowZ = wellZ - wellD / 2 + padZ + cellD * (2 + 0.5);
  const tpRimMat = emissive(0x3a0608, 0.6);
  ledMats.push(tpRimMat);

  // ---- the red TrackPoint nub: dead-center deck, emissive crimson, a small rounded dome
  // poking up between the keys. This is HALF the hero. ----
  const tpMat = emissive(C_CRIMSON, 1.8);
  rgbMats.push(tpMat); // it's the brand pop — let it ride the gentle hue cycle a touch
  const trackPoint = new THREE.Mesh(new THREE.SphereGeometry(0.05, 16, 12), tpMat);
  trackPoint.scale.set(1, 0.7, 1); // a low dome, not a full ball
  trackPoint.position.set(0, keyTopY + keyH * 0.4 + 0.03, homeRowZ);
  group.add(trackPoint);
  // a tiny dimple ring around it so it reads as the textured nub
  const tpRing = new THREE.Mesh(new THREE.TorusGeometry(0.05, 0.012, 8, 16), tpRimMat);
  tpRing.rotation.x = Math.PI / 2;
  tpRing.position.set(0, keyTopY + keyH * 0.4 + 0.005, homeRowZ);
  group.add(tpRing);

  // ============================ TRACKPAD + PALM REST ============================
  // The palm-rest occupies the front strip of the deck (+Z). The glass trackpad sits in it,
  // toward the front. The classic chassisA has three physical mouse buttons above the pad.
  const padFrontZ = DECK_D * 0.28; // toward the front edge
  // three physical buttons (left / middle-scroll / right) — the middle is crimson-tinged
  const btnY = deckTopY + 0.018;
  const btnZ = padFrontZ - 0.18;
  const btnW = 0.22, btnD = 0.07, btnH = 0.028;
  const leftBtn = new THREE.Mesh(new THREE.BoxGeometry(btnW, btnH, btnD), matte(C_KEY_RIM, 0.5));
  leftBtn.position.set(-btnW * 1.05, btnY, btnZ);
  group.add(leftBtn);
  const rightBtn = new THREE.Mesh(new THREE.BoxGeometry(btnW, btnH, btnD), matte(C_KEY_RIM, 0.5));
  rightBtn.position.set(btnW * 1.05, btnY, btnZ);
  group.add(rightBtn);
  const midBtnMat = emissive(0x4a0608, 0.7); // the scroll button carries a faint red line
  ledMats.push(midBtnMat);
  const midBtn = new THREE.Mesh(new THREE.BoxGeometry(btnW * 0.7, btnH * 1.05, btnD), midBtnMat);
  midBtn.position.set(0, btnY, btnZ);
  group.add(midBtn);

  // the glass trackpad: a thin physical-glass slab with a faint dark base beneath so the
  // transmission reads as smoked glass, not a hole.
  const padW = 0.7, padD = 0.46;
  const padBase = new THREE.Mesh(
    new THREE.BoxGeometry(padW, 0.01, padD),
    matte(0x070708, 0.4),
  );
  padBase.position.set(0, deckTopY + 0.011, padFrontZ);
  group.add(padBase);
  const trackpad = new THREE.Mesh(
    new THREE.BoxGeometry(padW, 0.014, padD),
    glass(0x20242a, { transmission: 0.85, opacity: 0.4, roughness: 0.06 }),
  );
  trackpad.position.set(0, deckTopY + 0.02, padFrontZ);
  group.add(trackpad);

  // ============================ I/O PORTS (real recessed connectors) ============================
  // A real laptop has its ports on the SIDE EDGES, not the front. We model proper recessed
  // connectors: each port is a dark recess box (the throat — non-reflective so it reads as a
  // hole) with a typed inner tongue: USB-A gets the blue USB-3 tongue, USB-C/HDMI a near-black
  // throat. The recess sells depth without geometry-heavy boolean cuts.
  const ioY = deckTopY - DECK_H * 0.32;          // ports sit mid-thickness on the side wall
  const portFrameMat = metal(C_PORT, 0.45);       // the metal collar around each connector
  const throatMat = recess(0.9);                  // deep dark inside the connector
  const usbTongueMat = matte(C_PORT_USB, 0.55);   // the classic blue USB-A insert
  const usbcMat = matte(C_PORT_USBC, 0.6);        // USB-C / HDMI throat

  // makePort: a recessed connector on a side wall. `axis` = 'x' (left/right edge, faces ±X)
  // or 'z' (front edge, faces +Z). w/h are the opening size; tongue is an optional insert.
  function makePort(parent, x, z, w, h, faceSign, axis, tongueMat, tongueFrac) {
    const depth = 0.045;
    const collarW = axis === 'x' ? depth : w;
    const collarD = axis === 'x' ? w : depth;
    // metal collar (the bezel of the port)
    const collar = new THREE.Mesh(
      new THREE.BoxGeometry(collarW + (axis === 'z' ? 0.02 : 0), h + 0.02, collarD + (axis === 'x' ? 0.02 : 0)),
      portFrameMat,
    );
    collar.position.set(x, ioY, z);
    parent.add(collar);
    // dark throat set slightly INTO the wall (so it reads as a hole, not a bump)
    const throatW = axis === 'x' ? depth * 0.7 : w;
    const throatD = axis === 'x' ? w : depth * 0.7;
    const throat = new THREE.Mesh(new THREE.BoxGeometry(throatW, h, throatD), throatMat);
    const inset = -faceSign * 0.012;
    throat.position.set(x + (axis === 'x' ? inset : 0), ioY, z + (axis === 'z' ? inset : 0));
    parent.add(throat);
    // optional typed tongue inside the throat (USB-A blue, etc.)
    if (tongueMat) {
      const tf = tongueFrac != null ? tongueFrac : 0.42;
      const tw = axis === 'x' ? depth * 0.5 : w * 0.82;
      const td = axis === 'x' ? w * 0.82 : depth * 0.5;
      const tongue = new THREE.Mesh(new THREE.BoxGeometry(tw, h * tf, td), tongueMat);
      tongue.position.set(x + (axis === 'x' ? inset : 0), ioY, z + (axis === 'z' ? inset : 0));
      parent.add(tongue);
    }
  }

  // LEFT EDGE (-X): the power side — USB-C charge, a second USB-C, HDMI, and the round
  // barrel charge LED. (faceSign = -1, axis 'x', sits just outside the wall at -DECK_W/2.)
  const leftX = -DECK_W / 2 - 0.012;
  makePort(group, leftX, -DECK_D * 0.22, 0.085, DECK_H * 0.3, -1, 'x', usbcMat);      // USB-C
  makePort(group, leftX, -DECK_D * 0.06, 0.085, DECK_H * 0.3, -1, 'x', usbcMat);      // USB-C
  makePort(group, leftX, DECK_D * 0.12, 0.16, DECK_H * 0.34, -1, 'x', usbcMat, 0.7);  // HDMI
  // RIGHT EDGE (+X): the data side — two USB-A (blue tongues) + a 3.5mm headset jack + a
  // microSD slot. (faceSign = +1.)
  const rightX = DECK_W / 2 + 0.012;
  makePort(group, rightX, -DECK_D * 0.2, 0.14, DECK_H * 0.32, 1, 'x', usbTongueMat, 0.38);  // USB-A
  makePort(group, rightX, -DECK_D * 0.02, 0.14, DECK_H * 0.32, 1, 'x', usbTongueMat, 0.38); // USB-A
  // 3.5mm round headset jack (a small dark cylinder, recessed)
  const jackCollar = new THREE.Mesh(new THREE.CylinderGeometry(0.035, 0.035, 0.04, 14), portFrameMat);
  jackCollar.rotation.z = Math.PI / 2;
  jackCollar.position.set(rightX, ioY, DECK_D * 0.14);
  group.add(jackCollar);
  const jackHole = new THREE.Mesh(new THREE.CylinderGeometry(0.018, 0.018, 0.05, 12), throatMat);
  jackHole.rotation.z = Math.PI / 2;
  jackHole.position.set(rightX - 0.01, ioY, DECK_D * 0.14);
  group.add(jackHole);
  // microSD slot (a thin dark sliver)
  makePort(group, rightX, DECK_D * 0.28, 0.09, DECK_H * 0.12, 1, 'x', usbcMat);

  // FRONT EDGE (+Z): the status LED cluster (power green + sleep amber) — both pulsed.
  const ioZ = DECK_D / 2 + 0.006;
  const powerLed = emissive(0x39ff8c, 1.6);
  ledMats.push(powerLed);
  const led = new THREE.Mesh(new THREE.SphereGeometry(0.018, 10, 8), powerLed);
  led.position.set(-DECK_W * 0.42, deckTopY - DECK_H * 0.35, ioZ);
  group.add(led);
  // an amber sleep/charge LED beside it (the breathing dot on a real chassisA lid latch line)
  const sleepLed = emissive(C_AMBER, 1.2);
  ledMats.push(sleepLed);
  const led2 = new THREE.Mesh(new THREE.SphereGeometry(0.016, 10, 8), sleepLed);
  led2.position.set(-DECK_W * 0.38, deckTopY - DECK_H * 0.35, ioZ);
  group.add(led2);

  // a braided POWER CABLE hint: a short rubbery tube drooping from the left USB-C charge port
  // down toward the desk. A couple of tapered cylinders give it a gentle slack curve. (Reads
  // as "plugged in" — the hub is always on.) Stops at y just above 0.
  const cableMat = matte(C_CABLE, 0.78);
  const cablePlug = new THREE.Mesh(new THREE.BoxGeometry(0.05, DECK_H * 0.34, 0.05), matte(0x161618, 0.5));
  cablePlug.position.set(leftX - 0.03, ioY, -DECK_D * 0.22);
  group.add(cablePlug);
  const cableSegs = [
    { y: ioY - 0.02, x: leftX - 0.08, z: -DECK_D * 0.22, rz: 0.5, len: 0.16 },
    { y: ioY - 0.13, x: leftX - 0.13, z: -DECK_D * 0.2, rz: 0.9, len: 0.18 },
    { y: 0.06, x: leftX - 0.16, z: -DECK_D * 0.16, rz: 1.35, len: 0.2 },
  ];
  cableSegs.forEach((c) => {
    const seg = new THREE.Mesh(new THREE.CylinderGeometry(0.018, 0.02, c.len, 8), cableMat);
    seg.rotation.z = c.rz;
    seg.position.set(c.x, c.y, c.z);
    group.add(seg);
  });

  // side vents (left edge, BELOW the ports) — fine slots cut as recessed boxes; reads as the
  // cooling exhaust. Now in the non-reflective recess material so the slots read as real cuts.
  const ventMat = recess(0.85);
  for (let i = 0; i < 6; i++) {
    const vent = new THREE.Mesh(
      new THREE.BoxGeometry(0.018, DECK_H * 0.34, 0.1),
      ventMat,
    );
    vent.position.set(-DECK_W / 2 - 0.002, deckTopY - DECK_H * 0.62, -DECK_D * 0.16 + i * 0.12);
    group.add(vent);
  }
  // matching intake vents on the RIGHT edge underside (symmetry — laptops breathe both sides)
  for (let i = 0; i < 4; i++) {
    const vent = new THREE.Mesh(
      new THREE.BoxGeometry(0.018, DECK_H * 0.3, 0.09),
      ventMat,
    );
    vent.position.set(DECK_W / 2 + 0.002, deckTopY - DECK_H * 0.66, DECK_D * 0.2 - i * 0.12);
    group.add(vent);
  }

  // a small interior cooling fan, visible through a grille at the back of the deck — gives
  // the animator a real fan to spin (the brief wants userData.fans). It's a low disc with
  // blade spokes; the animator rotates it about Z (we lay it flat, so we spin about Y by
  // putting the fan in a tilted group whose local Z is vertical). Simpler + clean: build the
  // fan in a sub-group oriented so a Z-rotation spins it in its own plane.
  const fanGroup = new THREE.Group();
  const fanHubMat = matte(0x141416, 0.5);
  const fanRing = new THREE.Mesh(new THREE.TorusGeometry(0.13, 0.02, 8, 20), metal(C_SILVER, 0.5));
  fanGroup.add(fanRing);
  const fanHub = new THREE.Mesh(new THREE.CylinderGeometry(0.04, 0.04, 0.03, 12), fanHubMat);
  fanHub.rotation.x = Math.PI / 2; // axle along local Z
  fanGroup.add(fanHub);
  // seven blades, centered on the axle so a clean Z-rotation spins them
  for (let i = 0; i < 7; i++) {
    const blade = new THREE.Mesh(new THREE.BoxGeometry(0.1, 0.02, 0.012), fanHubMat);
    const a = (i / 7) * Math.PI * 2;
    blade.position.set(Math.cos(a) * 0.06, Math.sin(a) * 0.06, 0);
    blade.rotation.z = a + 0.5;
    fanGroup.add(blade);
  }
  // lay the fan flat into the deck (face up) at the back: tilt so its local Z points up,
  // then a Z-rotation (animator) spins it in the horizontal plane.
  fanGroup.rotation.x = -Math.PI / 2;
  fanGroup.position.set(-DECK_W * 0.3, deckTopY + 0.005, -DECK_D * 0.4);
  group.add(fanGroup);
  fans.push(fanGroup);

  // ============================ HINGE ============================
  // Two cylindrical hinge barrels at the back of the deck; the screen pivots from here.
  const hingeY = deckTopY + 0.02;
  const hingeZ = -DECK_D / 2 + 0.06;
  const hingeMat = metal(C_SILVER, 0.3);
  const hingeGeo = new THREE.CylinderGeometry(0.06, 0.06, 0.5, 16);
  [-DECK_W * 0.3, DECK_W * 0.3].forEach((hx) => {
    const barrel = new THREE.Mesh(hingeGeo, hingeMat);
    barrel.rotation.z = Math.PI / 2; // lie along X
    barrel.position.set(hx, hingeY, hingeZ);
    group.add(barrel);
  });

  // ============================ SCREEN (lid, open ~100°) ============================
  // The lid is its own Group pivoted at the hinge line so it stands up at ~100° (just past
  // vertical, leaning back). Building it as a sub-group keeps the hinge math clean and lets
  // the lid carry the wordmark on its BACK and the display on its FRONT (+Z when closed,
  // which becomes the viewer-facing inner face when open).
  const lid = new THREE.Group();
  lid.position.set(0, hingeY, hingeZ);
  // The lid body below is built ALREADY VERTICAL (a W×H screen, thin in Z, extending +localY
  // from the hinge). So the lid only needs a small BACK-LEAN to read as an open laptop at
  // ~105° — NOT a -90° fold (that was the bug: it laid the whole screen flat on the ground).
  // Negative X-rotation tips the top toward -Z (back); the display normal (+Z) then faces the
  // viewer/bullpen and a touch up. ~15° = open ~105°.
  lid.rotation.x = -(15 * Math.PI) / 180;
  group.add(lid);

  const SCREEN_W = DECK_W * 0.96;
  const SCREEN_H = DECK_D * 1.02;   // screen is taller than the deck is deep (16:10-ish)
  const SCREEN_T = 0.06;            // lid thickness
  // The lid body is built in the lid's LOCAL frame: it extends in +localY from the hinge,
  // with the inner display face on +localZ (which, after the rotation, faces the viewer).
  // bevelSlab builds W(x) × H(y) × T(z) — i.e. ALREADY a vertical screen with its thin axis on
  // Z. No rotation: it stands in the local X-Y plane, display face on +Z (toward the viewer once
  // the lid leans back). The earlier rotation.x=π/2 wrongly laid the body flat (the screen-on-
  // the-ground bug). It sits centered at +localY = SCREEN_H/2, rising from the hinge.
  const lidBody = bevelSlab(SCREEN_W, SCREEN_H, SCREEN_T, matte(C_CHASSIS), matte(C_CHASSIS_HI, 0.5), { chamfer: 0.05 });
  lidBody.position.set(0, SCREEN_H / 2, 0);
  lid.add(lidBody);

  // black bezel frame on the inner (viewer) face
  const bezel = new THREE.Mesh(
    new THREE.BoxGeometry(SCREEN_W * 0.94, SCREEN_H * 0.9, 0.01),
    matte(C_BEZEL, 0.6),
  );
  bezel.position.set(0, SCREEN_H / 2, SCREEN_T / 2 + 0.006);
  lid.add(bezel);

  // a thin recessed AO frame just inside the bezel — the dark gap where the bezel meets the
  // glass, so the display reads as set DOWN into the lid (cheap ambient occlusion).
  const bezelLip = new THREE.Mesh(
    new THREE.BoxGeometry(SCREEN_W * 0.89, SCREEN_H * 0.85, 0.006),
    recess(0.92),
  );
  bezelLip.position.set(0, SCREEN_H / 2, SCREEN_T / 2 + 0.009);
  lid.add(bezelLip);

  // the DISPLAY: a faint terminal glow. An emissive phosphor-green panel (the "screen on"),
  // overlaid with a few brighter scanline bars so it reads as a live terminal, behind a
  // thin tinted-glass cover that picks up env reflections.
  const screenGlow = emissive(0x0c2a18, 0.9); // dim base wash (whole panel)
  ledMats.push(screenGlow);
  const displayW = SCREEN_W * 0.86, displayH = SCREEN_H * 0.8;
  const display = new THREE.Mesh(
    new THREE.PlaneGeometry(displayW, displayH),
    screenGlow,
  );
  display.position.set(0, SCREEN_H / 2, SCREEN_T / 2 + 0.012);
  lid.add(display);
  // a few brighter "terminal text" bars (left-aligned, short) — emissive crimson-free green
  const termBar = emissive(C_TERMINAL, 1.1);
  ledMats.push(termBar);
  const rowH = displayH / 12;
  for (let i = 0; i < 7; i++) {
    const barW = displayW * (0.2 + (rand() * 0.45)); // jagged terminal lines (deterministic)
    const bar = new THREE.Mesh(new THREE.PlaneGeometry(barW, rowH * 0.4), termBar);
    bar.position.set(-displayW / 2 + barW / 2 + 0.02, SCREEN_H / 2 + displayH / 2 - rowH * (i + 1), SCREEN_T / 2 + 0.014);
    lid.add(bar);
  }
  // tinted glass cover over the whole display (real reflections + lets glow bleed through)
  const screenGlass = new THREE.Mesh(
    new THREE.PlaneGeometry(displayW, displayH),
    glass(0x0a0e10, { transmission: 0.55, opacity: 0.5, roughness: 0.05, thickness: 0.02 }),
  );
  screenGlass.position.set(0, SCREEN_H / 2, SCREEN_T / 2 + 0.02);
  lid.add(screenGlass);

  // a tiny webcam dot on the top bezel, set in a small recessed island (the camera bump),
  // flanked by two pinhole mic dots — the real chassisA top-bezel cluster.
  const camIsland = new THREE.Mesh(
    new THREE.BoxGeometry(0.1, 0.04, 0.008),
    recess(0.85),
  );
  camIsland.position.set(0, SCREEN_H * 0.96, SCREEN_T / 2 + 0.009);
  lid.add(camIsland);
  const cam = new THREE.Mesh(new THREE.SphereGeometry(0.012, 10, 8), metal(0x050507, 0.18));
  cam.position.set(0, SCREEN_H * 0.96, SCREEN_T / 2 + 0.013);
  lid.add(cam);
  // a faint privacy-shutter green glint beside the lens (the "camera live" tell) — pulsed
  const camLed = emissive(0x39ff8c, 0.8);
  ledMats.push(camLed);
  const camDot = new THREE.Mesh(new THREE.SphereGeometry(0.005, 8, 6), camLed);
  camDot.position.set(0.03, SCREEN_H * 0.96, SCREEN_T / 2 + 0.013);
  lid.add(camDot);
  // two pinhole mics flanking the camera
  const micMat = recess(0.9);
  [-0.06, 0.06].forEach((mx) => {
    const mic = new THREE.Mesh(new THREE.CylinderGeometry(0.004, 0.004, 0.01, 6), micMat);
    mic.rotation.x = Math.PI / 2;
    mic.position.set(mx, SCREEN_H * 0.96, SCREEN_T / 2 + 0.012);
    lid.add(mic);
  });

  // ---- the lid WORDMARK on the BACK of the lid (-localZ), with the glowing red i-dot as
  // REAL emissive geometry. When the lid leans back at ~100°, the back faces up-and-away —
  // the classic chassisA badge spot. ----
  const wordmark = new THREE.Mesh(
    new THREE.PlaneGeometry(SCREEN_W * 0.42, SCREEN_W * 0.42 * (160 / 512)),
    new THREE.MeshStandardMaterial({
      map: makeWordmarkTexture(), transparent: true,
      metalness: 0.2, roughness: 0.6,
    }),
  );
  // place it on the back face, lower-left quadrant (the real badge location)
  wordmark.position.set(-SCREEN_W * 0.22, SCREEN_H * 0.78, -SCREEN_T / 2 - 0.004);
  wordmark.rotation.y = Math.PI; // face -localZ (the lid back)
  lid.add(wordmark);
  // the glowing red dot over the i — REAL emissive geometry (the OTHER crimson hero dot).
  const iDotMat = emissive(C_CRIMSON, 2.0);
  rgbMats.push(iDotMat); // brand pop rides the gentle cycle with the TrackPoint
  const iDot = new THREE.Mesh(new THREE.SphereGeometry(0.028, 14, 12), iDotMat);
  // sit it over the "i" in chassisA: a little right + up from the wordmark anchor, raised
  // proud of the lid back so it catches light.
  iDot.position.set(-SCREEN_W * 0.085, SCREEN_H * 0.83, -SCREEN_T / 2 - 0.02);
  lid.add(iDot);

  // ---- LID BACK detail (the brief wants the back loved): a fine recessed parting seam
  // framing the lid back, four corner fasteners, and the diagonal chassisA-logo accent line.
  const lidBackZ = -SCREEN_T / 2 - 0.003;
  const lidSeamMat = recess(0.9);
  // a thin seam rectangle ~ inset from the lid edge (the antenna-cover parting line)
  const seamInsetW = SCREEN_W * 0.9, seamInsetH = SCREEN_H * 0.86;
  [[seamInsetW, 0.006, 0, seamInsetH / 2], [seamInsetW, 0.006, 0, -seamInsetH / 2]].forEach(([w, h, , oy]) => {
    const sm = new THREE.Mesh(new THREE.BoxGeometry(w, h, 0.004), lidSeamMat);
    sm.position.set(0, SCREEN_H / 2 + oy, lidBackZ);
    lid.add(sm);
  });
  [[0.006, seamInsetH, seamInsetW / 2], [0.006, seamInsetH, -seamInsetW / 2]].forEach(([w, h, ox]) => {
    const sm = new THREE.Mesh(new THREE.BoxGeometry(w, h, 0.004), lidSeamMat);
    sm.position.set(ox, SCREEN_H / 2, lidBackZ);
    lid.add(sm);
  });
  // four corner fasteners on the lid back (tiny torx dots — built lying in the X-Y plane so
  // their heads face -localZ, the lid back). screwDot is a Y-axis cylinder; rotate to face Z.
  const lidScrewMat = metal(0x303236, 0.4);
  [
    [-SCREEN_W * 0.42, SCREEN_H * 0.44], [SCREEN_W * 0.42, SCREEN_H * 0.44],
    [-SCREEN_W * 0.42, -SCREEN_H * 0.44], [SCREEN_W * 0.42, -SCREEN_H * 0.44],
  ].forEach(([cx, cy]) => {
    const sd = screwDot(0.016, lidScrewMat, lidSeamMat);
    sd.rotation.x = -Math.PI / 2;            // head now faces -localZ
    sd.position.set(cx, SCREEN_H / 2 + cy, lidBackZ - 0.004);
    lid.add(sd);
  });

  // ============================ VILLAGE NOD: corner antenna + flag ============================
  // It's the HUB — a small antenna on the back-right corner of the deck, topped with a tiny
  // wheat flag (matches the town palette) + a blinking beacon LED. Understated; the chassis
  // is the star. This is the "it belongs in a town" cue (eave/chimney equivalent).
  const antBaseX = DECK_W * 0.46, antBaseZ = -DECK_D * 0.42;
  const mast = new THREE.Mesh(
    new THREE.CylinderGeometry(0.012, 0.018, 1.1, 8),
    metal(C_SILVER, 0.35),
  );
  mast.position.set(antBaseX, deckTopY + 0.55, antBaseZ);
  group.add(mast);
  // beacon LED at the mast tip (red aviation-style blink — pulsed)
  const beaconMat = emissive(0xff3a2a, 1.8);
  ledMats.push(beaconMat);
  const beacon = new THREE.Mesh(new THREE.SphereGeometry(0.03, 10, 8), beaconMat);
  beacon.position.set(antBaseX, deckTopY + 1.1, antBaseZ);
  group.add(beacon);
  // a tiny flag just below the beacon — a thin curved plane (double-sided)
  const flagMat = new THREE.MeshStandardMaterial({
    color: C_FLAG, metalness: 0.1, roughness: 0.75, side: THREE.DoubleSide,
  });
  const flag = new THREE.Mesh(new THREE.PlaneGeometry(0.34, 0.2), flagMat);
  flag.position.set(antBaseX + 0.18, deckTopY + 0.92, antBaseZ);
  group.add(flag);

  // ============================ wire the animation contract ============================
  group.userData.fans = fans;     // village animator spins each (Z-rotation about its axle)
  group.userData.rgb = rgbMats;   // hue-cycled emissives (the two crimson brand dots)
  group.userData.leds = ledMats;  // gently pulsed emissives (backlight, terminal, LEDs, beacon)
  // stash the base emissive colors so the animator can hue-cycle without losing them, and a
  // base intensity for clean pulsing (mirrors the avatar/house animator convention).
  rgbMats.forEach((m) => { m.userData.baseHue = new THREE.Color(m.emissive.getHex()); });
  ledMats.forEach((m) => { m.userData.baseIntensity = m.emissiveIntensity; });
  group.userData.kind = meta.kind;
  // The hub is the town's CIVIC CENTER: the keyboard well = the agents' office floor, the
  // screen = the public jumbotron. Expose the metrics (local space; the village scales them).
  group.userData.office = { deckTopY, wellW, wellD, wellZ };
  group.userData.screen = { mat: screenGlow, lid, w: displayW, h: SCREEN_H };

  return group;
}
