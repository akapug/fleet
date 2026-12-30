// owl.js — a round low-poly owl-spirit for The Pack Commons 3D village.
// A plump, perched owl: big front-facing eye discs, a tiny beak cone, two ear
// tufts (ears[]), and stubby wings (arms[] so the shared animator sways them).
// Pure procedural geometry, flat-shaded, warm palette, no assets, no network.
//
// Conventions match residents.js / house.js: every material is a
// MeshLambertMaterial({ color, flatShading: true }); dark accents use 0x2a211b.
// The returned Group stands on the ground (feet at y=0), faces +Z (toward the
// viewer at the door), and is about 0.55 units tall. All per-owl variation is
// drawn from spec.rand so a deterministic crowd is varied but never cloned.
import * as THREE from 'three';

export const meta = { kind: 'owl', label: 'Owl', height: 0.55 };

// Build one owl-spirit. `spec` = { rand, seed, sessions, coat, accent, nose }.
//   rand   — ()=>float in [0,1), DETERMINISTIC (the only source of variation).
//   coat   — agent tint (hex);  accent — darker coat (hex);  nose — 0x2a211b.
export function build(spec) {
  const s = spec || {};
  const rand = typeof s.rand === 'function' ? s.rand : () => 0.5;
  const coat = s.coat != null ? s.coat : 0x9c948a;
  const accent = s.accent != null ? s.accent : 0x6a655d;
  const dark = s.nose != null ? s.nose : 0x2a211b;

  const group = new THREE.Group();
  group.name = 'owl';

  const coatMat = new THREE.MeshLambertMaterial({ color: coat, flatShading: true });
  const accentMat = new THREE.MeshLambertMaterial({ color: accent, flatShading: true });
  const darkMat = new THREE.MeshLambertMaterial({ color: dark, flatShading: true });

  // --- Per-owl jitter (tasteful) --------------------------------------------
  // Slight squash/stretch of the body, a touch of eye size, beak length, and
  // ear-tuft splay so a crowd of owls reads as individuals, not clones.
  const plump = 0.95 + rand() * 0.18;      // body width factor
  const squat = 0.92 + rand() * 0.14;      // body height factor
  const eyeR = 0.052 + rand() * 0.012;     // eye-disc radius
  const beakLen = 0.05 + rand() * 0.02;    // beak cone length
  const tuftSplay = 0.16 + rand() * 0.22;  // ear-tuft outward lean
  const headTip = (rand() - 0.5) * 0.12;   // resting head cock (z), small

  // --- Body: a plump egg (icosahedron reads as a soft low-poly loaf) ---------
  // Owls are basically a feathered teardrop perched on twig feet. Sit it low.
  const bodyR = 0.16;
  const body = new THREE.Mesh(new THREE.IcosahedronGeometry(bodyR, 0), coatMat);
  body.scale.set(1.05 * plump, 1.25 * squat, 0.95 * plump);
  body.position.y = 0.22 * squat;
  group.add(body);

  // A paler belly patch in front (+Z) — a second, smaller dome poking forward.
  const belly = new THREE.Mesh(new THREE.IcosahedronGeometry(bodyR * 0.62, 0), accentMat);
  belly.scale.set(1.0, 1.15, 0.6);
  belly.position.set(0, 0.2 * squat, bodyR * 0.62);
  group.add(belly);

  // --- Feet: two tiny twig cylinders so the owl perches on the ground --------
  const footGeo = new THREE.CylinderGeometry(0.018, 0.022, 0.06, 5);
  [-1, 1].forEach((side) => {
    const foot = new THREE.Mesh(footGeo, darkMat);
    foot.position.set(side * 0.05, 0.03, 0.05);
    group.add(foot);
  });

  // --- Head: its own Object3D so the animator's z-tilt reads as a curious nod -
  // The head sits atop the body, nudged forward so the big face meets the door.
  const head = new THREE.Object3D();
  head.position.set(0, 0.36 * squat + 0.04, 0.02);
  head.rotation.z = headTip;
  group.add(head);

  const skull = new THREE.Mesh(new THREE.IcosahedronGeometry(0.135, 0), coatMat);
  skull.scale.set(1.15, 1.0, 1.0);
  head.add(skull);

  // --- Eye discs: big, front-facing rings — the unmistakable owl stare -------
  // A pale disc (cylinder, flat to +Z) with a dark pupil sphere on top.
  const discGeo = new THREE.CylinderGeometry(eyeR, eyeR, 0.02, 10);
  const pupilGeo = new THREE.IcosahedronGeometry(eyeR * 0.45, 0);
  const eyeX = eyeR * 0.92; // discs nearly touch in the middle, owl-style
  [-1, 1].forEach((side) => {
    const disc = new THREE.Mesh(discGeo, accentMat);
    disc.rotation.x = Math.PI / 2; // face the cylinder cap toward +Z
    disc.position.set(side * eyeX, 0.01, 0.11);
    head.add(disc);

    const pupil = new THREE.Mesh(pupilGeo, darkMat);
    pupil.position.set(side * eyeX, 0.01, 0.125);
    head.add(pupil);
  });

  // --- Beak: a small dark cone between the eyes, pointing forward + down ------
  const beak = new THREE.Mesh(new THREE.ConeGeometry(0.022, beakLen, 5), darkMat);
  beak.rotation.x = Math.PI * 0.62; // tip points forward and a little down
  beak.position.set(0, -0.022, 0.12);
  head.add(beak);

  // --- Ear tufts: two cones on top of the head, leaning outward (ears[]) ------
  // Returned in ears[] so the shared animator could twitch them if it chooses.
  const ears = [];
  const tuftGeo = new THREE.ConeGeometry(0.028, 0.1, 4);
  [-1, 1].forEach((side) => {
    const tuft = new THREE.Mesh(tuftGeo, coatMat);
    tuft.position.set(side * 0.07, 0.12, -0.01);
    tuft.rotation.z = -side * tuftSplay; // splay outward
    head.add(tuft);
    ears.push(tuft);
  });

  // --- Wings: stubby side flaps as arms[] so the animator sways arms[i].x -----
  // Each wing is a small Group pivoted at the shoulder, so a rotation.x swing
  // reads as a gentle flap rather than a slide. A flattened egg = a folded wing.
  const arms = [];
  [-1, 1].forEach((side) => {
    const shoulder = new THREE.Group();
    shoulder.position.set(side * 0.165 * plump, 0.24 * squat, 0.0);

    const wing = new THREE.Mesh(new THREE.IcosahedronGeometry(0.075, 0), coatMat);
    wing.scale.set(0.45, 1.05, 0.7); // thin, tall-ish folded wing
    wing.position.set(side * 0.01, -0.04, 0); // hang below the pivot so x-swing flaps
    wing.rotation.z = side * 0.12;            // tuck slightly inward at rest
    shoulder.add(wing);

    group.add(shoulder);
    arms.push(shoulder);
  });

  // --- Tail: a short downward fan off the back (-Z), pivoted so .y reads wag --
  // Owls don't wag, but the shared animator drives parts.tail.rotation.y; a tiny
  // tail fan gives it something charming to swivel without breaking the read.
  const tail = new THREE.Group();
  tail.position.set(0, 0.12 * squat, -bodyR * 0.85);
  const fan = new THREE.Mesh(new THREE.ConeGeometry(0.04, 0.11, 4), accentMat);
  fan.rotation.x = Math.PI * 0.92; // point down-and-back
  fan.position.set(0, -0.02, -0.03);
  tail.add(fan);
  group.add(tail);

  // --- Animator contract (shared animator reads these) -----------------------
  group.userData.parts = { head, tail, arms, ears };
  group.userData.bobPhase = rand() * Math.PI * 2;
  group.userData.swaySpeed = 3.5 + rand() * 2.5;
  group.userData.baseY = 0;

  return group;
}
