// hp-z8.js — cartoony-realism chassis model for the HP Z8 G4 Workstation ("lowears").
//
// The biggest-swing rebuild: NOT a flat-shaded box with a painted front, but a stylized-PBR
// (Pixar-ish) model of the ACTUAL machine — real proportions + beveled edges + metal/glass
// materials + glowing RGB, chunky and charming so it reads as a friendly "village building"
// version of the box.
//
// Signature cues, all REAL geometry (not decals):
//   - a front face of VERTICAL FINS as extruded fins forming the intake grille (the hero),
//   - a molded top-front carry handle (BMW-DesignWorks line),
//   - a cyan Z-by-HP emissive badge,
//   - a front status-light strip + USB-C I/O panel with tiny emissive LEDs,
//   - matte graphite chassis + a hint of brushed metal, feet, a tinted-glass side window,
//   - a subtle village roof-cap + tiny top vent so it belongs in a town.
//
// The scene supplies lights + a PMREM env map; materials are real PBR. The village animator
// drives userData.fans (spin), userData.rgb (hue-cycle), userData.leds (pulse) each frame.
import * as THREE from 'three';

export const meta = { kind: 'hp-z8', label: 'HP Z8 G4', height: 3.5 };

// ---- palette: matte graphite chassis, brushed accents, cyan Z-by-HP ----
const GRAPHITE = 0x2a2d33; // matte body graphite (slightly warm-cool)
const GRAPHITE_DK = 0x1c1e22; // recessed cavities / shadow lines
const BRUSHED = 0x9aa0a8; // hint of brushed aluminum (handle, fin tips, trim)
const BRUSHED_DK = 0x6b7078; // brushed in shadow
const FIN_FACE = 0x232629; // the dark intake mouth behind the fins
const CYAN_Z = 0x18b8e0; // Z-by-HP cyan
const RUBBER = 0x121316; // feet

// One body material maker: matte-ish graphite plastic/metal with smooth shading.
// metalness/roughness chosen so the env map reads as a soft studio reflection, not a mirror.
function bodyMat(color, opts) {
  return new THREE.MeshStandardMaterial({
    color, metalness: 0.62, roughness: 0.52, flatShading: false, ...(opts || {}),
  });
}
// Brushed-metal accent: more metallic, lower roughness, picks up the env map crisply.
function metalMat(color, rough) {
  return new THREE.MeshStandardMaterial({
    color, metalness: 0.88, roughness: rough == null ? 0.34 : rough, flatShading: false,
  });
}
// Emissive glow material; collected into userData so the animator can drive it.
function glowMat(color, intensity) {
  return new THREE.MeshStandardMaterial({
    color, emissive: color, emissiveIntensity: intensity == null ? 1.6 : intensity,
    metalness: 0.2, roughness: 0.5,
  });
}

// A high-res CanvasTexture: a fine brushed-metal streak map for the handle + trim, so the
// metal reads as anisotropic-ish brushed aluminum rather than a flat slab. Procedural only.
function brushedTexture() {
  const c = document.createElement('canvas');
  c.width = 512; c.height = 512;
  const x = c.getContext('2d');
  // base mid-grey, then thousands of faint horizontal streaks (deterministic — no rand()).
  x.fillStyle = '#8f959d'; x.fillRect(0, 0, 512, 512);
  for (let i = 0; i < 1600; i++) {
    const yy = (i * 137.5) % 512;            // golden-angle spread, stable
    const v = 0.5 + 0.5 * Math.sin(i * 12.9898);
    const g = Math.floor(120 + v * 90);
    x.strokeStyle = `rgba(${g},${g + 4},${g + 10},0.10)`;
    x.lineWidth = 1;
    x.beginPath(); x.moveTo(0, yy); x.lineTo(512, yy + (v - 0.5) * 3); x.stroke();
  }
  const t = new THREE.CanvasTexture(c);
  t.wrapS = t.wrapT = THREE.RepeatWrapping;
  t.anisotropy = 4;
  t.needsUpdate = true;
  return t;
}

// A high-res CanvasTexture for the cyan Z-by-HP badge plate: a crisp italic Z over a dark
// rounded plate with a faint "by HP" subline. Real glow comes from the emissive material;
// this map gives the badge its shape + lettering at 512px.
function zBadgeTexture() {
  const c = document.createElement('canvas');
  c.width = 512; c.height = 512;
  const x = c.getContext('2d');
  x.clearRect(0, 0, 512, 512);
  // dark plate
  x.fillStyle = '#0c1418';
  roundRect(x, 40, 120, 432, 272, 36); x.fill();
  // bright cyan italic Z (the hero glyph)
  x.fillStyle = '#3fe0ff';
  x.font = 'italic 900 240px Georgia, serif';
  x.textAlign = 'center'; x.textBaseline = 'middle';
  x.fillText('Z', 256, 232);
  // "by HP" subline
  x.fillStyle = '#bfeefb';
  x.font = '600 56px system-ui, sans-serif';
  x.fillText('by HP', 256, 348);
  const t = new THREE.CanvasTexture(c);
  t.needsUpdate = true;
  return t;
}

function roundRect(x, rx, ry, w, h, r) {
  x.beginPath();
  x.moveTo(rx + r, ry);
  x.arcTo(rx + w, ry, rx + w, ry + h, r);
  x.arcTo(rx + w, ry + h, rx, ry + h, r);
  x.arcTo(rx, ry + h, rx, ry, r);
  x.arcTo(rx, ry, rx + w, ry, r);
  x.closePath();
}

// A crisp model-name nameplate ("HP Z8 G4" / "by HP") rendered to a CanvasTexture so the front
// gets a real silk-screened label rather than a blank slab. Dark transparent ground, light text.
function nameplateTexture(line1, line2) {
  const c = document.createElement('canvas');
  c.width = 512; c.height = 128;
  const x = c.getContext('2d');
  x.clearRect(0, 0, 512, 128);
  x.fillStyle = '#0b0e11';
  roundRect(x, 4, 4, 504, 120, 18); x.fill();
  x.strokeStyle = 'rgba(154,160,168,0.4)'; x.lineWidth = 2; x.stroke();
  x.fillStyle = '#d6dde4';
  x.font = '800 58px system-ui, "Segoe UI", sans-serif';
  x.textAlign = 'left'; x.textBaseline = 'middle';
  x.fillText(line1, 28, 64);
  if (line2) {
    x.fillStyle = '#7f8893';
    x.font = '600 34px system-ui, sans-serif';
    x.fillText(line2, 28 + x.measureText(line1).width + 20, 70);
  }
  const t = new THREE.CanvasTexture(c);
  t.anisotropy = 4;
  t.needsUpdate = true;
  return t;
}

// A reusable screw / rivet dot: a tiny brushed-metal cylinder cap with a darkened recess collar
// underneath (the AO-ish ring) so it reads as a real fastener sunk into the panel. Returns a
// Group facing +Z by default; caller positions + rotates onto whichever face it sits on.
function makeScrew(r, screwMat, recessMat) {
  const g = new THREE.Group();
  // dark recess collar (sits flush, slightly larger — fakes the ambient-occlusion ring)
  const collar = new THREE.Mesh(new THREE.CylinderGeometry(r * 1.5, r * 1.5, 0.012, 12), recessMat);
  collar.rotation.x = Math.PI / 2;
  g.add(collar);
  // the screw head, proud of the collar
  const head = new THREE.Mesh(new THREE.CylinderGeometry(r, r * 0.92, 0.022, 12), screwMat);
  head.rotation.x = Math.PI / 2;
  head.position.z = 0.012;
  g.add(head);
  // a faint cross / phillips slot line across the head (a thin dark bar)
  const slot = new THREE.Mesh(new THREE.BoxGeometry(r * 1.5, r * 0.18, 0.006), recessMat);
  slot.position.z = 0.024;
  g.add(slot);
  return g;
}

// A thin dark inset panel placed just inside a recess to fake ambient occlusion — sits a hair
// behind a lighter surface so the recess darkens at its edges. Cheap, procedural, no shadows.
function aoInset(w, h, mat) {
  return new THREE.Mesh(new THREE.PlaneGeometry(w, h), mat);
}

// A small reusable fan: a ring + a spoked hub on its own Group, centered on the axle so a
// pure Z-rotation spins cleanly. Returned so the caller can position + register it.
function makeFan(radius, rgbMat) {
  const fan = new THREE.Group();
  // outer shroud ring (graphite)
  const ring = new THREE.Mesh(new THREE.TorusGeometry(radius, radius * 0.13, 10, 28), bodyMat(GRAPHITE_DK));
  fan.add(ring);
  // the spinning impeller: a thin disc + 7 blades + hub, all one child group on the axle.
  // the disc shares the RGB material so the fan face hue-cycles with the rest of the set.
  const impeller = new THREE.Group();
  const disc = new THREE.Mesh(new THREE.CircleGeometry(radius * 0.86, 28), rgbMat);
  impeller.add(disc);
  const blades = 7;
  for (let i = 0; i < blades; i++) {
    const blade = new THREE.Mesh(
      new THREE.BoxGeometry(radius * 0.62, radius * 0.16, 0.012),
      bodyMat(0x33373d, { roughness: 0.6 }),
    );
    const a = (i / blades) * Math.PI * 2;
    blade.position.set(Math.cos(a) * radius * 0.42, Math.sin(a) * radius * 0.42, 0.01);
    blade.rotation.z = a + 0.5; // skewed like a real impeller
    impeller.add(blade);
  }
  const hub = new THREE.Mesh(new THREE.CylinderGeometry(radius * 0.2, radius * 0.2, 0.06, 16), metalMat(BRUSHED_DK, 0.4));
  hub.rotation.x = Math.PI / 2;
  hub.position.z = 0.02;
  impeller.add(hub);
  fan.add(impeller);
  fan.userData.spin = impeller; // animator rotates THIS (centered on axle)
  return fan;
}

// build(spec) -> THREE.Group sitting on y=0, facing +Z. spec.rand() gives a tiny per-instance
// jitter (deterministic, seeded by the village) for fin-glow phase + handle micro-tilt.
export function build(spec) {
  const rand = (spec && typeof spec.rand === 'function') ? spec.rand : () => 0.5;
  const group = new THREE.Group();
  group.name = 'chassis:hp-z8';

  // shared maps + materials (one per build; small + procedural)
  const brushed = brushedTexture();
  // a near-black matte material reused for AO-ish recesses, panel seams + screw collars
  const aoMat = bodyMat(0x0c0e11, { metalness: 0.2, roughness: 0.9 });
  // tiny fasteners share one brushed head material
  const screwMat = metalMat(BRUSHED_DK, 0.3);

  // collectors the animator reads
  const fans = [];
  const rgb = [];
  const leds = [];

  // ---- overall dimensions: the TALLEST tower. footprint ~2.4 x 2.7, body ~3.4u tall ----
  const W = 2.4;   // x — width (front face)
  const D = 2.7;   // z — depth
  const BH = 3.4;  // y — body height (chassis, before roof-cap)

  // ============================================================
  // 1) BEVELED CHASSIS BODY — stacked, scaled boxes so the silhouette is chamfered, never a
  //    hard cube. A wide base plinth, the tall main body with a chamfer cap, and a top deck.
  // ============================================================
  const chassis = new THREE.Group();

  // base plinth (slightly wider, short) — grounds the tower like a building footing
  const plinth = new THREE.Mesh(new THREE.BoxGeometry(W, 0.22, D), bodyMat(GRAPHITE_DK));
  plinth.position.y = 0.11;
  chassis.add(plinth);

  // a thin chamfer ledge above the plinth (scaled-in box = beveled transition)
  const ledge = new THREE.Mesh(new THREE.BoxGeometry(W - 0.1, 0.1, D - 0.1), bodyMat(GRAPHITE));
  ledge.position.y = 0.27;
  chassis.add(ledge);

  // main body (the big graphite slab)
  const bodyH = BH - 0.6;
  const body = new THREE.Mesh(new THREE.BoxGeometry(W - 0.16, bodyH, D - 0.16), bodyMat(GRAPHITE));
  body.position.y = 0.32 + bodyH / 2;
  chassis.add(body);

  // top chamfer cap — a scaled-in box that bevels the top edge (the BMW DesignWorks lid line)
  const topY = 0.32 + bodyH;
  const cap = new THREE.Mesh(new THREE.BoxGeometry(W - 0.06, 0.16, D - 0.06), bodyMat(GRAPHITE));
  cap.position.y = topY + 0.08;
  chassis.add(cap);
  // a tiny secondary chamfer so the top reads rounded, not stepped
  const cap2 = new THREE.Mesh(new THREE.BoxGeometry(W - 0.28, 0.1, D - 0.28), bodyMat(BRUSHED_DK, { roughness: 0.45 }));
  cap2.position.y = topY + 0.2;
  chassis.add(cap2);

  // chamfered vertical corner strips — thin 45°-rotated brushed bars hugging the 4 main edges so
  // the corners catch a highlight (a bevel read) instead of a hard plastic seam. They sit ON the
  // existing edge, not outside it, so the silhouette is unchanged.
  const edgeMat = metalMat(BRUSHED_DK, 0.42);
  const exHalf = (W - 0.16) / 2, ezHalf = (D - 0.16) / 2;
  for (const ex of [-1, 1]) {
    for (const ez of [-1, 1]) {
      const chamfer = new THREE.Mesh(new THREE.BoxGeometry(0.05, bodyH * 0.98, 0.05), edgeMat);
      chamfer.position.set(ex * exHalf, 0.32 + bodyH / 2, ez * ezHalf);
      chamfer.rotation.y = Math.PI / 4; // diamond cross-section reads as a chamfer
      chassis.add(chamfer);
    }
  }

  group.add(chassis);

  const frontZ = (D - 0.16) / 2; // +Z front plane of the main body
  const backZ = -(D - 0.16) / 2; // -Z rear plane of the main body

  // ============================================================
  // 2) HERO: the front face of VERTICAL FINS — real extruded fins forming the intake grille.
  //    A dark recessed "mouth" with a column of tall thin vertical fins standing proud of it.
  // ============================================================
  const finGroup = new THREE.Group();

  // the recessed intake mouth (dark, set slightly behind the fins)
  const mouthW = W - 0.5;
  const mouthH = bodyH * 0.62;
  const mouthY = 0.32 + bodyH * 0.46;
  const mouth = new THREE.Mesh(
    new THREE.BoxGeometry(mouthW, mouthH, 0.08),
    bodyMat(FIN_FACE, { roughness: 0.7, metalness: 0.4 }),
  );
  mouth.position.set(0, mouthY, frontZ + 0.005);
  finGroup.add(mouth);

  // a subtle inner glow strip deep in the mouth so the intake reads as alive (LED-backed)
  const mouthGlow = glowMat(0x0a3a4a, 0.5);
  leds.push(mouthGlow);
  const mouthLight = new THREE.Mesh(new THREE.PlaneGeometry(mouthW - 0.1, mouthH - 0.1), mouthGlow);
  mouthLight.position.set(0, mouthY, frontZ - 0.02);
  finGroup.add(mouthLight);

  // the vertical fins: tall thin extruded bars standing proud of the mouth. Each fin has a
  // graphite body + a brushed-metal tip so light catches the leading edge (cartoony PBR pop).
  const finCount = 13;
  const finSpan = mouthW - 0.16;
  const finStep = finSpan / (finCount - 1);
  const finW = finStep * 0.42;
  const finH = mouthH - 0.12;
  for (let i = 0; i < finCount; i++) {
    const fx = -finSpan / 2 + i * finStep;
    // depth tapers very slightly toward the edges so the bank of fins reads as a gentle curve
    const edge = Math.abs(i - (finCount - 1) / 2) / ((finCount - 1) / 2);
    const proud = 0.12 - edge * 0.03;
    const fin = new THREE.Mesh(
      new THREE.BoxGeometry(finW, finH, proud),
      bodyMat(GRAPHITE, { roughness: 0.45, metalness: 0.7 }),
    );
    fin.position.set(fx, mouthY, frontZ + 0.04 + proud / 2);
    finGroup.add(fin);
    // brushed-metal leading-edge tip (a thin cap on the +Z face of each fin)
    const tip = new THREE.Mesh(
      new THREE.BoxGeometry(finW, finH, 0.02),
      metalMat(BRUSHED, 0.28),
    );
    tip.position.set(fx, mouthY, frontZ + 0.04 + proud + 0.005);
    finGroup.add(tip);
  }

  // a slim brushed bezel framing the fin face (panel seam around the grille)
  const bezelMat = metalMat(BRUSHED_DK, 0.4);
  const bezT = new THREE.Mesh(new THREE.BoxGeometry(mouthW + 0.12, 0.05, 0.12), bezelMat);
  bezT.position.set(0, mouthY + mouthH / 2 + 0.02, frontZ + 0.06); finGroup.add(bezT);
  const bezB = new THREE.Mesh(new THREE.BoxGeometry(mouthW + 0.12, 0.05, 0.12), bezelMat);
  bezB.position.set(0, mouthY - mouthH / 2 - 0.02, frontZ + 0.06); finGroup.add(bezB);
  const bezL = new THREE.Mesh(new THREE.BoxGeometry(0.05, mouthH + 0.12, 0.12), bezelMat);
  bezL.position.set(-mouthW / 2 - 0.04, mouthY, frontZ + 0.06); finGroup.add(bezL);
  const bezR = new THREE.Mesh(new THREE.BoxGeometry(0.05, mouthH + 0.12, 0.12), bezelMat);
  bezR.position.set(mouthW / 2 + 0.04, mouthY, frontZ + 0.06); finGroup.add(bezR);

  // four corner screws fastening the grille bezel to the chassis (real-fastener read)
  for (const sx of [-1, 1]) {
    for (const sy of [-1, 1]) {
      const sc = makeScrew(0.022, screwMat, aoMat);
      sc.position.set(sx * (mouthW / 2 + 0.04), mouthY + sy * (mouthH / 2 + 0.02), frontZ + 0.07);
      finGroup.add(sc);
    }
  }

  group.add(finGroup);

  // ============================================================
  // 3) MOLDED TOP-FRONT CARRY HANDLE — the signature BMW-DesignWorks grab handle, a chunky
  //    brushed-metal arch molded into the top-front edge. Built from a flat top bar + two
  //    descending legs into the chassis (a real bridge you could grab).
  // ============================================================
  const handle = new THREE.Group();
  const handleMat = metalMat(BRUSHED, 0.3);
  handleMat.map = brushed; handleMat.needsUpdate = true;
  const hbarW = W - 0.7;
  const hbarY = topY + 0.42;
  const hbarZ = frontZ - 0.18;
  // the grab bar (slightly rounded — cylinder reads as a molded handle)
  const bar = new THREE.Mesh(new THREE.CylinderGeometry(0.085, 0.085, hbarW, 16), handleMat);
  bar.rotation.z = Math.PI / 2;
  bar.position.set(0, hbarY, hbarZ);
  handle.add(bar);
  // the two legs anchoring the handle into the top deck
  for (const sx of [-1, 1]) {
    const leg = new THREE.Mesh(new THREE.CylinderGeometry(0.075, 0.085, 0.34, 12), handleMat);
    leg.position.set(sx * hbarW / 2, hbarY - 0.17, hbarZ);
    handle.add(leg);
    // a molded base block where the leg meets the chassis (the "molded into" look)
    const boss = new THREE.Mesh(new THREE.BoxGeometry(0.26, 0.12, 0.3), bodyMat(GRAPHITE, { roughness: 0.4 }));
    boss.position.set(sx * hbarW / 2, topY + 0.18, hbarZ + 0.02);
    handle.add(boss);
  }
  // a tiny deterministic micro-tilt so each instance feels hand-placed (rand only here)
  handle.rotation.x = (rand() - 0.5) * 0.02;
  group.add(handle);

  // ============================================================
  // 4) CYAN Z-by-HP EMISSIVE BADGE — a glowing recessed plate high on the front face. Real
  //    geometry (a beveled inset plate) + a 512px CanvasTexture for the crisp italic Z glyph.
  // ============================================================
  const badgeMat = new THREE.MeshStandardMaterial({
    map: zBadgeTexture(),
    emissive: new THREE.Color(CYAN_Z),
    emissiveMap: zBadgeTexture(),
    emissiveIntensity: 2.2,
    metalness: 0.3, roughness: 0.45, transparent: true,
  });
  rgb.push(badgeMat); // the Z hue-cycles gently with the RGB set (it is the brand glow)
  const badgeInset = new THREE.Mesh(new THREE.BoxGeometry(0.5, 0.42, 0.04), bodyMat(GRAPHITE_DK));
  const badgeY = 0.32 + bodyH * 0.86;
  badgeInset.position.set(0, badgeY, frontZ + 0.02);
  group.add(badgeInset);
  const badge = new THREE.Mesh(new THREE.PlaneGeometry(0.46, 0.38), badgeMat);
  badge.position.set(0, badgeY, frontZ + 0.045);
  group.add(badge);
  // a thin dark AO inset behind the badge plate so its recess edges read darkened
  const badgeAo = aoInset(0.56, 0.48, aoMat);
  badgeAo.position.set(0, badgeY, frontZ + 0.001);
  group.add(badgeAo);

  // a crisp silk-screened "HP Z8 G4" nameplate just under the badge (real label, not blank slab)
  const plateMat = new THREE.MeshStandardMaterial({
    map: nameplateTexture('Z8', 'G4 WORKSTATION'), transparent: true, metalness: 0.3, roughness: 0.6,
  });
  const namePlate = new THREE.Mesh(new THREE.PlaneGeometry(0.62, 0.155), plateMat);
  namePlate.position.set(0, badgeY - 0.34, frontZ + 0.03);
  group.add(namePlate);

  // ============================================================
  // 5) FRONT STATUS-LIGHT STRIP + USB-C I/O PANEL — a recessed I/O strip low on the front
  //    face with tiny emissive LEDs, real USB-C port slots, and a power button ring.
  // ============================================================
  const io = new THREE.Group();
  const ioY = 0.32 + bodyH * 0.16;
  // recessed I/O tray (dark inset)
  const tray = new THREE.Mesh(new THREE.BoxGeometry(W - 0.6, 0.46, 0.05), bodyMat(GRAPHITE_DK, { roughness: 0.65 }));
  tray.position.set(0, ioY, frontZ + 0.01);
  io.add(tray);
  // AO inset darkening the back of the I/O well so the recess has depth
  const trayAo = aoInset(W - 0.66, 0.4, aoMat);
  trayAo.position.set(0, ioY, frontZ - 0.005);
  io.add(trayAo);
  // two small screws fastening the I/O tray (left + right of the well)
  for (const sx of [-1, 1]) {
    const sc = makeScrew(0.018, screwMat, aoMat);
    sc.position.set(sx * ((W - 0.6) / 2 - 0.03), ioY - 0.18, frontZ + 0.04);
    io.add(sc);
  }

  // power button: a brushed ring with an emissive cyan core (pulses as an LED)
  const pwrRing = new THREE.Mesh(new THREE.TorusGeometry(0.07, 0.018, 10, 20), metalMat(BRUSHED, 0.3));
  pwrRing.position.set(-(W - 0.6) / 2 + 0.16, ioY + 0.08, frontZ + 0.05);
  io.add(pwrRing);
  const pwrLed = glowMat(0x33e0ff, 2.0);
  leds.push(pwrLed);
  const pwrCore = new THREE.Mesh(new THREE.CircleGeometry(0.045, 16), pwrLed);
  pwrCore.position.set(-(W - 0.6) / 2 + 0.16, ioY + 0.08, frontZ + 0.055);
  io.add(pwrCore);

  // status-light strip: a row of tiny emissive LEDs (amber/green/cyan) — drive/network/activity
  const ledColors = [0x33e0ff, 0x4cff8a, 0xffc24a, 0x4cff8a, 0x33e0ff];
  const ledStartX = -(W - 0.6) / 2 + 0.36;
  for (let i = 0; i < ledColors.length; i++) {
    const m = glowMat(ledColors[i], 1.8);
    leds.push(m);
    const dot = new THREE.Mesh(new THREE.SphereGeometry(0.022, 10, 8), m);
    dot.position.set(ledStartX + i * 0.1, ioY + 0.13, frontZ + 0.05);
    io.add(dot);
    // a little chamfered housing around each LED so it reads as a real indicator
    const housing = new THREE.Mesh(new THREE.CylinderGeometry(0.03, 0.034, 0.03, 10), bodyMat(0x16181c));
    housing.rotation.x = Math.PI / 2;
    housing.position.set(ledStartX + i * 0.1, ioY + 0.13, frontZ + 0.035);
    io.add(housing);
  }

  // USB-C port slots: real recessed rounded slots on the right of the I/O tray
  for (let i = 0; i < 2; i++) {
    const portX = (W - 0.6) / 2 - 0.14 - i * 0.18;
    const port = new THREE.Mesh(new THREE.BoxGeometry(0.1, 0.04, 0.06), bodyMat(0x0c0d10, { roughness: 0.8 }));
    port.position.set(portX, ioY + 0.06, frontZ + 0.04);
    io.add(port);
    // a hint of brushed contact inside the port
    const contact = new THREE.Mesh(new THREE.BoxGeometry(0.07, 0.012, 0.02), metalMat(BRUSHED_DK, 0.4));
    contact.position.set(portX, ioY + 0.06, frontZ + 0.06);
    io.add(contact);
  }
  // a couple of full-size USB-A slots below
  for (let i = 0; i < 2; i++) {
    const portX = (W - 0.6) / 2 - 0.14 - i * 0.18;
    const port = new THREE.Mesh(new THREE.BoxGeometry(0.12, 0.05, 0.05), bodyMat(0x0c0d10, { roughness: 0.8 }));
    port.position.set(portX, ioY - 0.08, frontZ + 0.04);
    io.add(port);
  }
  group.add(io);

  // ============================================================
  // 6) SIDE GLASS PANEL — a real tinted-glass side window (left, -X) showing two glowing
  //    RGB intake fans inside. MeshPhysicalMaterial with transmission for true glass.
  // ============================================================
  const sideX = (W - 0.16) / 2;
  const glassMat = new THREE.MeshPhysicalMaterial({
    color: 0x222a30,
    transmission: 0.9,
    transparent: true,
    opacity: 0.35,
    roughness: 0.08,
    metalness: 0.0,
    ior: 1.4,
    thickness: 0.4,
    side: THREE.DoubleSide,
  });
  const glass = new THREE.Mesh(new THREE.PlaneGeometry(D * 0.72, bodyH * 0.74), glassMat);
  glass.position.set(-sideX - 0.005, 0.32 + bodyH * 0.5, 0);
  glass.rotation.y = Math.PI / 2;
  group.add(glass);

  // a brushed frame around the glass (panel seam)
  const gframeMat = metalMat(BRUSHED_DK, 0.4);
  const gW = D * 0.72, gH = bodyH * 0.74, gY = 0.32 + bodyH * 0.5;
  for (const [w2, h2, dy, dz] of [[gW + 0.08, 0.04, gH / 2 + 0.02, 0], [gW + 0.08, 0.04, -gH / 2 - 0.02, 0], [0.04, gH + 0.08, 0, gW / 2 + 0.02], [0.04, gH + 0.08, 0, -gW / 2 - 0.02]]) {
    const seam = new THREE.Mesh(new THREE.BoxGeometry(0.04, h2, w2 === 0.04 ? gW + 0.08 : w2), gframeMat);
    seam.position.set(-sideX - 0.01, gY + dy, dz);
    group.add(seam);
  }
  // four corner thumbscrews holding the glass panel on (face -X out, so rotate the screw group)
  for (const sy of [-1, 1]) {
    for (const sz of [-1, 1]) {
      const sc = makeScrew(0.026, screwMat, aoMat);
      sc.position.set(-sideX - 0.02, gY + sy * (gH / 2 + 0.02), sz * (gW / 2 + 0.02));
      sc.rotation.y = -Math.PI / 2; // its +Z now points out the -X face
      group.add(sc);
    }
  }

  // two RGB intake fans behind the glass (mounted on the inner -X wall, facing +X out)
  for (let i = 0; i < 2; i++) {
    const rgbMat = glowMat(0x33ccff, 1.4);
    rgb.push(rgbMat);
    const fan = makeFan(0.34, rgbMat);
    fan.position.set(-sideX + 0.16, 0.32 + bodyH * (0.34 + i * 0.34), D * 0.18);
    fan.rotation.y = Math.PI / 2; // face out the +X glass; spins on its local Z (the axle)
    group.add(fan);
    fans.push(fan.userData.spin); // animator spins the impeller (centered on axle)
  }

  // ============================================================
  // 7) SIDE VENTS — extruded vent louvers on the right (-X is glass, so vents on +X side) and
  //    a panel seam down the rear. Real geometry, chunky and readable.
  // ============================================================
  const ventMat = bodyMat(GRAPHITE_DK, { roughness: 0.6 });
  for (let i = 0; i < 8; i++) {
    const slot = new THREE.Mesh(new THREE.BoxGeometry(0.04, bodyH * 0.5, D * 0.5), ventMat);
    slot.position.set(sideX + 0.005, 0.32 + bodyH * 0.5, -D * 0.06);
    slot.position.y = 0.32 + bodyH * 0.28 + i * (bodyH * 0.5 / 8);
    slot.scale.y = 0.4;
    group.add(slot);
  }
  // a clean panel-seam line down the front-right edge (the BMW lid line)
  const seamMat = bodyMat(0x14161a);
  const frontSeam = new THREE.Mesh(new THREE.BoxGeometry(0.02, bodyH * 0.9, 0.02), seamMat);
  frontSeam.position.set(sideX - 0.02, 0.32 + bodyH * 0.5, frontZ - 0.02);
  group.add(frontSeam);

  // a recessed pull-latch handle on the vented side panel (the tool-less side-cover release) —
  // a brushed grip bar sunk into a dark pocket, with a thumbscrew below it. Reads as removable.
  const latchPocket = new THREE.Mesh(new THREE.BoxGeometry(0.05, 0.34, 0.14), aoMat);
  latchPocket.position.set(sideX + 0.01, 0.32 + bodyH * 0.62, -D * 0.22);
  group.add(latchPocket);
  const latchBar = new THREE.Mesh(new THREE.CylinderGeometry(0.03, 0.03, 0.24, 12), metalMat(BRUSHED, 0.3));
  latchBar.position.set(sideX + 0.05, 0.32 + bodyH * 0.62, -D * 0.22);
  group.add(latchBar);
  const latchScrew = makeScrew(0.03, screwMat, aoMat);
  latchScrew.position.set(sideX + 0.04, 0.32 + bodyH * 0.42, -D * 0.22);
  latchScrew.rotation.y = Math.PI / 2; // points out the +X face
  group.add(latchScrew);
  // a faint panel seam framing the whole removable side cover
  for (const [sy, sh] of [[bodyH * 0.5, 0.02], [-bodyH * 0.5, 0.02]]) {
    const sideSeam = new THREE.Mesh(new THREE.BoxGeometry(0.03, sh, D * 0.78), seamMat);
    sideSeam.position.set(sideX, 0.32 + bodyH * 0.5 + sy * 0.5, -D * 0.04);
    group.add(sideSeam);
  }

  // ============================================================
  // 7b) BACK PANEL (-Z) — give the rear real workstation I/O: a PSU exhaust grille, a column of
  //     PCIe expansion-slot covers with thumbscrews, a rear I/O cluster (RJ45 + USB stack), a
  //     C14 power inlet, and a soft drooping power-cable hint. All real geometry, chunky+readable.
  // ============================================================
  const back = new THREE.Group();
  const backFaceZ = backZ - 0.01;

  // recessed rear well (the dark sunken rear face the I/O sits in)
  const rearWell = new THREE.Mesh(new THREE.BoxGeometry(W - 0.3, bodyH * 0.86, 0.04), bodyMat(GRAPHITE_DK, { roughness: 0.7 }));
  rearWell.position.set(0, 0.32 + bodyH * 0.5, backFaceZ + 0.005);
  back.add(rearWell);

  // PSU exhaust grille — a honeycomb-ish block of fine horizontal louvers, top-left of the rear
  const psuW = W * 0.36, psuH = bodyH * 0.26, psuX = -(W - 0.3) / 2 + psuW / 2 + 0.06, psuY = 0.32 + bodyH * 0.78;
  const psuFrame = new THREE.Mesh(new THREE.BoxGeometry(psuW + 0.06, psuH + 0.06, 0.03), bodyMat(GRAPHITE, { roughness: 0.5 }));
  psuFrame.position.set(psuX, psuY, backFaceZ - 0.01);
  back.add(psuFrame);
  const psuAo = aoInset(psuW, psuH, aoMat);
  psuAo.position.set(psuX, psuY, backFaceZ - 0.02);
  psuAo.rotation.y = Math.PI; // faces -Z
  back.add(psuAo);
  for (let i = 0; i < 9; i++) {
    const louver = new THREE.Mesh(new THREE.BoxGeometry(psuW, 0.014, 0.02), bodyMat(BRUSHED_DK, { roughness: 0.5 }));
    louver.position.set(psuX, psuY - psuH / 2 + 0.02 + i * (psuH / 9), backFaceZ - 0.015);
    back.add(louver);
  }
  // the round PSU fan grille below it (a ring + spokes — static, decorative)
  const psuFanRing = new THREE.Mesh(new THREE.TorusGeometry(psuW * 0.32, 0.02, 8, 22), bodyMat(BRUSHED_DK, { roughness: 0.5 }));
  psuFanRing.position.set(psuX, psuY - psuH / 2 - 0.34, backFaceZ - 0.02);
  back.add(psuFanRing);
  for (let i = 0; i < 6; i++) {
    const spoke = new THREE.Mesh(new THREE.BoxGeometry(psuW * 0.6, 0.012, 0.012), bodyMat(0x16181c));
    spoke.position.set(psuX, psuY - psuH / 2 - 0.34, backFaceZ - 0.025);
    spoke.rotation.z = (i / 6) * Math.PI;
    back.add(spoke);
  }

  // C14 power inlet (the kettle socket) — a small dark trapezoid block, bottom-left of the rear
  const inletX = -(W - 0.3) / 2 + 0.14, inletY = 0.32 + bodyH * 0.12;
  const inlet = new THREE.Mesh(new THREE.BoxGeometry(0.16, 0.12, 0.06), bodyMat(0x0b0c0f, { roughness: 0.8 }));
  inlet.position.set(inletX, inletY, backFaceZ - 0.02);
  back.add(inlet);
  // the three socket pins (faint brushed nubs) inside the inlet
  for (const px of [-0.04, 0, 0.04]) {
    const pin = new THREE.Mesh(new THREE.BoxGeometry(0.012, 0.03, 0.02), metalMat(BRUSHED, 0.4));
    pin.position.set(inletX + px, inletY, backFaceZ - 0.05);
    back.add(pin);
  }
  // a soft drooping power-cable hint plugged into the inlet, curving down to the ground behind
  const cableMat = bodyMat(0x0a0a0c, { metalness: 0.1, roughness: 0.85 });
  const cablePath = new THREE.CatmullRomCurve3([
    new THREE.Vector3(inletX, inletY, backFaceZ - 0.08),
    new THREE.Vector3(inletX - 0.05, inletY - 0.35, backZ - 0.28),
    new THREE.Vector3(inletX - 0.02, 0.12, backZ - 0.42),
    new THREE.Vector3(inletX + 0.18, 0.06, backZ - 0.5),
  ]);
  const cable = new THREE.Mesh(new THREE.TubeGeometry(cablePath, 24, 0.035, 8, false), cableMat);
  back.add(cable);
  // the molded plug head where the cable meets the inlet
  const plug = new THREE.Mesh(new THREE.BoxGeometry(0.14, 0.1, 0.1), cableMat);
  plug.position.set(inletX, inletY - 0.02, backZ - 0.1);
  back.add(plug);

  // PCIe expansion-slot covers — a vertical column of thin brackets with a thumbscrew each,
  // center-right of the rear (the GPU / add-in-card slots of a workstation).
  const slotX = (W - 0.3) / 2 - 0.22, slotTopY = 0.32 + bodyH * 0.62;
  for (let i = 0; i < 6; i++) {
    const sy = slotTopY - i * 0.18;
    const bracket = new THREE.Mesh(new THREE.BoxGeometry(0.14, 0.15, 0.03), metalMat(BRUSHED_DK, 0.45));
    bracket.position.set(slotX, sy, backFaceZ - 0.01);
    back.add(bracket);
    // a slot vent cut into each bracket (dark inset)
    const slotVent = aoInset(0.08, 0.09, aoMat);
    slotVent.position.set(slotX, sy, backFaceZ - 0.02);
    slotVent.rotation.y = Math.PI;
    back.add(slotVent);
    // the captive thumbscrew at the top of each bracket
    const tscrew = makeScrew(0.015, screwMat, aoMat);
    tscrew.position.set(slotX, sy + 0.085, backFaceZ - 0.02);
    tscrew.rotation.y = Math.PI;
    back.add(tscrew);
  }

  // rear motherboard I/O cluster — a stacked block of ports (RJ45 + a USB tower) above the slots
  const ioClusterX = (W - 0.3) / 2 - 0.1, ioClusterY = slotTopY + 0.34;
  const clusterPlate = new THREE.Mesh(new THREE.BoxGeometry(0.26, 0.4, 0.03), bodyMat(0x101216, { roughness: 0.7 }));
  clusterPlate.position.set(ioClusterX - 0.06, ioClusterY, backFaceZ - 0.01);
  back.add(clusterPlate);
  // two RJ45 jacks (dark squares with a faint metal lip)
  for (let i = 0; i < 2; i++) {
    const rj = new THREE.Mesh(new THREE.BoxGeometry(0.07, 0.06, 0.04), bodyMat(0x07080a, { roughness: 0.85 }));
    rj.position.set(ioClusterX - 0.06, ioClusterY + 0.13 - i * 0.085, backFaceZ - 0.025);
    back.add(rj);
    const rjlip = new THREE.Mesh(new THREE.BoxGeometry(0.075, 0.012, 0.01), metalMat(BRUSHED_DK, 0.4));
    rjlip.position.set(ioClusterX - 0.06, ioClusterY + 0.155 - i * 0.085, backFaceZ - 0.04);
    back.add(rjlip);
  }
  // a tower of four USB-A slots below the RJ45s
  for (let i = 0; i < 4; i++) {
    const usb = new THREE.Mesh(new THREE.BoxGeometry(0.085, 0.026, 0.04), bodyMat(0x0c0d10, { roughness: 0.8 }));
    usb.position.set(ioClusterX - 0.06, ioClusterY - 0.04 - i * 0.04, backFaceZ - 0.025);
    back.add(usb);
    const usbInner = new THREE.Mesh(new THREE.BoxGeometry(0.06, 0.01, 0.02), metalMat(BRUSHED_DK, 0.5));
    usbInner.position.set(ioClusterX - 0.06, ioClusterY - 0.04 - i * 0.04, backFaceZ - 0.04);
    back.add(usbInner);
  }
  // a tiny "HP" nameplate stamped on the rear well
  const rearLabelMat = new THREE.MeshStandardMaterial({
    map: nameplateTexture('HP', ''), transparent: true, metalness: 0.3, roughness: 0.6,
  });
  const rearLabel = new THREE.Mesh(new THREE.PlaneGeometry(0.34, 0.085), rearLabelMat);
  rearLabel.position.set(0, 0.32 + bodyH * 0.5, backFaceZ - 0.012);
  rearLabel.rotation.y = Math.PI; // faces -Z
  back.add(rearLabel);

  group.add(back);

  // ============================================================
  // 8) FEET — four rubber feet under the plinth so the tower stands proud of the ground.
  // ============================================================
  for (const fx of [-1, 1]) {
    for (const fz of [-1, 1]) {
      const foot = new THREE.Mesh(new THREE.CylinderGeometry(0.12, 0.14, 0.08, 12), bodyMat(RUBBER, { metalness: 0.1, roughness: 0.85 }));
      foot.position.set(fx * (W / 2 - 0.22), 0.04, fz * (D / 2 - 0.22));
      group.add(foot);
      // a softer rubber tread pad on the bottom + a tiny brushed mount screw on top of each foot
      const tread = new THREE.Mesh(new THREE.CylinderGeometry(0.1, 0.1, 0.02, 12), bodyMat(0x070708, { metalness: 0.05, roughness: 0.95 }));
      tread.position.set(fx * (W / 2 - 0.22), 0.008, fz * (D / 2 - 0.22));
      group.add(tread);
      const footScrew = new THREE.Mesh(new THREE.CylinderGeometry(0.03, 0.03, 0.012, 10), screwMat);
      footScrew.position.set(fx * (W / 2 - 0.22), 0.082, fz * (D / 2 - 0.22));
      group.add(footScrew);
    }
  }

  // ============================================================
  // 9) VILLAGE NOD — a subtle low roof-cap + tiny top vent/chimney so it belongs in a town.
  //    Understated: the chassis is the star. A slim eave brim + a small extruded exhaust vent.
  // ============================================================
  const roof = new THREE.Group();
  // a slim eave brim overhanging the top cap (reads as a roofline without being a literal roof)
  const brim = new THREE.Mesh(new THREE.BoxGeometry(W + 0.12, 0.06, D + 0.12), bodyMat(BRUSHED_DK, { roughness: 0.5 }));
  brim.position.y = topY + 0.27;
  roof.add(brim);
  // a tiny top exhaust vent (the "chimney") — a small chamfered block with fine louvers
  const ventCap = new THREE.Mesh(new THREE.BoxGeometry(W * 0.34, 0.14, D * 0.3), bodyMat(GRAPHITE));
  ventCap.position.set(0, topY + 0.37, -D * 0.18);
  roof.add(ventCap);
  for (let i = 0; i < 4; i++) {
    const louver = new THREE.Mesh(new THREE.BoxGeometry(W * 0.32, 0.012, 0.02), bodyMat(0x101216));
    louver.position.set(0, topY + 0.44, -D * 0.18 - D * 0.1 + i * (D * 0.3 / 4));
    roof.add(louver);
  }
  // a single soft top-vent glow LED peeking out (heat = alive)
  const ventLed = glowMat(0x2a7a8a, 0.9);
  leds.push(ventLed);
  const ventGlow = new THREE.Mesh(new THREE.PlaneGeometry(W * 0.28, D * 0.22), ventLed);
  ventGlow.rotation.x = -Math.PI / 2;
  ventGlow.position.set(0, topY + 0.305, -D * 0.18);
  roof.add(ventGlow);
  group.add(roof);

  // ---- animation hooks for the village animator ----
  group.userData.fans = fans;  // impeller groups; animator does fan.rotation.z += dt*speed
  group.userData.rgb = rgb;    // emissive materials; animator hue-cycles
  group.userData.leds = leds;  // LED materials; animator gently pulses emissiveIntensity

  return group;
}
