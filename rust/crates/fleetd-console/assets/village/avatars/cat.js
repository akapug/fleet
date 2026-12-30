// cat.js — a poised low-poly cat-spirit for The Pack Commons 3D village.
// Pure procedural geometry (boxes/cones/cylinders/spheres/icosahedra), flat-shaded,
// no assets, no network. Tinted by the harness coat; a darker accent for ears/stripes;
// dark accents (eyes/nose) at 0x2a211b. Feet at y=0, faces +Z toward the door-viewer.
//
// Character: a slim, upright sitting cat — perky triangular ears, almond eyes, a
// neat muzzle, and a tall curled tail that swishes slowly. The shared animator bobs
// the whole group, tilts parts.head (a curious nod), wags parts.tail (the tail Group
// pivots at its base so rotation.y reads as a slow swish), and sways parts.arms (the
// front paws, set just forward as if primly placed).
import * as THREE from 'three';

export const meta = { kind: 'cat', label: 'Cat', height: 0.55 };

// Build one cat-spirit. `spec` per the shared contract:
//   { rand, seed, sessions, coat, accent, nose } — rand() is the ONLY randomness.
export function build(spec) {
  const s = spec || {};
  const rand = typeof s.rand === 'function' ? s.rand : Math.random;
  const coat = s.coat != null ? s.coat : 0x9c948a;
  const accent = s.accent != null ? s.accent : 0x6a655d;
  const nose = s.nose != null ? s.nose : 0x2a211b;

  const coatMat = new THREE.MeshLambertMaterial({ color: coat, flatShading: true });
  const accentMat = new THREE.MeshLambertMaterial({ color: accent, flatShading: true });
  const darkMat = new THREE.MeshLambertMaterial({ color: 0x2a211b, flatShading: true });

  const group = new THREE.Group();
  group.name = 'cat';

  // Small per-cat jitter so a crowd never clones. Tasteful: a touch of body slimness,
  // ear height, head size, and a pose-lean to one side.
  const slim = 0.92 + rand() * 0.12;        // body width factor
  const earTall = 0.95 + rand() * 0.18;     // ear height factor
  const headBig = 0.96 + rand() * 0.1;      // head size factor
  const lean = (rand() - 0.5) * 0.12;       // gentle resting lean (radians)

  // --- Haunches: a low rounded base it sits on (icosahedron reads soft when flat). ---
  const haunch = new THREE.Mesh(new THREE.IcosahedronGeometry(0.11, 0), coatMat);
  haunch.scale.set(1.25 * slim, 0.8, 1.05);
  haunch.position.set(0, 0.085, -0.02);
  group.add(haunch);

  // Two back feet peeking out front of the haunches so it sits ON the ground (y=0).
  const footGeo = new THREE.SphereGeometry(0.035, 6, 5);
  [-1, 1].forEach((side) => {
    const foot = new THREE.Mesh(footGeo, coatMat);
    foot.scale.set(1.0, 0.6, 1.4);
    foot.position.set(side * 0.07 * slim, 0.022, 0.075);
    group.add(foot);
  });

  // --- Body: a slim upright torso tapering up toward the chest. ---
  const body = new THREE.Mesh(new THREE.CylinderGeometry(0.075, 0.1, 0.2, 7), coatMat);
  body.scale.set(slim, 1.0, 0.92);
  body.position.set(0, 0.21, 0.0);
  group.add(body);

  // --- Front legs/paws: slim cylinders down the chest, primly placed forward.
  // These are the swayable "arms" the animator rocks on rotation.x — pivot at the
  // shoulder (top) so a sway reads as a small paw lift, not a slide.
  const arms = [];
  const legGeo = new THREE.CylinderGeometry(0.024, 0.028, 0.14, 6);
  const pawGeo = new THREE.SphereGeometry(0.032, 6, 5);
  [-1, 1].forEach((side) => {
    const arm = new THREE.Group();
    arm.position.set(side * 0.05 * slim, 0.215, 0.07); // shoulder pivot
    const leg = new THREE.Mesh(legGeo, coatMat);
    leg.position.set(0, -0.07, 0); // hang straight down from the shoulder
    arm.add(leg);
    const paw = new THREE.Mesh(pawGeo, coatMat);
    paw.scale.set(1.0, 0.7, 1.3);
    paw.position.set(0, -0.14, 0.012); // a neat paw at the toe
    arm.add(paw);
    group.add(arm);
    arms.push(arm);
  });

  // --- Head: its own Object3D so a z-tilt from the animator reads as a curious nod. ---
  const head = new THREE.Group();
  head.position.set(0, 0.36, 0.04);
  head.rotation.z = lean; // resting tilt, varied per cat

  const skull = new THREE.Mesh(new THREE.IcosahedronGeometry(0.085 * headBig, 0), coatMat);
  skull.scale.set(1.05, 0.98, 1.0);
  head.add(skull);

  // Muzzle: a short rounded snout pushed forward (+Z).
  const muzzle = new THREE.Mesh(new THREE.SphereGeometry(0.045 * headBig, 7, 6), coatMat);
  muzzle.scale.set(1.1, 0.78, 0.9);
  muzzle.position.set(0, -0.018, 0.072 * headBig);
  head.add(muzzle);

  // Nose: a tiny dark wedge cone on the muzzle, pointing down-forward.
  const noseMesh = new THREE.Mesh(new THREE.ConeGeometry(0.015, 0.022, 4), darkMat);
  noseMesh.rotation.x = Math.PI; // tip points down
  noseMesh.position.set(0, -0.012, 0.108 * headBig);
  head.add(noseMesh);

  // Almond eyes: small dark spheres squashed into almonds, set wide and alert.
  [-1, 1].forEach((side) => {
    const eye = new THREE.Mesh(new THREE.SphereGeometry(0.018, 7, 5), darkMat);
    eye.scale.set(1.3, 0.6, 0.7); // almond shape
    eye.position.set(side * 0.036 * headBig, 0.012, 0.07 * headBig);
    eye.rotation.z = side * 0.32; // tilt outer corners up — that poised cat look
    head.add(eye);
  });

  // Perky triangular ears: tall 3-sided cones standing up, tipped slightly out.
  // Inner-ear accent cone nested in front for a low-poly two-tone.
  const ears = [];
  const earGeo = new THREE.ConeGeometry(0.04, 0.1 * earTall, 3);
  const innerGeo = new THREE.ConeGeometry(0.022, 0.06 * earTall, 3);
  [-1, 1].forEach((side) => {
    const ear = new THREE.Group();
    ear.position.set(side * 0.05 * headBig, 0.082 * headBig, -0.005);
    ear.rotation.z = side * -0.22; // perk up and out
    const shell = new THREE.Mesh(earGeo, coatMat);
    ear.add(shell);
    const inner = new THREE.Mesh(innerGeo, accentMat);
    inner.position.set(0, 0.002, 0.012); // nestle the accent toward the front
    ear.add(inner);
    head.add(ear);
    ears.push(ear);
  });

  group.add(head);

  // --- Tail: a tall, upright curled tail as its own Group pivoted at the base so the
  // animator's rotation.y reads as a slow side-to-side swish. Built from stacked
  // segments that arc up and forward into a curl, with an accent tip. ---
  const tail = new THREE.Group();
  tail.position.set(0, 0.1, -0.1); // base behind the haunches, at hip height

  const segGeo = new THREE.CylinderGeometry(0.022, 0.026, 0.07, 6);
  const tipGeo = new THREE.CylinderGeometry(0.015, 0.022, 0.06, 6);
  const SEGS = 5;
  let tx = 0, ty = 0, tz = 0;
  let ang = -0.15;                      // start leaning slightly back
  const curl = 0.34 + rand() * 0.1;     // how tightly it curls forward, varied
  for (let i = 0; i < SEGS; i++) {
    const last = i === SEGS - 1;
    const seg = new THREE.Mesh(last ? tipGeo : segGeo, last ? accentMat : coatMat);
    // Advance the running tip up along the current angle, then place this segment
    // centered on the half-step so the chain reads as one continuous curve.
    const len = last ? 0.06 : 0.07;
    const half = len / 2;
    seg.position.set(tx + Math.sin(ang) * half, ty + Math.cos(ang) * half, tz);
    seg.rotation.z = ang;
    tail.add(seg);
    // Step the running endpoint to the far end of this segment.
    tx += Math.sin(ang) * len;
    ty += Math.cos(ang) * len;
    ang += curl; // curl forward as we climb — an upright question-mark tail
  }
  group.add(tail);

  // --- Animator contract: only include parts that exist. ---
  group.userData.parts = { head, tail, arms, ears };
  group.userData.bobPhase = rand() * Math.PI * 2;
  group.userData.swaySpeed = 3.5 + rand() * 2.5;
  group.userData.baseY = 0;

  return group;
}
