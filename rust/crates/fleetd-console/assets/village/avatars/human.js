// avatars/human.js — the DEFAULT Pack Commons resident: a charming low-poly person.
// operator's steer: agents are people first (dogs/creatures are an opt-in choice). So the
// default figure is humanlike, and a deterministic seed varies skin/hair/build/hat so a
// crowd at a door reads as individuals, never clones.
//
// Conventions (match house.js/residents.js): only `three` (importmap), pure primitives,
// MeshLambertMaterial flatShading, no assets/network. Built ~0.55u tall, feet at y=0,
// facing +Z. Animation is driven by the shared animator via userData.parts + phases.
import * as THREE from 'three';

export const meta = { kind: 'human', label: 'Human', height: 0.55 };

// Tasteful spreads so variety stays warm and in-palette. Skin is its own range; the
// agent's chosen tint (spec.coat) clothes the torso; hair gets a small palette.
const SKIN = [0xf1c9a5, 0xe6b48c, 0xc98e63, 0xa96a43, 0x8a522f, 0x6d3f24, 0xf3d3b3];
const HAIR = [0x2b1d12, 0x4a2f1a, 0x6e4423, 0x8a5a2b, 0x3a3a3a, 0x111111, 0xb9874a, 0xd9d2c4];
const HAT  = [0xb5532f, 0x4a6b8a, 0x5a7a4a, 0x8c4a32, 0x2b2b33, 0xd98e4a];

function lam(color) { return new THREE.MeshLambertMaterial({ color, flatShading: true }); }
function pick(arr, rand) { return arr[Math.floor(rand() * arr.length) % arr.length]; }
function darken(hex, f) {
  const r = ((hex >> 16) & 0xff) * f, g = ((hex >> 8) & 0xff) * f, b = (hex & 0xff) * f;
  return (Math.round(r) << 16) | (Math.round(g) << 8) | Math.round(b);
}

export function build(spec) {
  const s = spec || {};
  const rand = s.rand || Math.random; // residents.js always passes a deterministic rand
  const coat = s.coat != null ? s.coat : 0x9c948a;   // agent tint -> clothing
  const nose = s.nose != null ? s.nose : 0x2a211b;

  const skin = lam(pick(SKIN, rand));
  const hairColor = pick(HAIR, rand);
  const shirt = lam(coat);
  const pants = lam(darken(coat, 0.62));
  const dark = lam(nose);

  const g = new THREE.Group();
  g.name = 'avatar:human';

  // Per-figure build: a little taller/shorter, a little broader/slimmer.
  const tall = 0.92 + rand() * 0.18;     // overall height multiplier
  const broad = 0.9 + rand() * 0.28;     // shoulder/torso width multiplier

  // Legs: two faceted columns from the ground to the hip.
  const hipY = 0.20 * tall;
  const legGeo = new THREE.CylinderGeometry(0.035, 0.03, hipY, 5);
  [-1, 1].forEach((sx) => {
    const leg = new THREE.Mesh(legGeo, pants);
    leg.position.set(sx * 0.055, hipY / 2, 0);
    g.add(leg);
  });

  // Torso: a gently tapered, faceted block (shoulders wider than waist).
  const torsoH = 0.20 * tall;
  const torsoY = hipY + torsoH / 2;
  const torso = new THREE.Mesh(
    new THREE.CylinderGeometry(0.105 * broad, 0.085 * broad, torsoH, 6),
    shirt,
  );
  torso.position.y = torsoY;
  g.add(torso);

  // Head + short neck.
  const neckY = hipY + torsoH;
  const neck = new THREE.Mesh(new THREE.CylinderGeometry(0.035, 0.04, 0.04, 5), skin);
  neck.position.y = neckY + 0.02;
  g.add(neck);
  const head = new THREE.Group();
  head.position.y = neckY + 0.04 + 0.075;
  const skull = new THREE.Mesh(new THREE.IcosahedronGeometry(0.078, 0), skin);
  head.add(skull);
  // Eyes look out the +Z face so the figure faces whoever's at the door.
  [-1, 1].forEach((sx) => {
    const eye = new THREE.Mesh(new THREE.IcosahedronGeometry(0.013, 0), dark);
    eye.position.set(sx * 0.028, 0.01, 0.066);
    head.add(eye);
  });
  // a tiny nose so the face has a front
  const snout = new THREE.Mesh(new THREE.IcosahedronGeometry(0.012, 0), skin);
  snout.position.set(0, -0.005, 0.076);
  head.add(snout);

  // Hair: most figures have some; style varies (cap of hair, sometimes a topknot).
  if (rand() < 0.82) {
    const hairMat = lam(hairColor);
    const cap = new THREE.Mesh(new THREE.IcosahedronGeometry(0.083, 0), hairMat);
    cap.scale.set(1.02, 0.74, 1.02);
    cap.position.set(0, 0.03, -0.012); // sits on top + back of the skull
    head.add(cap);
    if (rand() < 0.3) {
      const bun = new THREE.Mesh(new THREE.IcosahedronGeometry(0.034, 0), hairMat);
      bun.position.set(0, 0.085, -0.03);
      head.add(bun);
    }
  }
  // Hat: a minority wear one (cone or short cylinder), in a hat tint.
  if (rand() < 0.28) {
    const hatMat = lam(pick(HAT, rand));
    const brim = new THREE.Mesh(new THREE.CylinderGeometry(0.105, 0.105, 0.012, 8), hatMat);
    brim.position.set(0, 0.066, 0);
    head.add(brim);
    const crown = new THREE.Mesh(new THREE.ConeGeometry(0.072, 0.085, 7), hatMat);
    crown.position.set(0, 0.108, 0);
    head.add(crown);
  }
  g.add(head);

  // Arms: shoulder pivot Groups so a rotation.x reads as a natural swing. Arms hang
  // down from the pivot, slightly out to the sides.
  const shoulderY = hipY + torsoH - 0.02;
  const armLen = 0.17 * tall;
  const arms = [];
  [-1, 1].forEach((sx) => {
    const pivot = new THREE.Group();
    pivot.position.set(sx * 0.115 * broad, shoulderY, 0);
    const arm = new THREE.Mesh(new THREE.CylinderGeometry(0.026, 0.022, armLen, 5), shirt);
    arm.position.y = -armLen / 2;
    pivot.add(arm);
    const hand = new THREE.Mesh(new THREE.IcosahedronGeometry(0.026, 0), skin);
    hand.position.y = -armLen;
    pivot.add(hand);
    pivot.rotation.z = sx * 0.06; // rest slightly away from the body
    g.add(pivot);
    arms.push(pivot);
  });

  // Animation hooks for the shared animator.
  g.userData.parts = { head, arms };
  g.userData.bobPhase = rand() * Math.PI * 2;
  g.userData.swaySpeed = 1.4 + rand() * 0.9; // people sway slower than tails wag
  g.userData.baseY = 0;

  return g;
}
