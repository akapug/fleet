// corsair-4000d-am5.js — a cartoony-realism 3D chassis for the Pack Commons village.
//
// The machine: Corsair 4000D Airflow (spot / AM5). Black steel mid-tower, TALL.
// Signature read: the high-airflow MESH front with THREE big 120mm RGB fans stacked
// behind it (real 7-blade fan Groups that SPIN, glowing RGB through the mesh), a tinted
// TEMPERED-GLASS left panel showing a faint interior glow, a magnetic top dust filter,
// a low CORSAIR sail logo, glossy/matte black metal, rubber feet.
//
// Stylized-PBR (Pixar-ish): real proportions + beveled edges + metal/glass materials +
// glowing RGB, but chunky and charming and slightly exaggerated so it reads as a friendly
// "village building" version of the box. NOT flat cel-shading. The scene provides lights
// AND a PMREM env map, so MeshStandardMaterial picks up real reflections.
//
// Offline law: the ONLY import is the bare specifier 'three' (importmap-resolved). Every
// surface is procedural geometry + CanvasTexture; no external assets, no fetch, no CDN.
import * as THREE from 'three';

// meta — the village reads this to size/label the building before build().
export const meta = { kind: 'corsair-4000d-am5', label: 'Corsair 4000D Airflow', height: 3.4 };

// ---- palette (a touch exaggerated/saturated so it reads "cartoon-real", not literal) ----
const C_STEEL_DARK = 0x141417; // matte chassis steel (sides, top, frame)
const C_STEEL_FACE = 0x0d0d10; // the slightly deeper front bezel
const C_MESH = 0x1b1b1f; // the perforated airflow mesh sheet
const C_TRIM = 0x26262b; // lighter machined-edge bevels (catches the env map)
const C_FOOT = 0x0a0a0b; // rubber feet
const C_GLASS_TINT = 0x10171d; // smoked tempered-glass tint
const C_INTERIOR = 0x0c0c0f; // the dim cavity behind the glass
const C_MOBO = 0x141a14; // a faint motherboard-green PCB
const C_GPU = 0x18181c; // the GPU shroud block
const C_INTERIOR_GLOW = 0x2a6cff; // the soft interior RGB-strip color
const C_AO = 0x000000; // ambient-occlusion-ish inset darkening (thin dark recess meshes)
const C_SCREW = 0x2c2c33; // thumbscrew / rivet heads (catch a little env-map glint)
const C_CABLE = 0x070709; // braided cable hints peeking through the glass
const C_PORT_PIN = 0x0a3a6e; // the blue tongue inside a USB-A jack

// ---- material helpers -------------------------------------------------------------------
// Chassis metal/plastic: smooth-shaded StandardMaterial, so the env map reflects cleanly.
function metal(color, metalness, roughness) {
  return new THREE.MeshStandardMaterial({
    color,
    metalness: metalness == null ? 0.78 : metalness,
    roughness: roughness == null ? 0.42 : roughness,
  });
}
// A strongly-emissive material that the village hue-cycles (RGB) or pulses (LED).
function emissive(color, intensity) {
  return new THREE.MeshStandardMaterial({
    color: 0x050505,
    emissive: color,
    emissiveIntensity: intensity == null ? 1.6 : intensity,
    metalness: 0.1,
    roughness: 0.5,
  });
}

// A tiny thumbscrew / rivet head: a short faceted cylinder with a brighter machined cap so it
// glints under the env map. Used to pepper panel corners + the back I/O plate (the cartoon-real
// "this thing is bolted together" cue). Reuses one shared head material to stay cheap.
const SCREW_MAT = metal(C_SCREW, 0.95, 0.22);
function screw(group, x, y, z, r, axis) {
  const head = new THREE.Mesh(new THREE.CylinderGeometry(r, r * 1.12, r * 0.7, 8), SCREW_MAT);
  // default axle faces +Z (front/back panels); axis==='x' for the side panels
  if (axis === 'x') head.rotation.z = Math.PI / 2; else head.rotation.x = Math.PI / 2;
  head.position.set(x, y, z); group.add(head);
  // a darker slot notch sunk into the head so it doesn't read as a plain bump
  const slot = new THREE.Mesh(new THREE.BoxGeometry(r * 1.4, r * 0.28, r * 0.3),
    metal(0x050506, 0.4, 0.7));
  if (axis === 'x') { slot.rotation.y = Math.PI / 2; slot.position.set(x + r * 0.36, y, z); }
  else slot.position.set(x, y, z + r * 0.36);
  group.add(slot);
  return head;
}

// A thin, very dark, single-sided inset plane laid just inside a recess (vent gully, port
// cluster, mesh perimeter) so the seam reads as a shadowed gap — a cheap fake-AO darkening
// that the PMREM env map won't wash out (it's matte black, near-zero metalness).
const AO_MAT = new THREE.MeshStandardMaterial({
  color: C_AO, metalness: 0.0, roughness: 1.0,
  transparent: true, opacity: 0.55, side: THREE.DoubleSide, depthWrite: false,
});
function aoInset(group, w, h, x, y, z, rotY) {
  const ao = new THREE.Mesh(new THREE.PlaneGeometry(w, h), AO_MAT);
  if (rotY) ao.rotation.y = rotY;
  ao.position.set(x, y, z); group.add(ao);
  return ao;
}

// The rear I/O plate texture: a stamped metal panel with a labelled motherboard back-panel
// cutout (audio jack ring, USB clusters, an HDMI/DP block, an RJ-45) + the PSU honeycomb.
// Crisp CanvasTexture so the rear reads as a real motherboard tray, not a blank slab.
function backPanelTexture() {
  const W = 512, H = 1024;
  const c = document.createElement('canvas'); c.width = W; c.height = H;
  const x = c.getContext('2d');
  x.fillStyle = '#101013'; x.fillRect(0, 0, W, H);
  // brushed-metal vertical streaks
  x.globalAlpha = 0.05;
  for (let i = 0; i < 200; i++) {
    x.strokeStyle = Math.random() > 0.5 ? '#ffffff' : '#000000';
    const xx = Math.random() * W;
    x.beginPath(); x.moveTo(xx, 0); x.lineTo(xx, H); x.stroke();
  }
  x.globalAlpha = 1;
  // the motherboard rear-I/O cutout (upper third): a recessed dark plate with bright ports
  x.fillStyle = '#050507'; x.fillRect(60, 80, W - 120, 240);
  x.strokeStyle = 'rgba(150,156,166,0.25)'; x.lineWidth = 3;
  x.strokeRect(60, 80, W - 120, 240);
  // round audio jacks (a friendly trio of coloured rings)
  const jacks = ['#39d0ff', '#79ff9e', '#ff7eb6'];
  jacks.forEach((col, i) => {
    x.beginPath(); x.arc(110 + i * 46, 130, 13, 0, 7); x.fillStyle = '#0b0b0e'; x.fill();
    x.lineWidth = 3; x.strokeStyle = col; x.stroke();
  });
  // USB-A clusters (blue tongues in dark mouths)
  for (let i = 0; i < 4; i++) {
    const ux = 90 + (i % 2) * 70, uy = 200 + Math.floor(i / 2) * 50;
    x.fillStyle = '#0b0b0e'; x.fillRect(ux, uy, 54, 22);
    x.fillStyle = '#1c6fd0'; x.fillRect(ux + 4, uy + 13, 46, 6);
  }
  // HDMI + DisplayPort block (two wide dark mouths)
  x.fillStyle = '#0b0b0e'; x.fillRect(300, 200, 64, 24);
  x.fillStyle = '#0b0b0e'; x.fillRect(300, 240, 64, 20);
  // RJ-45 with two link LEDs
  x.fillStyle = '#0b0b0e'; x.fillRect(300, 110, 70, 56);
  x.fillStyle = '#79ff9e'; x.fillRect(306, 116, 8, 6);
  x.fillStyle = '#ffcf4a'; x.fillRect(356, 116, 8, 6);
  // PSU honeycomb intake (bottom block) — a hex grid stamped into the plate
  x.strokeStyle = 'rgba(0,0,0,0.6)'; x.lineWidth = 2;
  const hr = 16;
  for (let row = 0, yy = 760; yy < H - 30; yy += hr * 1.5, row++) {
    const off = (row % 2) * hr * 0.87;
    for (let xx = 60 + off; xx < W - 40; xx += hr * 1.74) {
      x.beginPath();
      for (let k = 0; k < 6; k++) {
        const a = Math.PI / 6 + k * Math.PI / 3;
        const hx = xx + Math.cos(a) * hr, hy = yy + Math.sin(a) * hr;
        if (k === 0) x.moveTo(hx, hy); else x.lineTo(hx, hy);
      }
      x.closePath(); x.fillStyle = '#070709'; x.fill(); x.stroke();
    }
  }
  const t = new THREE.CanvasTexture(c);
  t.colorSpace = THREE.SRGBColorSpace; t.anisotropy = 8; t.needsUpdate = true;
  return t;
}

// A beveled box: the core box plus a slightly larger, slightly shorter "chamfer" shell so
// the silhouette never reads as a hard cube. The chamfer trim catches the env-map highlight.
function beveledBox(group, w, h, d, y, coreMat, trimMat, bevel) {
  const b = bevel == null ? 0.06 : bevel;
  // vertical chamfer band (a hair wider, a hair shorter — rounds the four tall edges)
  const band = new THREE.Mesh(new THREE.BoxGeometry(w + b, h - b * 2, d - b * 2), trimMat);
  band.position.y = y; group.add(band);
  // depth chamfer band (rounds the front/back edges)
  const band2 = new THREE.Mesh(new THREE.BoxGeometry(w - b * 2, h - b * 2, d + b), trimMat);
  band2.position.y = y; group.add(band2);
  // the solid core
  const core = new THREE.Mesh(new THREE.BoxGeometry(w, h, d), coreMat);
  core.position.y = y; group.add(core);
  return core;
}

// ---- canvas textures (high-res, procedural) --------------------------------------------
// The fine dotted/diagonal high-airflow steel mesh — the single most recognizable cue.
// Built as a real CanvasTexture so the perforation pattern is crisp even up close, then
// laid over REAL fan geometry behind it (the brief: signature cues are real geometry, the
// grille pattern is the texture that earns a canvas).
function meshFrontTexture() {
  const N = 1024;
  const c = document.createElement('canvas'); c.width = c.height = N;
  const x = c.getContext('2d');
  // base steel
  x.fillStyle = '#16161a'; x.fillRect(0, 0, N, N);
  // a soft top-down sheen so the panel reads as bent steel under the env map
  const g = x.createLinearGradient(0, 0, 0, N);
  g.addColorStop(0, 'rgba(255,255,255,0.06)');
  g.addColorStop(0.5, 'rgba(255,255,255,0.0)');
  g.addColorStop(1, 'rgba(0,0,0,0.20)');
  x.fillStyle = g; x.fillRect(0, 0, N, N);
  // the dotted perforation grid, offset every other row (the diagonal-read Airflow pattern)
  const step = 16, r = 4.4;
  for (let row = 0, yy = 12; yy < N - 6; yy += step, row++) {
    const off = (row % 2) * (step / 2);
    for (let xx = 12 + off; xx < N - 6; xx += step) {
      // punched hole: dark center, faint machined rim (the cartoon-real touch)
      x.beginPath(); x.arc(xx, yy, r, 0, 7); x.fillStyle = '#050507'; x.fill();
      x.beginPath(); x.arc(xx - 1, yy - 1, r * 0.55, 0, 7); x.fillStyle = 'rgba(120,128,140,0.18)'; x.fill();
    }
  }
  const t = new THREE.CanvasTexture(c);
  t.colorSpace = THREE.SRGBColorSpace; t.anisotropy = 8; t.needsUpdate = true;
  return t;
}

// A subtler version of the mesh for the top magnetic dust filter (finer weave).
function topFilterTexture() {
  const N = 512;
  const c = document.createElement('canvas'); c.width = c.height = N;
  const x = c.getContext('2d');
  x.fillStyle = '#17171b'; x.fillRect(0, 0, N, N);
  x.strokeStyle = 'rgba(0,0,0,0.5)'; x.lineWidth = 2;
  for (let i = 6; i < N; i += 10) { x.beginPath(); x.moveTo(i, 0); x.lineTo(i, N); x.stroke(); }
  for (let i = 6; i < N; i += 10) { x.beginPath(); x.moveTo(0, i); x.lineTo(N, i); x.stroke(); }
  x.strokeStyle = 'rgba(150,156,166,0.10)'; x.lineWidth = 1;
  for (let i = 6; i < N; i += 10) { x.beginPath(); x.moveTo(0, i); x.lineTo(N, i); x.stroke(); }
  const t = new THREE.CanvasTexture(c);
  t.colorSpace = THREE.SRGBColorSpace; t.needsUpdate = true;
  return t;
}

// The small CORSAIR "sails" wordmark + logo, low on the front (a crisp emissive-white decal
// over real bezel geometry — the brand cue everyone recognizes).
function logoTexture() {
  const W = 512, H = 160;
  const c = document.createElement('canvas'); c.width = W; c.height = H;
  const x = c.getContext('2d');
  x.clearRect(0, 0, W, H);
  // the three-sail mark (a stylized chevron trio), centered above the wordmark
  x.fillStyle = '#f2f2f4';
  const cx = W / 2, sy = 30;
  for (let i = 0; i < 3; i++) {
    const sw = 30 - i * 7;
    x.beginPath();
    x.moveTo(cx, sy + i * 4);
    x.lineTo(cx + sw, sy + 34 + i * 4);
    x.lineTo(cx - sw, sy + 34 + i * 4);
    x.closePath(); x.fill();
  }
  // wordmark
  x.fillStyle = '#eef0f3';
  x.font = '700 44px system-ui, sans-serif';
  x.textAlign = 'center'; x.textBaseline = 'middle';
  x.fillText('CORSAIR', cx, 124);
  const t = new THREE.CanvasTexture(c);
  t.colorSpace = THREE.SRGBColorSpace; t.needsUpdate = true;
  return t;
}

// ---- a real 7-blade 120mm RGB fan, built centered on its own Z-axle so a plain Z-rotation
// spins it cleanly. Returns { group, ring } so build() can register the ring as a hue-cycled
// RGB material. The blades themselves carry a dim shared RGB tint that glows through the mesh.
function makeFan(radius, bladeMat, ringMat) {
  const fan = new THREE.Group();
  // the fan frame (a square mount with a round bore) — matte black plastic
  const frameMat = metal(0x0c0c0e, 0.4, 0.6);
  const s = radius * 2.18;
  const frame = new THREE.Mesh(new THREE.BoxGeometry(s, s, 0.10), frameMat);
  frame.position.z = -0.07; fan.add(frame);
  // the glowing RGB ring (the lit halo around the impeller — the hero glow)
  const ring = new THREE.Mesh(new THREE.TorusGeometry(radius * 0.96, radius * 0.10, 12, 40), ringMat);
  fan.add(ring);
  // a second, inner diffuser ring (softer second light line)
  const inner = new THREE.Mesh(new THREE.TorusGeometry(radius * 0.62, radius * 0.05, 10, 32), ringMat);
  inner.position.z = 0.02; fan.add(inner);
  // the central hub (where the motor lives)
  const hub = new THREE.Mesh(new THREE.CylinderGeometry(radius * 0.26, radius * 0.30, 0.12, 18), metal(0x09090b, 0.5, 0.5));
  hub.rotation.x = Math.PI / 2; fan.add(hub);
  // a tiny lit dot on the hub cap (catches the eye when it spins)
  const cap = new THREE.Mesh(new THREE.CircleGeometry(radius * 0.18, 16), ringMat);
  cap.position.z = 0.065; fan.add(cap);
  // 7 swept blades, each a thin tapered box tilted like a real impeller
  const blades = new THREE.Group();
  for (let i = 0; i < 7; i++) {
    const blade = new THREE.Mesh(new THREE.BoxGeometry(radius * 0.30, radius * 0.84, 0.022), bladeMat);
    const a = (i / 7) * Math.PI * 2;
    // place the blade's root near the hub, sweeping outward, then pitch it for the airfoil look
    blade.position.set(Math.cos(a) * radius * 0.44, Math.sin(a) * radius * 0.44, 0.01);
    blade.rotation.z = a + Math.PI / 2;
    blade.rotation.y = 0.5; // pitch — gives the blade a 3D scoop
    blades.add(blade);
  }
  fan.add(blades);
  return { group: fan, ring };
}

// ---- build(spec) -> THREE.Group --------------------------------------------------------
// spec.rand(): deterministic float 0..1 for TINY per-instance variation only.
// spec.seed:   the same per-instance seed (kept for parity / future use).
export function build(spec) {
  const rand = (spec && spec.rand) || (() => 0.5);
  const group = new THREE.Group();
  group.name = 'chassis:corsair-4000d-am5';

  // animation-hook collectors (the village animator drives these each frame)
  const fans = [];   // fan Groups — Z-rotated to spin
  const rgb = [];    // emissive Materials — hue-cycled
  const leds = [];   // LED Materials — gently pulsed

  // ---- proportions: a TALL mid-tower. Footprint ~2.4 x 2.0, body ~3.0u tall on feet. ----
  const W = 2.4;   // width (X)
  const D = 2.0;   // depth (Z)
  const bodyH = 3.0;
  const footH = 0.14;
  const tiny = (rand() - 0.5) * 0.04; // a hair of per-instance lean variation, sub-perceptual

  // ---- rubber feet (four stubby pucks) so the box stands proud of the lawn ----
  // Each foot is a rubber puck + a slim metal mounting washer on top + a matte rubber contact
  // pad on the sole — the cartoon-real "anti-vibration foot" read, not a plain peg.
  const footMat = metal(C_FOOT, 0.12, 0.92);      // matte rubber
  const padMat = metal(0x060607, 0.05, 0.98);     // darker grippy sole
  const washerMat = metal(C_TRIM, 0.92, 0.26);    // glinty alloy washer
  const fx = W * 0.40, fz = D * 0.38;
  [[-fx, -fz], [fx, -fz], [-fx, fz], [fx, fz]].forEach(([px, pz]) => {
    const foot = new THREE.Mesh(new THREE.CylinderGeometry(0.16, 0.18, footH, 16), footMat);
    foot.position.set(px, footH / 2, pz); group.add(foot);
    const pad = new THREE.Mesh(new THREE.CylinderGeometry(0.13, 0.14, footH * 0.35, 16), padMat);
    pad.position.set(px, footH * 0.18, pz); group.add(pad);
    const washer = new THREE.Mesh(new THREE.CylinderGeometry(0.11, 0.11, 0.02, 16), washerMat);
    washer.position.set(px, footH + 0.01, pz); group.add(washer);
  });

  // ---- the chassis body: a beveled box (NOT a hard cube), sitting on the feet ----
  const bodyY = footH + bodyH / 2;
  const coreMat = metal(C_STEEL_DARK, 0.82, 0.40);
  const trimMat = metal(C_TRIM, 0.9, 0.30); // machined edges — glossier, grabs reflections
  beveledBox(group, W, bodyH, D, bodyY, coreMat, trimMat, 0.08);

  // a faint top-to-bottom seam line down each front corner (panel-gap realism)
  const seamMat = metal(0x050506, 0.3, 0.7);
  [-1, 1].forEach((s) => {
    const seam = new THREE.Mesh(new THREE.BoxGeometry(0.02, bodyH * 0.96, 0.02), seamMat);
    seam.position.set(s * (W / 2 - 0.02), bodyY, D / 2 + 0.001); group.add(seam);
  });
  // finer horizontal panel seams: a top-cap gap, a base-skirt gap, and a mid-panel break on
  // each long side — the recessed lines where the steel panels meet (panel-gap realism, sides).
  [-1, 1].forEach((s) => {
    [bodyY + bodyH * 0.46, bodyY - bodyH * 0.40].forEach((sy) => {
      const seamZ = new THREE.Mesh(new THREE.BoxGeometry(0.015, 0.018, D * 0.98), seamMat);
      seamZ.position.set(s * (W / 2 + 0.004), sy, 0); group.add(seamZ);
    });
  });
  // and matching shadow gullies behind those seams so they read as recessed, not painted-on
  [-1, 1].forEach((s) => {
    aoInset(group, D * 0.96, 0.05, s * (W / 2 + 0.002), bodyY + bodyH * 0.46, 0, Math.PI / 2);
    aoInset(group, D * 0.96, 0.05, s * (W / 2 + 0.002), bodyY - bodyH * 0.40, 0, Math.PI / 2);
  });

  // ===================== THE HERO FRONT (faces +Z) ========================================
  // recessed front bezel, then the perforated mesh sheet, with three fans living BEHIND it.
  const frontZ = D / 2;
  // The bezel is the dark cavity BACKING behind the fans (NOT a plate in front of them) — a solid
  // plate at frontZ-0.05 was occluding the fans entirely (the "black front" bug). At frontZ-0.55 it
  // sits behind the fans (frontZ-0.34) so their RGB glows forward through the mesh.
  const bezel = new THREE.Mesh(new THREE.BoxGeometry(W * 0.92, bodyH * 0.97, 0.06), metal(C_STEEL_FACE, 0.5, 0.7));
  bezel.position.set(0, bodyY, frontZ - 0.55); group.add(bezel);

  // The three 120mm RGB fans, stacked vertically, centered on their axles, set just behind
  // the mesh plane so the glow reads through the perforations. Each gets its OWN emissive ring
  // material (so they can hue-cycle slightly out of phase, like real ARGB) + a shared-tint blade.
  const fanR = W * 0.30;
  const fanZ = frontZ - 0.34;                       // behind the mesh sheet
  const fanYs = [bodyY - bodyH * 0.30, bodyY - bodyH * 0.02, bodyY + bodyH * 0.26];
  fanYs.forEach((fy, i) => {
    const ringMat = emissive(0x2a6cff, 5.0);        // bright halo (RGB) — punches through mesh + daylight
    const bladeMat = emissive(0x1a44cc, 2.0);        // blades carry a strong shared glow (RGB)
    const { group: fan, ring } = makeFan(fanR, bladeMat, ringMat);
    fan.position.set(tiny * (i - 1), fy, fanZ);
    // start each fan at a different angle so the stack looks lively from frame 0
    fan.rotation.z = rand() * Math.PI * 2;
    group.add(fan);
    fans.push(fan);
    rgb.push(ringMat, bladeMat);
    // remember the phase offset so the animator can stagger the hue per fan
    ring.userData.huePhase = i * 0.16;
    bladeMat.userData.huePhase = i * 0.16;

    // FRONT-SURFACE glow read: a bright RGB ring + lit hub painted on the front plane (in front of
    // the mesh) so each fan reads clearly from outside in daylight. (Emissive behind the perforated
    // mesh doesn't carry to the front reliably; front-surface emissive provably renders — like the
    // underglow.) These ARE the "3 glowing fans" you see; the geometry behind spins for the glass side.
    const faceRingMat = emissive(0x2a6cff, 3.2);
    faceRingMat.userData.huePhase = i * 0.16;
    const faceRing = new THREE.Mesh(new THREE.TorusGeometry(fanR * 0.76, fanR * 0.085, 12, 36), faceRingMat);
    faceRing.position.set(tiny * (i - 1), fy, frontZ + 0.03); group.add(faceRing);
    const faceDiscMat = emissive(0x12407a, 1.6);
    faceDiscMat.userData.huePhase = i * 0.16;
    const faceDisc = new THREE.Mesh(new THREE.CircleGeometry(fanR * 0.68, 24), faceDiscMat);
    faceDisc.position.set(tiny * (i - 1), fy, frontZ + 0.028); group.add(faceDisc);
    // a few soft spokes so it reads as a fan, not just a ring
    for (let b = 0; b < 5; b++) {
      const spoke = new THREE.Mesh(new THREE.BoxGeometry(fanR * 0.62, fanR * 0.05, 0.02), faceDiscMat);
      spoke.position.set(tiny * (i - 1), fy, frontZ + 0.032);
      spoke.rotation.z = (b / 5) * Math.PI * 2 + rand();
      group.add(spoke);
    }
    rgb.push(faceRingMat, faceDiscMat);
  });

  // The mesh sheet itself — a thin double-sided plane carrying the perforation CanvasTexture,
  // sitting in front of the fans. transparent+alpha-ish via a dark map + low metalness so the
  // RGB behind glows through the (dark) holes. Real geometry frame + canvas grille = the brief.
  const meshTex = meshFrontTexture();
  const meshMat = new THREE.MeshStandardMaterial({
    map: meshTex, color: C_MESH, metalness: 0.55, roughness: 0.55,
    transparent: true, opacity: 0.3, // a SEE-THROUGH grille — the bright fans behind must read clearly
  });
  const meshSheet = new THREE.Mesh(new THREE.PlaneGeometry(W * 0.88, bodyH * 0.92), meshMat);
  meshSheet.position.set(0, bodyY, frontZ + 0.012); group.add(meshSheet);
  // a chunky raised frame around the mesh (the snap-off Airflow front panel edge)
  const meshFrameMat = metal(C_TRIM, 0.85, 0.32);
  const fSpec = [
    [W * 0.90, 0.08, bodyY + bodyH * 0.47], [W * 0.90, 0.08, bodyY - bodyH * 0.47],
  ];
  fSpec.forEach(([fw, fh, fyy]) => {
    const bar = new THREE.Mesh(new THREE.BoxGeometry(fw, fh, 0.06), meshFrameMat);
    bar.position.set(0, fyy, frontZ + 0.02); group.add(bar);
  });
  [-1, 1].forEach((s) => {
    const bar = new THREE.Mesh(new THREE.BoxGeometry(0.08, bodyH * 0.94, 0.06), meshFrameMat);
    bar.position.set(s * W * 0.45, bodyY, frontZ + 0.02); group.add(bar);
  });
  // a shadow gully around the mesh perimeter so the panel reads as inset behind its frame
  aoInset(group, W * 0.9, 0.06, 0, bodyY + bodyH * 0.45, frontZ + 0.005);
  aoInset(group, W * 0.9, 0.06, 0, bodyY - bodyH * 0.45, frontZ + 0.005);
  // four rivet dots at the mesh-frame corners (the front panel's snap pins)
  [[W * 0.42, bodyH * 0.45], [-W * 0.42, bodyH * 0.45],
   [W * 0.42, -bodyH * 0.45], [-W * 0.42, -bodyH * 0.45]].forEach(([dx, dy]) => {
    screw(group, dx, bodyY + dy, frontZ + 0.04, 0.022);
  });

  // The CORSAIR sail logo, LOW on the front (just above the bottom frame) — emissive white so
  // it reads as a backlit badge. Real bezel plate + canvas decal.
  const logoMat = new THREE.MeshStandardMaterial({
    map: logoTexture(), transparent: true, color: 0x111114,
    emissive: 0xffffff, emissiveIntensity: 0.55, metalness: 0.2, roughness: 0.6,
  });
  const logo = new THREE.Mesh(new THREE.PlaneGeometry(W * 0.34, W * 0.34 * (160 / 512)), logoMat);
  logo.position.set(0, bodyY - bodyH * 0.40, frontZ + 0.03); group.add(logo);
  leds.push(logoMat); // gently pulse the backlight with the LED group

  // ===================== LEFT TEMPERED-GLASS PANEL (faces -X) =============================
  // A real tinted-glass MeshPhysical panel showing a faint interior glow (mobo + GPU block +
  // an RGB strip). The interior is built FIRST (inset), then the glass laid over it.
  const interior = new THREE.Group();
  interior.position.set(-W * 0.10, bodyY, 0);
  // dim cavity backing so the glass isn't see-through to the lawn
  const cavity = new THREE.Mesh(new THREE.BoxGeometry(W * 0.6, bodyH * 0.86, D * 0.78), metal(C_INTERIOR, 0.2, 0.9));
  interior.add(cavity);
  // a faint motherboard PCB on the back wall
  const mobo = new THREE.Mesh(new THREE.BoxGeometry(0.04, bodyH * 0.6, D * 0.5), metal(C_MOBO, 0.3, 0.7));
  mobo.position.set(W * 0.22, bodyH * 0.06, 0); interior.add(mobo);
  // the GPU shroud block (a chunky horizontal slab) + its own little glowing accent line
  const gpu = new THREE.Mesh(new THREE.BoxGeometry(0.42, 0.34, D * 0.46), metal(C_GPU, 0.6, 0.45));
  gpu.position.set(W * 0.04, -bodyH * 0.06, 0.04); interior.add(gpu);
  const gpuLed = emissive(0x39d0ff, 1.3);
  const gpuLine = new THREE.Mesh(new THREE.BoxGeometry(0.43, 0.03, D * 0.40), gpuLed);
  gpuLine.position.set(W * 0.04, -bodyH * 0.06 + 0.18, 0.05); interior.add(gpuLine);
  leds.push(gpuLed);
  // the interior RGB strip (a vertical light line up the back edge — hue-cycled)
  const stripMat = emissive(C_INTERIOR_GLOW, 3.0);
  const strip = new THREE.Mesh(new THREE.BoxGeometry(0.03, bodyH * 0.62, 0.03), stripMat);
  strip.position.set(W * 0.26, 0, -D * 0.30); interior.add(strip);
  rgb.push(stripMat);
  // FOUR RAM sticks standing on the mobo (the photo's 4 DIMMs), each capped with a lit RGB diffuser
  const ramMat = metal(0x0c0c10, 0.5, 0.55);
  [-0.12, -0.06, 0.0, 0.06].forEach((rz, ri) => {
    const ram = new THREE.Mesh(new THREE.BoxGeometry(0.045, bodyH * 0.22, 0.06), ramMat);
    ram.position.set(W * 0.16, bodyH * 0.16, rz + D * 0.04); interior.add(ram);
    const ramTop = emissive(C_INTERIOR_GLOW, 1.1);
    const cap = new THREE.Mesh(new THREE.BoxGeometry(0.045, 0.02, 0.06), ramTop);
    cap.position.set(W * 0.16, bodyH * 0.16 + bodyH * 0.12, rz + D * 0.04); interior.add(cap);
    ramTop.userData.huePhase = 0.3 + ri * 0.1; rgb.push(ramTop);
  });

  // --- THE HERO: the Corsair AIO pump-head — a round RGB disc on the CPU, facing the glass (-X).
  // The single most recognizable thing in the real photo (the rainbow ring with the sail logo).
  const pumpBody = new THREE.Mesh(new THREE.CylinderGeometry(0.22, 0.24, 0.16, 24), metal(0x0a0a0d, 0.5, 0.4));
  pumpBody.rotation.z = Math.PI / 2; // axle along X so the round face looks out the glass
  pumpBody.position.set(W * 0.05, bodyH * 0.17, 0.02); interior.add(pumpBody);
  const pumpFaceMat = emissive(0x6ad0ff, 2.4);  // the lit pump face (hue-cycled with the ring)
  const pumpFace = new THREE.Mesh(new THREE.CircleGeometry(0.2, 28), pumpFaceMat);
  pumpFace.rotation.y = -Math.PI / 2; pumpFace.position.set(W * 0.05 - 0.085, bodyH * 0.17, 0.02); interior.add(pumpFace);
  const pumpRingMat = emissive(0xff3a8c, 4.0);   // the circular RGB halo — the hero glow (hue-cycled)
  const pumpRing = new THREE.Mesh(new THREE.TorusGeometry(0.2, 0.035, 14, 40), pumpRingMat);
  pumpRing.rotation.y = Math.PI / 2; pumpRing.position.set(W * 0.05 - 0.088, bodyH * 0.17, 0.02); interior.add(pumpRing);
  // the little Corsair sail on the pump cap (a small bright mark at the hub)
  const sailMat = emissive(0xffffff, 1.4);
  const sail = new THREE.Mesh(new THREE.CircleGeometry(0.05, 12), sailMat);
  sail.rotation.y = -Math.PI / 2; sail.position.set(W * 0.05 - 0.092, bodyH * 0.17, 0.02); interior.add(sail);
  pumpRingMat.userData.huePhase = 0.0; pumpFaceMat.userData.huePhase = 0.08;
  rgb.push(pumpRingMat, pumpFaceMat); leds.push(sailMat);

  // --- the AIO tubes: two braided hoses sweeping from the pump down toward the front radiator/fans.
  const aioTubeMat = metal(0x070708, 0.2, 0.82);
  [-0.03, 0.03].forEach((to) => {
    const tube = new THREE.Mesh(new THREE.CylinderGeometry(0.032, 0.032, bodyH * 0.42, 8), aioTubeMat);
    tube.rotation.x = 0.7; tube.rotation.z = 0.35; // sweep forward + down toward the front fans
    tube.position.set(W * 0.05 - 0.02, bodyH * 0.04, 0.02 + to + D * 0.16); interior.add(tube);
  });

  // --- the Intel Arc GPU: the existing shroud block reads as an Arc card with a teal-lit fan.
  const arcFanMat = emissive(0x2ad0c0, 2.8); // Intel Arc teal
  const arcFan = new THREE.Mesh(new THREE.RingGeometry(0.05, 0.12, 22), arcFanMat);
  arcFan.rotation.y = -Math.PI / 2; arcFan.position.set(W * 0.04 - 0.215, -bodyH * 0.06, 0.04); interior.add(arcFan);
  const arcHub = new THREE.Mesh(new THREE.CircleGeometry(0.045, 14), emissive(0x39ffe0, 1.0));
  arcHub.rotation.y = -Math.PI / 2; arcHub.position.set(W * 0.04 - 0.216, -bodyH * 0.06, 0.04); interior.add(arcHub);
  leds.push(arcFanMat);
  // braided cable hints sweeping from the PSU corner up toward the mobo (just a few dark tubes)
  const cableMat = metal(C_CABLE, 0.2, 0.85);
  [[-bodyH * 0.30, -D * 0.20], [-bodyH * 0.26, -D * 0.12], [-bodyH * 0.22, -D * 0.04]].forEach(([cy, cz]) => {
    const cable = new THREE.Mesh(new THREE.CylinderGeometry(0.018, 0.018, bodyH * 0.28, 8), cableMat);
    cable.rotation.z = 0.5 + rand() * 0.2;
    cable.position.set(W * 0.18, cy, cz); interior.add(cable);
  });
  group.add(interior);

  // The glass panel itself — MeshPhysicalMaterial, real tinted tempered glass.
  const glassMat = new THREE.MeshPhysicalMaterial({
    color: C_GLASS_TINT,
    metalness: 0.0,
    roughness: 0.08,
    transmission: 0.9,
    transparent: true,
    opacity: 0.35,
    ior: 1.4,
    thickness: 0.4,
    side: THREE.DoubleSide,
  });
  const glass = new THREE.Mesh(new THREE.PlaneGeometry(D * 0.86, bodyH * 0.88), glassMat);
  glass.rotation.y = -Math.PI / 2;
  glass.position.set(-W / 2 - 0.012, bodyY, 0); group.add(glass);
  // a slim machined frame around the glass (the panel's aluminium border)
  const gFrameMat = metal(C_TRIM, 0.9, 0.28);
  [[0, bodyH * 0.45], [0, -bodyH * 0.45]].forEach(([gz, gy]) => {
    const bar = new THREE.Mesh(new THREE.BoxGeometry(0.04, 0.07, D * 0.88), gFrameMat);
    bar.position.set(-W / 2 - 0.012, bodyY + gy, gz); group.add(bar);
  });
  [-1, 1].forEach((s) => {
    const bar = new THREE.Mesh(new THREE.BoxGeometry(0.04, bodyH * 0.9, 0.07), gFrameMat);
    bar.position.set(-W / 2 - 0.012, bodyY, s * D * 0.43); group.add(bar);
  });
  // the two captive thumbscrews at the rear glass corners (how the 4000D panel hinges/latches)
  [bodyH * 0.42, -bodyH * 0.42].forEach((dy) => {
    screw(group, -W / 2 - 0.03, bodyY + dy, -D * 0.40, 0.04, 'x');
  });

  // GLASS-SIDE READ (same class as the front-fan fix): the hero interior glows rendered AT the
  // glass window (just outside the pane, facing the viewer) so they read clearly — emissive deep
  // behind the glass doesn't carry. The deep interior geometry stays for parallax; this is the read.
  const glassX = -W / 2 - 0.03; // just outside the glass pane, facing -X (the viewer)
  // the AIO pump RGB ring — the hero, upper area
  const gPumpMat = emissive(0xff3a8c, 4.2); gPumpMat.userData.huePhase = 0.0;
  const gPump = new THREE.Mesh(new THREE.TorusGeometry(0.3, 0.05, 12, 36), gPumpMat);
  gPump.rotation.y = Math.PI / 2; gPump.position.set(glassX, bodyY + bodyH * 0.14, -D * 0.04); group.add(gPump);
  const gPumpFaceMat = emissive(0x6ad0ff, 2.4); gPumpFaceMat.userData.huePhase = 0.08;
  const gPumpFace = new THREE.Mesh(new THREE.CircleGeometry(0.27, 24), gPumpFaceMat);
  gPumpFace.rotation.y = Math.PI / 2; gPumpFace.position.set(glassX + 0.004, bodyY + bodyH * 0.14, -D * 0.04); group.add(gPumpFace);
  // a tiny Corsair sail mark at the pump hub
  const gSailMat = emissive(0xffffff, 2.2);
  const gSail = new THREE.Mesh(new THREE.CircleGeometry(0.06, 12), gSailMat);
  gSail.rotation.y = Math.PI / 2; gSail.position.set(glassX + 0.008, bodyY + bodyH * 0.14, -D * 0.04); group.add(gSail);
  // the Intel Arc teal GPU fan, lower area
  const gArcMat = emissive(0x2ad0c0, 3.0);
  const gArc = new THREE.Mesh(new THREE.TorusGeometry(0.17, 0.045, 12, 28), gArcMat);
  gArc.rotation.y = Math.PI / 2; gArc.position.set(glassX, bodyY - bodyH * 0.16, D * 0.10); group.add(gArc);
  const gArcHub = new THREE.Mesh(new THREE.CircleGeometry(0.06, 16), emissive(0x39ffe0, 2.0));
  gArcHub.rotation.y = Math.PI / 2; gArcHub.position.set(glassX + 0.004, bodyY - bodyH * 0.16, D * 0.10); group.add(gArcHub);
  // a vertical RGB strip up the back edge + 4 RAM cap glints across the top
  const gStripMat = emissive(0x2a6cff, 3.4); gStripMat.userData.huePhase = 0.5;
  const gStrip = new THREE.Mesh(new THREE.BoxGeometry(0.05, bodyH * 0.66, 0.05), gStripMat);
  gStrip.position.set(glassX, bodyY, -D * 0.34); group.add(gStrip);
  const gRamMat = emissive(0x9a6bff, 3.0); gRamMat.userData.huePhase = 0.3;
  [-0.18, -0.06, 0.06, 0.18].forEach((rz) => {
    const ram = new THREE.Mesh(new THREE.BoxGeometry(0.05, bodyH * 0.2, 0.05), gRamMat);
    ram.position.set(glassX, bodyY + bodyH * 0.3, rz); group.add(ram);
  });
  rgb.push(gPumpMat, gPumpFaceMat, gArcMat, gStripMat, gRamMat);
  leds.push(gSailMat);

  // ===================== RIGHT SIDE VENTS (faces +X) ======================================
  // The solid steel right panel — the cable-management side. It gets: a column of slot vents
  // (with shadow gullies behind them), four corner thumbscrews holding the panel on, and a
  // single recessed finger-pull near the back edge (how you pop the panel off).
  const ventMat = metal(0x070708, 0.5, 0.7);
  const rightX = W / 2 + 0.012;
  // a faint full-panel AO wash so the solid side doesn't read flat under the env map
  aoInset(group, D * 0.9, bodyH * 0.8, W / 2 + 0.008, bodyY, 0, -Math.PI / 2).material =
    new THREE.MeshStandardMaterial({ color: C_AO, metalness: 0, roughness: 1,
      transparent: true, opacity: 0.14, side: THREE.DoubleSide, depthWrite: false });
  for (let i = 0; i < 7; i++) {
    const vy = bodyY - bodyH * 0.34 + i * 0.16;
    aoInset(group, D * 0.5, 0.07, W / 2 + 0.006, vy, -D * 0.06, -Math.PI / 2); // shadow gully
    const vent = new THREE.Mesh(new THREE.BoxGeometry(0.03, 0.05, D * 0.5), ventMat);
    vent.position.set(rightX, vy, -D * 0.06); group.add(vent);
  }
  // four panel thumbscrews (corners) + a finger-pull recess near the back-bottom
  [[bodyH * 0.44, D * 0.42], [bodyH * 0.44, -D * 0.42],
   [-bodyH * 0.44, D * 0.42], [-bodyH * 0.44, -D * 0.42]].forEach(([dy, dz]) => {
    screw(group, rightX, bodyY + dy, dz, 0.035, 'x');
  });
  const pull = new THREE.Mesh(new THREE.BoxGeometry(0.02, 0.12, 0.22), metal(0x050506, 0.4, 0.8));
  pull.position.set(rightX, bodyY - bodyH * 0.36, -D * 0.40); group.add(pull);

  // ===================== THE BACK (faces -Z) — rear I/O, exhaust, PCIe, PSU =================
  // The back of a real tower: a rear-mounted exhaust fan, the motherboard rear-I/O plate, a
  // stack of PCIe expansion-slot covers (one popped for the GPU), and the PSU at the bottom.
  const backZ = -D / 2;
  // the rear plate carrying the stamped-metal I/O CanvasTexture (mobo cutout + PSU honeycomb)
  const backMat = new THREE.MeshStandardMaterial({
    map: backPanelTexture(), color: 0x121215, metalness: 0.7, roughness: 0.5,
  });
  const backPlate = new THREE.Mesh(new THREE.PlaneGeometry(W * 0.9, bodyH * 0.94), backMat);
  backPlate.rotation.y = Math.PI; // face -Z
  backPlate.position.set(0, bodyY, backZ - 0.011); group.add(backPlate);
  // a rear 120mm exhaust fan recessed at the top-back (a 4th fan — also spins + glows RGB)
  const rearRingMat = emissive(0x2a6cff, 1.7);
  const rearBladeMat = emissive(0x123, 0.5);
  const { group: rearFan, ring: rearRing } = makeFan(W * 0.21, rearBladeMat, rearRingMat);
  rearFan.position.set(-W * 0.16, bodyY + bodyH * 0.30, backZ - 0.05);
  rearFan.rotation.y = Math.PI;      // impeller faces out the back
  rearFan.rotation.z = rand() * Math.PI * 2;
  group.add(rearFan); fans.push(rearFan);
  rgb.push(rearRingMat, rearBladeMat);
  rearRing.userData.huePhase = 0.5; rearBladeMat.userData.huePhase = 0.5;
  aoInset(group, W * 0.5, W * 0.5, -W * 0.16, bodyY + bodyH * 0.30, backZ - 0.02, Math.PI);
  // PCIe expansion-slot covers — a vertical ladder of vented brackets, one left OPEN for the GPU
  const slotMat = metal(0x0a0a0c, 0.6, 0.55);
  for (let i = 0; i < 7; i++) {
    const sy = bodyY + bodyH * 0.08 - i * 0.13;
    if (i === 1 || i === 2) { // the GPU output bracket: a dark open mouth with two display ports
      aoInset(group, 0.5, 0.10, W * 0.18, sy, backZ - 0.02, Math.PI);
      [[-0.06, '#39d0ff'], [0.06, '#79ff9e']].forEach(([dx]) => {
        const dp = new THREE.Mesh(new THREE.BoxGeometry(0.07, 0.045, 0.02), metal(0x040405, 0.3, 0.85));
        dp.position.set(W * 0.18 + dx, sy, backZ - 0.03); group.add(dp);
      });
      continue;
    }
    const cover = new THREE.Mesh(new THREE.BoxGeometry(0.5, 0.11, 0.03), slotMat);
    cover.position.set(W * 0.18, sy, backZ - 0.02); group.add(cover);
    screw(group, W * 0.34, sy, backZ - 0.04, 0.022); // each bracket pinned by a screw
  }
  // the PSU shroud / mains socket at the very bottom-back (a recessed kettle plug + I/O switch)
  const psuPlate = new THREE.Mesh(new THREE.BoxGeometry(W * 0.34, bodyH * 0.16, 0.04), metal(0x0c0c0e, 0.5, 0.55));
  psuPlate.position.set(-W * 0.22, bodyY - bodyH * 0.40, backZ - 0.03); group.add(psuPlate);
  const socket = new THREE.Mesh(new THREE.BoxGeometry(0.13, 0.10, 0.04), metal(0x040405, 0.3, 0.85));
  socket.position.set(-W * 0.27, bodyY - bodyH * 0.40, backZ - 0.05); group.add(socket);
  const psuSwitch = emissive(0xff5a4a, 0.7); // the red mains rocker (a dim LED-ish glow)
  const sw = new THREE.Mesh(new THREE.BoxGeometry(0.06, 0.04, 0.03), psuSwitch);
  sw.position.set(-W * 0.16, bodyY - bodyH * 0.40, backZ - 0.05); group.add(sw);
  leds.push(psuSwitch);
  // four rear-frame thumbscrews bracing the back panel
  [[bodyH * 0.45, -W * 0.40], [bodyH * 0.45, W * 0.40],
   [-bodyH * 0.45, -W * 0.40], [-bodyH * 0.45, W * 0.40]].forEach(([dy, dx]) => {
    screw(group, dx, bodyY + dy, backZ - 0.03, 0.03);
  });

  // ===================== TOP: magnetic dust filter + a village vent-cap ===================
  // The top of a 4000D is a magnetic mesh dust filter. We lay it just above the body, then add
  // a subtle low "roof-cap" lip + a tiny top vent so the box belongs among town buildings.
  const topY = footH + bodyH;
  const filterMat = new THREE.MeshStandardMaterial({
    map: topFilterTexture(), color: 0x141417, metalness: 0.5, roughness: 0.6,
  });
  const filter = new THREE.Mesh(new THREE.PlaneGeometry(W * 0.84, D * 0.82), filterMat);
  filter.rotation.x = -Math.PI / 2; filter.position.set(0, topY + 0.012, 0); group.add(filter);
  // the village nod: a low beveled roof-cap lip around the top edge (eave), understated
  const capMat = metal(C_TRIM, 0.85, 0.34);
  const cap = new THREE.Mesh(new THREE.BoxGeometry(W * 1.02, 0.08, D * 1.02), capMat);
  cap.position.set(0, topY + 0.04, 0); group.add(cap);
  // a tiny top exhaust vent (the "chimney" — a small raised slotted nub at the back)
  const chimney = new THREE.Mesh(new THREE.BoxGeometry(W * 0.22, 0.10, 0.16), metal(0x101013, 0.6, 0.45));
  chimney.position.set(0, topY + 0.12, -D * 0.30); group.add(chimney);
  for (let i = 0; i < 3; i++) {
    const slot = new THREE.Mesh(new THREE.BoxGeometry(W * 0.20, 0.02, 0.02), ventMat);
    slot.position.set(0, topY + 0.17, -D * 0.30 - 0.04 + i * 0.04); group.add(slot);
  }

  // ===================== FRONT-TOP I/O STRIP (the power button + ports) ===================
  // A real I/O strip across the top of the front bezel: a glowing power button (an LED), a
  // reset pip, two USB-A slots, a USB-C slot, and a 3.5mm jack — all chunky and readable.
  const ioStrip = new THREE.Mesh(new THREE.BoxGeometry(W * 0.7, 0.16, 0.06), metal(0x09090b, 0.6, 0.5));
  const ioY = bodyY + bodyH * 0.43;
  ioStrip.position.set(0, ioY, frontZ + 0.04); group.add(ioStrip);
  // glowing circular power button (an LED — gently pulsed)
  const pwrMat = emissive(0xffffff, 1.2);
  const pwr = new THREE.Mesh(new THREE.CylinderGeometry(0.05, 0.05, 0.04, 16), pwrMat);
  pwr.rotation.x = Math.PI / 2;
  pwr.position.set(-W * 0.28, ioY, frontZ + 0.07); group.add(pwr);
  leds.push(pwrMat);
  // tiny reset pip (a dim LED)
  const resetMat = emissive(0x39d0ff, 0.8);
  const reset = new THREE.Mesh(new THREE.CylinderGeometry(0.018, 0.018, 0.04, 10), resetMat);
  reset.rotation.x = Math.PI / 2;
  reset.position.set(-W * 0.18, ioY, frontZ + 0.07); group.add(reset);
  leds.push(resetMat);
  // tiny drive-activity LED beside the reset pip (a dim amber blink — pulsed)
  const hddMat = emissive(0xffb24a, 0.7);
  const hdd = new THREE.Mesh(new THREE.CylinderGeometry(0.013, 0.013, 0.04, 8), hddMat);
  hdd.rotation.x = Math.PI / 2;
  hdd.position.set(-W * 0.13, ioY, frontZ + 0.07); group.add(hdd);
  leds.push(hddMat);
  // the port slots — two USB-A (with blue tongues), a USB-C oval, a 3.5mm jack. Each port is a
  // dark recessed mouth (AO inset behind) so it reads as a real socket, not a painted rectangle.
  const portMat = metal(0x040405, 0.4, 0.8);
  const tongueMat = metal(C_PORT_PIN, 0.3, 0.6);
  // [centerX, w, h, kind] kind: 'a' usb-a (gets a tongue), 'c' usb-c (oval), 'j' jack (round)
  const ports = [[-0.02, 0.10, 0.05, 'a'], [0.10, 0.10, 0.05, 'a'], [0.22, 0.07, 0.04, 'c'], [0.31, 0.05, 0.05, 'j']];
  ports.forEach(([px, pw, ph, kind]) => {
    aoInset(group, pw * 1.3, ph * 1.3, W * px, ioY, frontZ + 0.05); // shadowed socket recess
    if (kind === 'j') {
      const jack = new THREE.Mesh(new THREE.CylinderGeometry(ph * 0.5, ph * 0.5, 0.04, 12), portMat);
      jack.rotation.x = Math.PI / 2; jack.position.set(W * px, ioY, frontZ + 0.06); group.add(jack);
      return;
    }
    const port = new THREE.Mesh(new THREE.BoxGeometry(pw, ph, 0.04), portMat);
    port.position.set(W * px, ioY, frontZ + 0.06); group.add(port);
    if (kind === 'a') { // the blue plastic tongue inside a USB-A jack
      const tongue = new THREE.Mesh(new THREE.BoxGeometry(pw * 0.82, ph * 0.28, 0.02), tongueMat);
      tongue.position.set(W * px, ioY - ph * 0.12, frontZ + 0.075); group.add(tongue);
    }
  });

  // ===================== BASE RGB UNDERGLOW (reads from ANY angle, day or night) ==========
  // A lit strip along the front-bottom edge + a soft glow spilling onto the lawn, so the box
  // reads as a GLOWING PC even in bright daylight — the fix for "still looks like a black box".
  const underMat = emissive(0x2a6cff, 3.4);
  const under = new THREE.Mesh(new THREE.BoxGeometry(W * 0.84, 0.06, 0.06), underMat);
  under.position.set(0, footH + 0.05, frontZ + 0.01); group.add(under);
  underMat.userData.huePhase = 0.7; rgb.push(underMat);
  // wrap the underglow a little down each front corner so it reads at 3/4 angles too
  [-1, 1].forEach((s) => {
    const edge = new THREE.Mesh(new THREE.BoxGeometry(0.06, bodyH * 0.5, 0.06), underMat);
    edge.position.set(s * W * 0.42, footH + bodyH * 0.25, frontZ + 0.01); group.add(edge);
  });
  // a soft static glow spilling onto the ground in front of the case (a faint disc)
  const spill = new THREE.Mesh(
    new THREE.CircleGeometry(W * 0.66, 24),
    new THREE.MeshBasicMaterial({ color: 0x3a78ff, transparent: true, opacity: 0.16, depthWrite: false }),
  );
  spill.rotation.x = -Math.PI / 2; spill.position.set(0, 0.025, frontZ + W * 0.28); group.add(spill);

  // ---- finalize: base sits on y=0, faces +Z, hooks on userData -------------------------
  group.userData.fans = fans; // fan Groups — village animator Z-rotates each to spin
  group.userData.rgb = rgb;   // emissive Materials — hue-cycled (fan rings/blades + interior strip)
  group.userData.leds = leds; // LED Materials — gently pulsed (power/reset/logo/gpu)
  group.userData.kind = meta.kind;
  return group;
}
