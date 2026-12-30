// chassis/hp-z840.js — a cartoony-realism HP Z840 Workstation for The Pack Commons.
//
// THE BIGGEST SWING away from "flat box with a painted front": this is a detailed,
// stylized-PBR (Pixar-ish) model of the ACTUAL machine — real proportions, beveled
// edges, brushed-aluminum + matte-charcoal two-tone, tinted glass, glowing blue Z,
// chunky and charming and slightly exaggerated so it reads as a friendly "village
// building" version of the big-iron workstation.
//
// HARD law (matches the rest of web/): the ONLY import is `three` (bare specifier
// resolved by the importmap in index.html). NO other imports, NO external assets,
// NO fetch/CDN. Everything below is procedural geometry + CanvasTexture.
//
// EXPORTS exactly two symbols:
//   meta  = { kind, label, height }
//   build = (spec) => THREE.Group   sitting on y=0, facing +Z.
//
// The scene provides lights + a PMREM env map; materials are PBR
// (MeshStandardMaterial / MeshPhysicalMaterial) so the metal catches reflections and
// the glass actually transmits. The village animator drives:
//   group.userData.fans = [ fan Group/Mesh, ... ]  (Z-rotation spins each cleanly)
//   group.userData.rgb  = [ emissive Material, ... ] (hue-cycled)
//   group.userData.leds = [ emissive Material, ... ] (gently pulsed)
import * as THREE from 'three';

export const meta = { kind: 'hp-z840', label: 'HP Z840 Workstation', height: 3.4 };

// ---- the real HP Z840 palette (matte charcoal + brushed aluminum two-tone) -------------
const CHARCOAL   = 0x26282c; // matte charcoal chassis body
const CHARCOAL_D = 0x191a1d; // recessed/shadowed charcoal (grille floor, seams)
const ALU        = 0xb8bdc4; // brushed aluminum (handle, side panels, slat accents)
const ALU_D      = 0x80858c; // darker aluminum (under-handle, foot caps)
const HP_BLUE    = 0x2d6cdf; // the signature HP Z blue
const STEEL      = 0x6c7178; // mid steel for small hardware

// A tiny deterministic helper: symmetric jitter in [-amt, amt] from the spec rand().
function jitterFrom(rand) {
  return (amt) => (rand() - 0.5) * 2 * amt;
}

// ---- materials ------------------------------------------------------------------------
// Chassis metal/plastic: smooth-shaded PBR. metalness 0.6–0.9, roughness 0.3–0.6 per brief.
function metalMat(color, metalness, roughness) {
  return new THREE.MeshStandardMaterial({
    color,
    metalness: metalness != null ? metalness : 0.72,
    roughness: roughness != null ? roughness : 0.45,
  });
}
// Tinted tempered-glass side panel: real transmission so the env map shows through it.
function glassMat() {
  return new THREE.MeshPhysicalMaterial({
    color: 0x9fb4c4,
    metalness: 0,
    roughness: 0.08,
    transmission: 0.9,
    transparent: true,
    opacity: 0.35,
    ior: 1.4,
    thickness: 0.4,
    clearcoat: 0.6,
    clearcoatRoughness: 0.15,
    side: THREE.DoubleSide,
  });
}
// Emissive glow (Z badge / LEDs): a real emissive that reads as lit under the env map.
function glowMat(color, intensity) {
  return new THREE.MeshStandardMaterial({
    color,
    emissive: color,
    emissiveIntensity: intensity != null ? intensity : 1.6,
    metalness: 0.1,
    roughness: 0.4,
  });
}

// ---- brushed-aluminum CanvasTexture (high-res) ----------------------------------------
// Fine vertical brush striations + a subtle horizontal sheen band. Used on the side
// panels + handle so the aluminum reads "brushed" instead of plain. 512px per brief.
function makeBrushedTexture() {
  const c = document.createElement('canvas');
  c.width = c.height = 512;
  const x = c.getContext('2d');
  // base aluminum tone
  x.fillStyle = '#b8bdc4';
  x.fillRect(0, 0, 512, 512);
  // a broad vertical sheen gradient (lighter center, darker edges)
  const sheen = x.createLinearGradient(0, 0, 512, 0);
  sheen.addColorStop(0.0, 'rgba(120,126,134,0.55)');
  sheen.addColorStop(0.42, 'rgba(214,219,226,0.0)');
  sheen.addColorStop(0.5, 'rgba(236,240,246,0.35)');
  sheen.addColorStop(0.58, 'rgba(214,219,226,0.0)');
  sheen.addColorStop(1.0, 'rgba(120,126,134,0.55)');
  x.fillStyle = sheen;
  x.fillRect(0, 0, 512, 512);
  // many faint vertical brush lines (deterministic walk, no randomness needed)
  x.lineWidth = 1;
  for (let i = 0; i < 512; i += 1) {
    const v = ((i * 73) % 17) / 17; // repeatable pseudo-stripe
    x.strokeStyle = v > 0.5 ? 'rgba(255,255,255,0.06)' : 'rgba(40,44,49,0.08)';
    x.beginPath();
    x.moveTo(i + 0.5, 0);
    x.lineTo(i + 0.5, 512);
    x.stroke();
  }
  const t = new THREE.CanvasTexture(c);
  t.colorSpace = THREE.SRGBColorSpace;
  t.anisotropy = 4;
  t.needsUpdate = true;
  return t;
}

// ---- perforated-mesh fan-screen CanvasTexture -----------------------------------------
// A black hex/dot mesh on transparent so the spinning fan reads through a real grille.
function makeMeshScreenTexture() {
  const c = document.createElement('canvas');
  c.width = c.height = 512;
  const x = c.getContext('2d');
  x.clearRect(0, 0, 512, 512);
  x.fillStyle = 'rgba(18,20,23,0.92)';
  // punched holes: leave round transparent holes in a dense grid
  const step = 18;
  const r = 6.5;
  // fill solid then knock out holes
  x.fillRect(0, 0, 512, 512);
  x.globalCompositeOperation = 'destination-out';
  for (let yy = step / 2, row = 0; yy < 512; yy += step, row++) {
    const off = (row % 2) * (step / 2); // hex offset
    for (let xx = step / 2 + off; xx < 512; xx += step) {
      x.beginPath();
      x.arc(xx, yy, r, 0, Math.PI * 2);
      x.fill();
    }
  }
  x.globalCompositeOperation = 'source-over';
  const t = new THREE.CanvasTexture(c);
  t.needsUpdate = true;
  return t;
}

// ---- crisp brand-text CanvasTexture --------------------------------------------------
// A small lit nameplate: the "hp" lowercase wordmark in a circle + "Z840 WORKSTATION".
// Drawn white-on-transparent so it can sit emissive on a recessed brushed plate (no asset).
// `w`/`h` give the canvas aspect; default a wide plate. Returns a CanvasTexture.
function makeBrandTexture(label) {
  const c = document.createElement('canvas');
  c.width = 512; c.height = 256;
  const x = c.getContext('2d');
  x.clearRect(0, 0, 512, 256);
  // the round "hp" badge on the left
  x.strokeStyle = '#ffffff';
  x.lineWidth = 10;
  x.beginPath();
  x.arc(110, 128, 78, 0, Math.PI * 2);
  x.stroke();
  x.fillStyle = '#ffffff';
  x.font = 'italic bold 92px Arial, system-ui';
  x.textAlign = 'center';
  x.textBaseline = 'middle';
  x.fillText('hp', 110, 134);
  // the model wordmark on the right, two crisp lines
  x.textAlign = 'left';
  x.font = 'bold 78px Arial, system-ui';
  x.fillText(label || 'Z840', 220, 96);
  x.font = '600 34px Arial, system-ui';
  x.fillStyle = 'rgba(255,255,255,0.82)';
  x.fillText('WORKSTATION', 222, 172);
  const t = new THREE.CanvasTexture(c);
  t.colorSpace = THREE.SRGBColorSpace;
  t.anisotropy = 4;
  t.needsUpdate = true;
  return t;
}

// ---- a chamfered box: stack of scaled boxes so the silhouette is beveled, not a hard
// cube. Returns a Group whose geometry origin is the box center; caller positions it.
// `bevel` is how far in (per axis fraction) the chamfer pulls; `chamferH` its band height.
function chamferedBox(w, h, d, mat, bevel) {
  const g = new THREE.Group();
  const b = bevel != null ? bevel : 0.06;
  // main body (slightly inset so the chamfer caps poke proud, reading as a rounded edge)
  const body = new THREE.Mesh(new THREE.BoxGeometry(w, h, d), mat);
  g.add(body);
  // top + bottom chamfer caps: thin boxes scaled in on x/z, so the top edge looks beveled
  const capH = h * 0.04;
  const top = new THREE.Mesh(new THREE.BoxGeometry(w * (1 - b), capH, d * (1 - b)), mat);
  top.position.y = h / 2 - capH / 2 + capH;
  g.add(top);
  const bot = new THREE.Mesh(new THREE.BoxGeometry(w * (1 - b), capH, d * (1 - b)), mat);
  bot.position.y = -h / 2 + capH / 2 - capH;
  g.add(bot);
  // four vertical edge-rounds: thin tall boxes at the corners, inset, to soften verticals
  const eW = w * b * 0.9;
  const eD = d * b * 0.9;
  [[-1, -1], [1, -1], [-1, 1], [1, 1]].forEach(([sx, sz]) => {
    const edge = new THREE.Mesh(new THREE.BoxGeometry(eW, h * 0.99, eD), mat);
    edge.position.set(sx * (w / 2 - eW / 2 + 0.005), 0, sz * (d / 2 - eD / 2 + 0.005));
    g.add(edge);
  });
  return g;
}

// ---- a tiny screw / rivet head: a low countersunk cylinder + a cross-slot. Faces +axis.
// `axis` is 'x'|'y'|'z' (the surface normal the head pokes out of); returns a Group placed
// at the origin — caller positions it just proud of the panel it studs into.
function screwHead(r, mat, slotMat, axis) {
  const g = new THREE.Group();
  const head = new THREE.Mesh(new THREE.CylinderGeometry(r, r * 0.82, r * 0.7, 12), mat);
  const slotA = new THREE.Mesh(new THREE.BoxGeometry(r * 1.4, r * 0.18, r * 0.4), slotMat);
  const slotB = new THREE.Mesh(new THREE.BoxGeometry(r * 0.4, r * 0.18, r * 1.4), slotMat);
  slotA.position.y = r * 0.32;
  slotB.position.y = r * 0.32;
  g.add(head, slotA, slotB);
  // a CylinderGeometry stands along +Y; tip it so the head faces the requested axis.
  if (axis === 'z') g.rotation.x = Math.PI / 2;
  else if (axis === 'x') g.rotation.z = -Math.PI / 2;
  return g;
}

// Build one HP Z840 Group.  spec = { rand, seed, ... } — rand() ONLY for tiny variation.
export function build(spec) {
  const s = spec || {};
  const rand = typeof s.rand === 'function' ? s.rand : () => 0.5;
  const j = jitterFrom(rand);

  const group = new THREE.Group();
  group.name = 'chassis:hp-z840';

  // shared canvas textures (built once per instance — cheap, no assets)
  const brushed = makeBrushedTexture();
  const screen = makeMeshScreenTexture();
  const brand = makeBrandTexture('Z840');

  // collected animation materials
  const fans = [];
  const rgb = [];
  const leds = [];

  // ---- proportions: TALL and narrow big-iron full tower ------------------------------
  // footprint ~2.4 wide x ~2.7 deep; ~3.4u tall (within 3.0–3.6 tower band).
  const W = 2.42 + j(0.04);
  const D = 2.66 + j(0.04);
  const bodyH = 3.18 + j(0.04);   // the chassis body height (handle + feet add on top/below)
  const footH = 0.16;             // floor clearance from the feet
  const bodyY = footH + bodyH / 2; // body center, lifted by the feet

  // brushed-aluminum side panels (proud, with brushed map); charcoal core between.
  const aluPanelMat = metalMat(ALU, 0.85, 0.34);
  aluPanelMat.map = brushed;
  const aluPanelMatR = metalMat(ALU, 0.85, 0.34);
  aluPanelMatR.map = brushed;
  const charMat = metalMat(CHARCOAL, 0.62, 0.52);
  const charDarkMat = metalMat(CHARCOAL_D, 0.5, 0.6);
  const steelMat = metalMat(STEEL, 0.8, 0.4);
  const aluTrimMat = metalMat(ALU, 0.88, 0.3);
  const aluDarkMat = metalMat(ALU_D, 0.8, 0.42);
  // small-hardware mats: screw heads (mid steel) + their dark cross-slot
  const screwMat = metalMat(STEEL, 0.85, 0.35);
  const slotMat = metalMat(CHARCOAL_D, 0.4, 0.7);
  // an ambient-occlusion-ish darkening: a near-black, non-metal matte used as thin inset
  // meshes laid into recesses (grille floor, port wells) so the recesses read deep.
  const aoMat = new THREE.MeshStandardMaterial({ color: 0x0c0d0f, metalness: 0.05, roughness: 0.95 });
  // dull dark plastic for the rear connector field + cable hints (matte, low metalness)
  const plasticMat = new THREE.MeshStandardMaterial({ color: 0x202225, metalness: 0.2, roughness: 0.75 });
  const connGoldMat = metalMat(0xc9a24b, 0.9, 0.3); // gold-ish jack contacts (audio/PS2 cues)

  // little helper: stud a panel face with screw heads at the given local offsets.
  // `axis` = surface normal; `pts` = [[a, b], ...] in the two in-plane axes; `base` fixes
  // the constant (out-of-plane) coordinate; `r` the head radius. Keeps the studding terse.
  const studPanel = (axis, base, r, pts) => {
    pts.forEach(([a, b]) => {
      const h = screwHead(r, screwMat, slotMat, axis);
      if (axis === 'x') h.position.set(base, a, b);
      else if (axis === 'y') h.position.set(a, base, b);
      else h.position.set(a, b, base);
      group.add(h);
    });
  };

  // ---- main chassis body: a chamfered charcoal core (beveled silhouette) -------------
  const core = chamferedBox(W * 0.84, bodyH, D, charMat, 0.07);
  core.position.y = bodyY;
  group.add(core);

  // ---- brushed-aluminum side panels: a proud beveled slab on each side ----------------
  // The Z840 reads as charcoal core with bright brushed side skins. Left side carries
  // the lockable handle + a tinted glass inspection window; right is solid brushed.
  const panelT = 0.07;            // panel thickness (proud of the core)
  const panelH = bodyH * 0.9;
  const panelD = D * 0.9;
  const panelY = bodyY;
  // RIGHT side (-X): solid brushed slab, chamfered.
  const rightPanel = chamferedBox(panelT, panelH, panelD, aluPanelMatR, 0.5);
  rightPanel.position.set(-W * 0.42 - panelT / 2, panelY, 0);
  group.add(rightPanel);
  // panel seam line down the right side (a recessed charcoal groove)
  const seamR = new THREE.Mesh(new THREE.BoxGeometry(0.015, panelH * 0.96, 0.04), charDarkMat);
  seamR.position.set(-W * 0.42 - panelT - 0.008, panelY, panelD * 0.3);
  group.add(seamR);

  // LEFT side (+X): brushed slab with a recessed tinted-glass inspection window.
  const leftPanel = chamferedBox(panelT, panelH, panelD, aluPanelMat, 0.5);
  leftPanel.position.set(W * 0.42 + panelT / 2, panelY, 0);
  group.add(leftPanel);
  // recessed glass window (real transmission) inset into the left panel
  const glass = new THREE.Mesh(new THREE.BoxGeometry(0.05, panelH * 0.62, panelD * 0.6), glassMat());
  glass.position.set(W * 0.42 + panelT + 0.005, panelY + bodyH * 0.04, -panelD * 0.04);
  group.add(glass);
  // brushed frame around the glass (four thin bars) so it reads as a real window cut
  const fT = 0.05;
  const gW = panelH * 0.62, gD = panelD * 0.6;
  [[0, gW / 2 + fT / 2, gD, fT], [0, -gW / 2 - fT / 2, gD, fT],
   [gD / 2 + fT / 2, 0, fT, gW + fT * 2], [-gD / 2 - fT / 2, 0, fT, gW + fT * 2]]
    .forEach(([dz, dy, fd, fh]) => {
      const bar = new THREE.Mesh(new THREE.BoxGeometry(0.055, fh, fd), aluTrimMat);
      bar.position.set(W * 0.42 + panelT + 0.004, panelY + bodyH * 0.04 + dy, -panelD * 0.04 + dz);
      group.add(bar);
    });

  // ---- the LOCKABLE side handle (a charming exaggerated cue): a recessed pull on the
  // left panel with a small lock barrel. Real geometry, brushed metal.
  const sideHandleGroup = new THREE.Group();
  const recess = new THREE.Mesh(new THREE.BoxGeometry(0.06, 0.5, 0.34), charDarkMat);
  recess.position.set(W * 0.42 + panelT - 0.02, panelY + bodyH * 0.06, panelD * 0.3);
  sideHandleGroup.add(recess);
  const pull = new THREE.Mesh(new THREE.TorusGeometry(0.14, 0.028, 10, 18, Math.PI), aluDarkMat);
  pull.rotation.y = Math.PI / 2;
  pull.position.set(W * 0.42 + panelT + 0.02, panelY + bodyH * 0.06, panelD * 0.3);
  sideHandleGroup.add(pull);
  // lock barrel (a tiny steel cylinder with a slot)
  const lock = new THREE.Mesh(new THREE.CylinderGeometry(0.035, 0.035, 0.05, 12), steelMat);
  lock.rotation.z = Math.PI / 2;
  lock.position.set(W * 0.42 + panelT + 0.02, panelY - bodyH * 0.06, panelD * 0.3);
  sideHandleGroup.add(lock);
  const lockSlot = new THREE.Mesh(new THREE.BoxGeometry(0.052, 0.006, 0.022), charDarkMat);
  lockSlot.position.set(W * 0.42 + panelT + 0.04, panelY - bodyH * 0.06, panelD * 0.3);
  sideHandleGroup.add(lockSlot);
  group.add(sideHandleGroup);

  // ---- HERO #1: the integrated TOP CARRY-HANDLE bar (real aluminum, high metalness) ---
  // Two upright posts rising from the chassis top + a thick horizontal grab-bar across,
  // running front-to-back (the Z840's handle is a long bar you lift the tower by).
  const handleMat = metalMat(ALU, 0.9, 0.28); // hero metal: high metalness, low roughness
  handleMat.map = brushed;
  const topY = footH + bodyH;             // chassis crown
  const barR = 0.075;
  const postH = 0.34;
  const handleSpan = D * 0.74;            // along Z (front-back)
  const handleX = 0; // centered across width
  // the long grab bar (a capsule: cylinder + rounded end caps), oriented along Z
  const bar = new THREE.Mesh(new THREE.CylinderGeometry(barR, barR, handleSpan, 18), handleMat);
  bar.rotation.x = Math.PI / 2; // lay it along Z
  bar.position.set(handleX, topY + postH + barR, 0);
  group.add(bar);
  [-1, 1].forEach((sz) => {
    const cap = new THREE.Mesh(new THREE.SphereGeometry(barR, 16, 12), handleMat);
    cap.position.set(handleX, topY + postH + barR, sz * handleSpan / 2);
    group.add(cap);
    // upright post under each end of the bar
    const post = new THREE.Mesh(new THREE.CylinderGeometry(barR * 0.85, barR * 1.05, postH, 14), handleMat);
    post.position.set(handleX, topY + postH / 2, sz * handleSpan / 2);
    group.add(post);
    // a chunky bolt-collar where the post meets the crown (industrial detail)
    const collar = new THREE.Mesh(new THREE.CylinderGeometry(barR * 1.3, barR * 1.3, 0.06, 14), aluDarkMat);
    collar.position.set(handleX, topY + 0.03, sz * handleSpan / 2);
    group.add(collar);
  });

  // ---- roof cap + a tiny top vent "chimney": the understated VILLAGE nod -------------
  // A subtle low charcoal roof-cap with a chamfered eave, plus a tiny brushed top-vent
  // grate that reads as a little chimney/cowl on a town building. Chassis stays the star.
  const roofCap = chamferedBox(W * 0.7, 0.12, D * 0.8, charMat, 0.3);
  roofCap.position.y = topY + 0.06;
  group.add(roofCap);
  // a thin bright eave lip just under the roof cap (catches the env-map light)
  const eave = new THREE.Mesh(new THREE.BoxGeometry(W * 0.78, 0.03, D * 0.86), aluDarkMat);
  eave.position.set(0, topY - 0.005, 0);
  group.add(eave);
  // the tiny top-vent "chimney": a small brushed cowl with slats, set toward the back
  const cowl = chamferedBox(0.42, 0.2, 0.34, aluTrimMat, 0.25);
  cowl.position.set(-W * 0.12, topY + 0.18, -D * 0.22);
  group.add(cowl);
  for (let i = 0; i < 4; i++) {
    const slat = new THREE.Mesh(new THREE.BoxGeometry(0.4, 0.012, 0.03), charDarkMat);
    slat.position.set(-W * 0.12, topY + 0.12 + i * 0.045, -D * 0.22 - 0.1);
    group.add(slat);
  }

  // ---- HERO #2: the floor-to-ceiling SLOTTED FRONT GRILLE (real recessed slots) ------
  // The Z840 front is a tall stack of recessed vertical/horizontal vent slots. We build
  // a recessed charcoal grille bay, then REAL slat geometry leaving open recessed slots
  // between them — not a decal. A fan disc sits behind the grille so you see it spin.
  const frontZ = D / 2;
  const grilleW = W * 0.78;
  const grilleH = bodyH * 0.82;
  const grilleY = bodyY - bodyH * 0.02;
  // recessed bay (dark floor the slots sit in)
  const bay = new THREE.Mesh(new THREE.BoxGeometry(grilleW, grilleH, 0.12), charDarkMat);
  bay.position.set(0, grilleY, frontZ - 0.04);
  group.add(bay);
  // AO-ish darkening: a thin near-black matte plate behind the slats so the open slots
  // read as deep recesses (light falls off into a dark floor, not flat charcoal).
  const bayAO = new THREE.Mesh(new THREE.BoxGeometry(grilleW * 0.99, grilleH * 0.99, 0.01), aoMat);
  bayAO.position.set(0, grilleY, frontZ - 0.095);
  group.add(bayAO);
  // a brushed surround frame around the whole grille (reads as a milled bezel)
  const surroundT = 0.07;
  [[0, grilleH / 2 + surroundT / 2, grilleW + surroundT * 2, surroundT],
   [0, -grilleH / 2 - surroundT / 2, grilleW + surroundT * 2, surroundT],
   [grilleW / 2 + surroundT / 2, 0, surroundT, grilleH],
   [-grilleW / 2 - surroundT / 2, 0, surroundT, grilleH]]
    .forEach(([dx, dy, fw, fh]) => {
      const f = new THREE.Mesh(new THREE.BoxGeometry(fw, fh, 0.1), aluTrimMat);
      f.position.set(dx, grilleY + dy, frontZ + 0.0);
      group.add(f);
    });
  // REAL horizontal slats across the grille leaving recessed open slots between them.
  // The slats are proud charcoal; the gaps reveal the dark bay (so the slots are real
  // recesses, not paint). Slightly exaggerated count for a chunky industrial read.
  const SLATS = 18;
  const slatPitch = grilleH / SLATS;
  for (let i = 0; i < SLATS; i++) {
    const sy = grilleY - grilleH / 2 + slatPitch * (i + 0.5);
    const slat = new THREE.Mesh(new THREE.BoxGeometry(grilleW * 0.96, slatPitch * 0.52, 0.06), charMat);
    slat.position.set(0, sy, frontZ + 0.02);
    // very slight downward tilt on each slat so the slots read as angled louvers
    slat.rotation.x = -0.12;
    group.add(slat);
  }
  // a couple of vertical divider ribs to break the grille into bays (Z840 has them)
  [-1, 0, 1].forEach((k) => {
    const rib = new THREE.Mesh(new THREE.BoxGeometry(0.05, grilleH * 0.98, 0.08), charMat);
    rib.position.set(k * grilleW * 0.3, grilleY, frontZ + 0.03);
    group.add(rib);
  });

  // ---- intake fans behind the grille (real spinning geometry, perforated screen) -----
  // Two stacked fans behind the slotted grille — you glimpse them turning through the
  // slots. Each fan is its own Group centered on its axle so a Z-rotation spins cleanly.
  const fanR = grilleW * 0.32;
  [grilleY + grilleH * 0.24, grilleY - grilleH * 0.24].forEach((fy, fi) => {
    const fan = new THREE.Group();
    fan.position.set((fi === 0 ? -1 : 1) * grilleW * 0.18, fy, frontZ - 0.12);
    // hub
    const hub = new THREE.Mesh(new THREE.CylinderGeometry(fanR * 0.22, fanR * 0.22, 0.06, 16), steelMat);
    hub.rotation.x = Math.PI / 2;
    fan.add(hub);
    // 7 blades radiating from the hub (thin tilted boxes)
    const bladeMat = metalMat(0x3a3d42, 0.5, 0.6);
    for (let b = 0; b < 7; b++) {
      const blade = new THREE.Mesh(new THREE.BoxGeometry(fanR * 0.86, fanR * 0.34, 0.018), bladeMat);
      const ang = (b / 7) * Math.PI * 2;
      blade.position.set(Math.cos(ang) * fanR * 0.5, Math.sin(ang) * fanR * 0.5, 0);
      blade.rotation.z = ang + 0.5; // pitch the blade
      fan.add(blade);
    }
    // a faint blue glow ring on the fan rim (RGB-hue-cycled accent)
    const ringMat = glowMat(HP_BLUE, 0.9);
    const ring = new THREE.Mesh(new THREE.TorusGeometry(fanR * 0.92, 0.03, 8, 28), ringMat);
    fan.add(ring);
    rgb.push(ringMat);
    group.add(fan);
    fans.push(fan);
    // a perforated mesh screen IN FRONT of the fan (real grille texture, alpha holes)
    const screenMat = new THREE.MeshStandardMaterial({
      color: 0x141619, map: screen, alphaMap: screen, transparent: true,
      metalness: 0.4, roughness: 0.6,
    });
    const fanScreen = new THREE.Mesh(new THREE.CircleGeometry(fanR * 0.98, 28), screenMat);
    fanScreen.position.set((fi === 0 ? -1 : 1) * grilleW * 0.18, fy, frontZ + 0.035);
    group.add(fanScreen);
  });

  // ---- HERO #3: the blue Z badge near the top-front (emissive blue, real geometry) ---
  // The Z840's iconic blue "Z" sits high on the front. Built as REAL extruded geometry
  // (a Shape -> ExtrudeGeometry of the letter Z) in glowing emissive HP-blue, on a
  // recessed brushed plate so it reads as a milled, lit badge — the hero of the front.
  const badgePlate = new THREE.Mesh(new THREE.BoxGeometry(0.62, 0.62, 0.05), aluTrimMat);
  const badgeY = bodyY + bodyH * 0.36;
  badgePlate.position.set(0, badgeY, frontZ + 0.07);
  group.add(badgePlate);
  // dark recess inside the plate
  const badgeRecess = new THREE.Mesh(new THREE.BoxGeometry(0.5, 0.5, 0.04), charDarkMat);
  badgeRecess.position.set(0, badgeY, frontZ + 0.085);
  group.add(badgeRecess);
  // the extruded "Z" glyph
  const zShape = new THREE.Shape();
  const zw = 0.34, zh = 0.36, bar0 = 0.085; // glyph width/height + stroke thickness
  // outline of a blocky Z (top bar, diagonal, bottom bar) drawn CCW
  zShape.moveTo(-zw / 2, zh / 2);
  zShape.lineTo(zw / 2, zh / 2);
  zShape.lineTo(zw / 2, zh / 2 - bar0);
  zShape.lineTo(-zw / 2 + bar0 * 1.4, -zh / 2 + bar0);
  zShape.lineTo(zw / 2, -zh / 2 + bar0);
  zShape.lineTo(zw / 2, -zh / 2);
  zShape.lineTo(-zw / 2, -zh / 2);
  zShape.lineTo(-zw / 2, -zh / 2 + bar0);
  zShape.lineTo(zw / 2 - bar0 * 1.4, zh / 2 - bar0);
  zShape.lineTo(-zw / 2, zh / 2 - bar0);
  zShape.closePath();
  const zGeo = new THREE.ExtrudeGeometry(zShape, { depth: 0.05, bevelEnabled: true, bevelThickness: 0.012, bevelSize: 0.012, bevelSegments: 2 });
  zGeo.center();
  const zBlueMat = glowMat(HP_BLUE, 2.2); // the hero glow
  const zMesh = new THREE.Mesh(zGeo, zBlueMat);
  zMesh.position.set(0, badgeY, frontZ + 0.12);
  group.add(zMesh);
  rgb.push(zBlueMat); // the Z is the lead hue-cycled emissive
  // four corner screws milling the Z badge plate into the chassis (industrial detail)
  studPanel('z', frontZ + 0.085, 0.022, [
    [-0.26, badgeY + 0.26], [0.26, badgeY + 0.26],
    [-0.26, badgeY - 0.26], [0.26, badgeY - 0.26],
  ]);
  // a crisp "hp / Z840 WORKSTATION" nameplate below the Z: a recessed brushed plate with a
  // CanvasTexture wordmark, faintly self-lit so the brand reads cleanly (no external asset).
  const plateW = 0.74, plateH = 0.24;
  const namePlate = new THREE.Mesh(new THREE.BoxGeometry(plateW, plateH, 0.03), aluDarkMat);
  namePlate.position.set(0, badgeY - 0.46, frontZ + 0.065);
  group.add(namePlate);
  const brandMat = new THREE.MeshStandardMaterial({
    color: 0xe8edf2, map: brand, transparent: true,
    emissive: 0xc7d2dc, emissiveMap: brand, emissiveIntensity: 0.35,
    metalness: 0.2, roughness: 0.5,
  });
  const brandMesh = new THREE.Mesh(new THREE.PlaneGeometry(plateW * 0.92, plateH * 0.78), brandMat);
  brandMesh.position.set(0, badgeY - 0.46, frontZ + 0.082);
  group.add(brandMesh);

  // ---- front I/O strip: a recessed row of ports + LEDs near the top-front ------------
  const ioY = bodyY + bodyH * 0.2;
  const ioStrip = new THREE.Mesh(new THREE.BoxGeometry(W * 0.5, 0.16, 0.06), charDarkMat);
  ioStrip.position.set(0, ioY, frontZ + 0.05);
  group.add(ioStrip);
  // AO floor inside the I/O well so the recessed ports read deep
  const ioAO = new THREE.Mesh(new THREE.BoxGeometry(W * 0.48, 0.14, 0.01), aoMat);
  ioAO.position.set(0, ioY, frontZ + 0.03);
  group.add(ioAO);
  // USB ports: a real blue (USB3) jack tongue inside each dark slot for a crisp port read
  for (let p = 0; p < 4; p++) {
    const px = -W * 0.16 + p * 0.085;
    const usb = new THREE.Mesh(new THREE.BoxGeometry(0.07, 0.035, 0.04), steelMat);
    usb.position.set(px, ioY + 0.02, frontZ + 0.075);
    group.add(usb);
    const tongue = new THREE.Mesh(new THREE.BoxGeometry(0.05, 0.012, 0.03), metalMat(HP_BLUE, 0.3, 0.5));
    tongue.position.set(px, ioY + 0.018, frontZ + 0.082);
    group.add(tongue);
  }
  // power button: a chunky round button with a glowing ring (a pulsed LED)
  const pwrRing = new THREE.Mesh(new THREE.TorusGeometry(0.06, 0.014, 10, 20), aluTrimMat);
  pwrRing.position.set(W * 0.18, ioY + 0.01, frontZ + 0.08);
  group.add(pwrRing);
  const pwrLedMat = glowMat(0xffffff, 1.4);
  const pwrLed = new THREE.Mesh(new THREE.CircleGeometry(0.045, 18), pwrLedMat);
  pwrLed.position.set(W * 0.18, ioY + 0.01, frontZ + 0.088);
  group.add(pwrLed);
  leds.push(pwrLedMat);
  // two tiny activity LEDs beside the I/O strip (disk/network)
  [[0x33ff88, -W * 0.04], [HP_BLUE, W * 0.02]].forEach(([col, dx]) => {
    const ledMat = glowMat(col, 1.3);
    const led = new THREE.Mesh(new THREE.SphereGeometry(0.022, 10, 8), ledMat);
    led.position.set(dx, ioY - 0.05, frontZ + 0.08);
    group.add(led);
    leds.push(ledMat);
  });

  // ---- side vents on the right panel (real recessed slots) ----------------------------
  // A column of horizontal vent slots cut into the right brushed panel, near the back.
  const ventBay = new THREE.Mesh(new THREE.BoxGeometry(0.04, bodyH * 0.5, D * 0.34), charDarkMat);
  ventBay.position.set(-W * 0.42 - panelT - 0.005, bodyY, -D * 0.22);
  group.add(ventBay);
  // AO behind the vent slots so they read as deep cuts in the brushed skin
  const ventAO = new THREE.Mesh(new THREE.BoxGeometry(0.008, bodyH * 0.49, D * 0.33), aoMat);
  ventAO.position.set(-W * 0.42 - panelT + 0.012, bodyY, -D * 0.22);
  group.add(ventAO);
  for (let v = 0; v < 9; v++) {
    const vent = new THREE.Mesh(new THREE.BoxGeometry(0.05, 0.03, D * 0.3), charMat);
    vent.position.set(-W * 0.42 - panelT - 0.02, bodyY - bodyH * 0.2 + v * (bodyH * 0.5 / 9), -D * 0.22);
    group.add(vent);
  }

  // ---- SIDE-PANEL LOVE: thumb-screws + a tooling seam on both brushed skins -----------
  // The Z840 side skins are tool-less panels held by a long captive thumb-screw at the rear
  // and a hairline tooling seam near the front. Stud both panels (heads face ±X outward).
  const sideScrewZ = -panelD * 0.42; // rear edge of each panel
  [[1, W * 0.42 + panelT + 0.01], [-1, -W * 0.42 - panelT - 0.01]].forEach(([sgn, sx]) => {
    [bodyY + panelH * 0.42, bodyY, bodyY - panelH * 0.42].forEach((syy) => {
      const h = screwHead(0.03, screwMat, slotMat, 'x');
      h.position.set(sx, syy, sideScrewZ);
      if (sgn < 0) h.rotation.z = Math.PI / 2; // face -X
      group.add(h);
    });
    // a hairline tooling seam down the front quarter of the panel (recessed groove)
    const sSeam = new THREE.Mesh(new THREE.BoxGeometry(0.012, panelH * 0.94, 0.02), charDarkMat);
    sSeam.position.set(sx, panelY, panelD * 0.34);
    group.add(sSeam);
  });

  // ---- THE BACK: rear I/O field + PSU exhaust + PCIe slot covers + power inlet ---------
  // Currently the back was bare; give it the full big-iron rear. z = -frontZ is the back
  // face. Everything pokes OUT in -Z (away from the viewer), studded + recessed + cabled.
  const backZ = -frontZ;
  // a recessed charcoal rear panel the whole field is milled into
  const backPanel = new THREE.Mesh(new THREE.BoxGeometry(W * 0.86, bodyH * 0.94, 0.06), charMat);
  backPanel.position.set(0, bodyY, backZ - 0.03);
  group.add(backPanel);
  // corner screws milling the rear panel to the chassis
  studPanel('z', backZ - 0.06, 0.026, [
    [-W * 0.39, bodyY + bodyH * 0.44], [W * 0.39, bodyY + bodyH * 0.44],
    [-W * 0.39, bodyY - bodyH * 0.44], [W * 0.39, bodyY - bodyH * 0.44],
  ]);

  // top-back: the motherboard rear-I/O shield — a dark recessed well full of real ports.
  const shieldW = W * 0.5, shieldH = 0.42;
  const shieldY = bodyY + bodyH * 0.3;
  const shieldX = -W * 0.16;
  const shieldWell = new THREE.Mesh(new THREE.BoxGeometry(shieldW, shieldH, 0.05), charDarkMat);
  shieldWell.position.set(shieldX, shieldY, backZ - 0.05);
  group.add(shieldWell);
  const shieldAO = new THREE.Mesh(new THREE.BoxGeometry(shieldW * 0.96, shieldH * 0.92, 0.01), aoMat);
  shieldAO.position.set(shieldX, shieldY, backZ - 0.075);
  group.add(shieldAO);
  // a brushed bezel framing the I/O shield (milled look)
  [[0, shieldH / 2 + 0.025, shieldW + 0.05, 0.05], [0, -shieldH / 2 - 0.025, shieldW + 0.05, 0.05],
   [shieldW / 2 + 0.025, 0, 0.05, shieldH], [-shieldW / 2 - 0.025, 0, 0.05, shieldH]]
    .forEach(([dx, dy, fw, fh]) => {
      const f = new THREE.Mesh(new THREE.BoxGeometry(fw, fh, 0.04), aluTrimMat);
      f.position.set(shieldX + dx, shieldY + dy, backZ - 0.03);
      group.add(f);
    });
  // a stacked double USB block (two dark slots + blue USB3 tongues)
  for (let r = 0; r < 2; r++) for (let p = 0; p < 2; p++) {
    const ux = shieldX - shieldW * 0.32 + p * 0.085;
    const uy = shieldY + 0.1 - r * 0.075;
    const u = new THREE.Mesh(new THREE.BoxGeometry(0.07, 0.032, 0.03), plasticMat);
    u.position.set(ux, uy, backZ - 0.085);
    group.add(u);
    const tg = new THREE.Mesh(new THREE.BoxGeometry(0.05, 0.011, 0.02), metalMat(HP_BLUE, 0.3, 0.5));
    tg.position.set(ux, uy - 0.005, backZ - 0.092);
    group.add(tg);
  }
  // two stacked RJ45 network jacks (trapezoid-ish dark sockets + a tiny green link LED)
  for (let r = 0; r < 2; r++) {
    const ny = shieldY + 0.1 - r * 0.085;
    const rj = new THREE.Mesh(new THREE.BoxGeometry(0.07, 0.06, 0.04), plasticMat);
    rj.position.set(shieldX - shieldW * 0.06, ny, backZ - 0.085);
    group.add(rj);
    const linkMat = glowMat(0x33ff88, 1.0);
    const link = new THREE.Mesh(new THREE.BoxGeometry(0.012, 0.012, 0.01), linkMat);
    link.position.set(shieldX - shieldW * 0.06 - 0.022, ny - 0.022, backZ - 0.105);
    group.add(link);
    leds.push(linkMat);
  }
  // a DisplayPort + HDMI pair (distinct silhouettes) toward the shield's right
  const dp = new THREE.Mesh(new THREE.BoxGeometry(0.085, 0.03, 0.035), plasticMat);
  dp.position.set(shieldX + shieldW * 0.22, shieldY + 0.08, backZ - 0.085);
  group.add(dp);
  const hdmi = new THREE.Mesh(new THREE.BoxGeometry(0.095, 0.034, 0.035), plasticMat);
  hdmi.position.set(shieldX + shieldW * 0.22, shieldY - 0.0, backZ - 0.085);
  group.add(hdmi);
  // three round audio jacks (green/blue/pink cue) low in the shield
  [[0x33aa55, -0.06], [HP_BLUE, 0], [0xdf6c9f, 0.06]].forEach(([col, dx]) => {
    const ring = new THREE.Mesh(new THREE.CylinderGeometry(0.018, 0.018, 0.03, 12), metalMat(col, 0.4, 0.5));
    ring.rotation.x = Math.PI / 2;
    ring.position.set(shieldX + dx, shieldY - shieldH * 0.34, backZ - 0.085);
    group.add(ring);
    const hole = new THREE.Mesh(new THREE.CylinderGeometry(0.008, 0.008, 0.04, 8), connGoldMat);
    hole.rotation.x = Math.PI / 2;
    hole.position.set(shieldX + dx, shieldY - shieldH * 0.34, backZ - 0.09);
    group.add(hole);
  });

  // mid-back: the PCIe expansion-slot stack — a column of brushed slot covers, each held
  // by a real thumb-screw, with thin dark gaps (the airflow vents in unused covers).
  const slotX = W * 0.24;
  const slotTop = bodyY + bodyH * 0.16;
  for (let i = 0; i < 7; i++) {
    const cy = slotTop - i * 0.13;
    const cover = new THREE.Mesh(new THREE.BoxGeometry(0.12, 0.115, 0.04), aluDarkMat);
    cover.position.set(slotX, cy, backZ - 0.04);
    group.add(cover);
    // a row of tiny vent perforations stamped into each cover (dark dots)
    for (let h2 = 0; h2 < 3; h2++) {
      const perf = new THREE.Mesh(new THREE.BoxGeometry(0.06, 0.012, 0.01), charDarkMat);
      perf.position.set(slotX, cy + 0.03 - h2 * 0.03, backZ - 0.06);
      group.add(perf);
    }
    // captive thumb-screw at the top of each cover
    const ts = screwHead(0.02, screwMat, slotMat, 'z');
    ts.position.set(slotX, cy + 0.045, backZ - 0.07);
    group.add(ts);
  }

  // bottom-back: the PSU — a big exhaust grille (honeycomb screen) + the AC power inlet.
  const psuW = W * 0.34, psuH = 0.5;
  const psuY = bodyY - bodyH * 0.3;
  const psuX = -W * 0.18;
  const psuBay = new THREE.Mesh(new THREE.BoxGeometry(psuW, psuH, 0.05), charDarkMat);
  psuBay.position.set(psuX, psuY, backZ - 0.04);
  group.add(psuBay);
  // perforated honeycomb fan-screen reusing the mesh texture (real grille, alpha holes)
  const psuScreenMat = new THREE.MeshStandardMaterial({
    color: 0x141619, map: screen, alphaMap: screen, transparent: true, metalness: 0.4, roughness: 0.6,
  });
  const psuScreen = new THREE.Mesh(new THREE.CircleGeometry(psuW * 0.42, 24), psuScreenMat);
  psuScreen.rotation.y = Math.PI; // face -Z
  psuScreen.position.set(psuX, psuY + 0.05, backZ - 0.065);
  group.add(psuScreen);
  // the AC power inlet (C14-style): a black trapezoid socket with three pin holes
  const inlet = new THREE.Mesh(new THREE.BoxGeometry(0.11, 0.085, 0.05), plasticMat);
  inlet.position.set(psuX, psuY - psuH * 0.34, backZ - 0.07);
  group.add(inlet);
  for (let pin = 0; pin < 3; pin++) {
    const ph = new THREE.Mesh(new THREE.BoxGeometry(0.012, 0.022, 0.02), aoMat);
    ph.position.set(psuX - 0.03 + pin * 0.03, psuY - psuH * 0.34 + (pin === 1 ? 0.018 : -0.01), backZ - 0.09);
    group.add(ph);
  }
  // a power-cable hint: a thick matte cable drooping out of the inlet to the floor + a plug
  const cableMat = new THREE.MeshStandardMaterial({ color: 0x111214, metalness: 0.1, roughness: 0.9 });
  const cableSeg1 = new THREE.Mesh(new THREE.CylinderGeometry(0.03, 0.03, 0.32, 8), cableMat);
  cableSeg1.position.set(psuX, psuY - psuH * 0.34 - 0.16, backZ - 0.12);
  group.add(cableSeg1);
  const cableSeg2 = new THREE.Mesh(new THREE.CylinderGeometry(0.03, 0.032, 0.42, 8), cableMat);
  cableSeg2.rotation.x = -0.5;
  cableSeg2.position.set(psuX, psuY - psuH * 0.34 - 0.4, backZ - 0.26);
  group.add(cableSeg2);
  // a small molded plug shell where the cable meets the inlet
  const plugShell = new THREE.Mesh(new THREE.BoxGeometry(0.1, 0.07, 0.06), plasticMat);
  plugShell.position.set(psuX, psuY - psuH * 0.34 - 0.02, backZ - 0.1);
  group.add(plugShell);

  // ---- panel seams across the front (real recessed grooves between body sections) ----
  // Each seam now carries a row of tiny rivet/screw dots so the body reads as assembled
  // sheet-metal sections rather than one extrusion.
  [bodyY + bodyH * 0.44, bodyY - bodyH * 0.44].forEach((sy) => {
    const seam = new THREE.Mesh(new THREE.BoxGeometry(W * 0.8, 0.02, 0.02), charDarkMat);
    seam.position.set(0, sy, frontZ + 0.02);
    group.add(seam);
    studPanel('z', frontZ + 0.03, 0.014, [
      [-W * 0.34, sy], [-W * 0.12, sy], [W * 0.12, sy], [W * 0.34, sy],
    ]);
  });

  // ---- feet / stand: four chunky beveled feet so the tower stands proud of the ground -
  const footW = 0.34, footD = 0.34;
  [[-1, -1], [1, -1], [-1, 1], [1, 1]].forEach(([sx, sz]) => {
    const footPad = chamferedBox(footW, footH, footD, aluDarkMat, 0.4);
    footPad.position.set(sx * (W * 0.38), footH / 2, sz * (D * 0.36));
    group.add(footPad);
    // a soft rubber sole under each foot (matte dark)
    const sole = new THREE.Mesh(new THREE.CylinderGeometry(footW * 0.3, footW * 0.34, 0.03, 12),
      new THREE.MeshStandardMaterial({ color: 0x0d0e10, metalness: 0.1, roughness: 0.9 }));
    sole.position.set(sx * (W * 0.38), 0.015, sz * (D * 0.36));
    group.add(sole);
  });
  // a low aluminum cross-rail tying the front feet (a little "stand" / village plinth)
  const rail = new THREE.Mesh(new THREE.BoxGeometry(W * 0.86, 0.05, 0.08), aluDarkMat);
  rail.position.set(0, footH * 0.4, D * 0.36);
  group.add(rail);

  // ---- animation contract for the village animator ----------------------------------
  group.userData.fans = fans; // each fan Group spins on its local Z axis
  group.userData.rgb = rgb;   // emissive materials hue-cycled (fan rings + the blue Z)
  group.userData.leds = leds; // LED materials gently pulsed
  // base hues so the animator can return-to-blue tastefully if it wants (optional).
  rgb.forEach((m) => { m.userData.baseHex = m.emissive.getHex(); });
  leds.forEach((m) => { m.userData.baseHex = m.emissive.getHex(); });

  return group;
}
