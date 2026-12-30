// fox.js — a sly low-poly fox for The Pack Commons village.
// One avatar module: pure procedural geometry, flat-shaded, warm palette, no assets.
// Reads as a fox at a glance — pointed snout, big triangular ears, a fat bushy tail,
// slender legs — and accepts the harness coat tint passed in `spec`.
//
// Conventions match residents.js / house.js: MeshLambertMaterial({ flatShading:true }),
// feet at y=0 (stands ON the ground), faces +Z (toward the viewer at the door), ~0.55 tall.
// All variation comes from spec.rand() ONLY (deterministic), never Math.random/Date.
//
// userData feeds the SHARED animator, which bobs the whole group on y, tilts
// parts.head.rotation.z, wags parts.tail.rotation.y, and sways each arms[i].rotation.x.
// So the head is its own Object3D (a z-tilt reads as a curious nod), the tail is a Group
// pivoted at its base (a y-rotation reads as a wag), and the front legs are the arms.
import * as THREE from 'three';

export const meta = { kind: 'fox', label: 'Fox', height: 0.55 };

export function build(spec) {
  const rand = (spec && spec.rand) || Math.random; // spec.rand is the deterministic source
  const coat = (spec && spec.coat) != null ? spec.coat : 0xcf7d4d;   // warm coat (terracotta-ish default)
  const accent = (spec && spec.accent) != null ? spec.accent : 0x8c4a32; // darker coat for ears/snout/legs
  const nose = (spec && spec.nose) != null ? spec.nose : 0x2a211b;   // dark accent for eyes/nose
  const cream = 0xe9d7a8; // belly/tail-tip/cheek — a warm off-white that stays in palette

  const coatMat = new THREE.MeshLambertMaterial({ color: coat, flatShading: true });
  const accentMat = new THREE.MeshLambertMaterial({ color: accent, flatShading: true });
  const noseMat = new THREE.MeshLambertMaterial({ color: nose, flatShading: true });
  const creamMat = new THREE.MeshLambertMaterial({ color: cream, flatShading: true });

  const group = new THREE.Group();
  group.name = 'fox';

  // Tasteful per-fox jitter so a crowd isn't cloned. All from rand(), all small.
  const lean = (rand() - 0.5) * 0.10;       // a slight sly lean of the whole upper body
  const earTip = 0.18 + rand() * 0.18;      // ear cant outward
  const tailLift = 0.30 + rand() * 0.30;    // how jauntily the tail rides up
  const headTurn = (rand() - 0.5) * 0.30;   // a little sideways glance baked into rest pose
  const legJitter = () => 1 + (rand() - 0.5) * 0.08; // tiny per-leg length variance

  // --- Slender legs (4 thin cylinders), feet planted at y=0 ---------------------
  // Front pair become the "arms" the animator sways; back pair are static.
  const legH = 0.16;
  const legGeo = new THREE.CylinderGeometry(0.018, 0.022, legH, 5);
  const legX = 0.065, legZf = 0.085, legZb = -0.085;
  const arms = [];

  const shoulderY = 0.20; // pivot height; the leg hangs down from here to the ground
  function makeLeg(x, z, isFront) {
    const h = legH * legJitter();
    // Each leg lives in a small pivot Group so a front-leg rotation.x swings from the
    // shoulder (top of the leg) rather than the foot — reads as a step/reach.
    const pivot = new THREE.Group();
    pivot.position.set(x, shoulderY, z);
    const leg = new THREE.Mesh(legGeo, accentMat); // darker "socks"
    leg.scale.y = h / legH;
    // Place the scaled leg so its bottom sits at world y≈0 (pivot is at shoulderY).
    leg.position.y = -shoulderY + h / 2;
    pivot.add(leg);
    group.add(pivot);
    if (isFront) arms.push(pivot);
  }
  makeLeg(legX, legZf, true);
  makeLeg(-legX, legZf, true);
  makeLeg(legX, legZb, false);
  makeLeg(-legX, legZb, false);

  // --- Body: a low-poly loaf, slightly nose-down sly posture --------------------
  const body = new THREE.Mesh(new THREE.IcosahedronGeometry(0.11, 0), coatMat);
  body.scale.set(1.15, 0.85, 1.5); // longer along +Z so it reads as a four-legged body
  body.position.set(0, 0.255, 0.0);
  body.rotation.x = -0.06 + lean; // chest a touch low, rump up — a stalking lean
  group.add(body);

  // A cream belly stripe so the silhouette has the fox's pale underside.
  const belly = new THREE.Mesh(new THREE.IcosahedronGeometry(0.07, 0), creamMat);
  belly.scale.set(1.0, 0.55, 1.4);
  belly.position.set(0, 0.205, 0.02);
  group.add(belly);

  // --- Head: its own Object3D so the animator's z-tilt reads as a curious nod ----
  const head = new THREE.Group();
  head.position.set(0, 0.34, 0.165);
  head.rotation.y = headTurn; // baked-in sly glance
  group.add(head);

  const skull = new THREE.Mesh(new THREE.IcosahedronGeometry(0.075, 0), coatMat);
  skull.scale.set(1.05, 0.95, 1.0);
  head.add(skull);

  // Cheek ruff — a cream cone flaring back, very fox.
  const ruff = new THREE.Mesh(new THREE.ConeGeometry(0.085, 0.07, 6), creamMat);
  ruff.rotation.x = -Math.PI / 2; // flat-ish disc facing forward
  ruff.position.set(0, -0.005, 0.03);
  ruff.scale.set(1.0, 1.0, 0.5);
  head.add(ruff);

  // Pointed snout: a slim cone poking forward (+Z), capped with a cream muzzle base.
  const snout = new THREE.Mesh(new THREE.ConeGeometry(0.034, 0.13, 6), coatMat);
  snout.rotation.x = Math.PI / 2; // point along +Z
  snout.position.set(0, -0.012, 0.085);
  head.add(snout);

  const muzzle = new THREE.Mesh(new THREE.ConeGeometry(0.03, 0.07, 6), creamMat);
  muzzle.rotation.x = Math.PI / 2;
  muzzle.position.set(0, -0.022, 0.10);
  head.add(muzzle);

  // Nose: tiny dark sphere at the snout tip.
  const noseTip = new THREE.Mesh(new THREE.IcosahedronGeometry(0.016, 0), noseMat);
  noseTip.position.set(0, -0.012, 0.155);
  head.add(noseTip);

  // Two narrow eyes — slim dark spheres, set close + a touch high for a sly look.
  [-1, 1].forEach((side) => {
    const eye = new THREE.Mesh(new THREE.IcosahedronGeometry(0.012, 0), noseMat);
    eye.scale.set(1.0, 0.7, 1.0); // squint
    eye.position.set(side * 0.032, 0.015, 0.058);
    head.add(eye);
  });

  // --- Big triangular ears (ears[] for the animator) ----------------------------
  // 4-sided cones read as crisp triangles when flat-shaded. Dark inner ear adds depth.
  const ears = [];
  const earGeo = new THREE.ConeGeometry(0.038, 0.11, 4);
  const innerGeo = new THREE.ConeGeometry(0.022, 0.075, 4);
  [-1, 1].forEach((side) => {
    const ear = new THREE.Group();
    ear.position.set(side * 0.04, 0.06, -0.01);
    ear.rotation.z = -side * earTip; // cant outward, big and alert
    ear.rotation.x = -0.08;          // tip a hair forward
    const cone = new THREE.Mesh(earGeo, coatMat);
    ear.add(cone);
    const inner = new THREE.Mesh(innerGeo, accentMat);
    inner.position.set(0, 0.006, 0.012); // nestle the dark inner just in front
    ear.add(inner);
    head.add(ear);
    ears.push(ear);
  });

  // --- Large bushy tail: a Group pivoted at its BASE so rotation.y reads as a wag --
  const tail = new THREE.Group();
  tail.position.set(0, 0.27, -0.165); // attach at the rump, at body height
  tail.rotation.x = -tailLift;        // ride up and back, jaunty
  group.add(tail);

  // Stack three fattening spheres out the tail's local -? we extend along +Y of the
  // pivot then it's angled back by rotation.x above; build the brush along local +Y.
  const seg0 = new THREE.Mesh(new THREE.IcosahedronGeometry(0.05, 0), coatMat);
  seg0.position.set(0, 0.06, 0);
  seg0.scale.set(1.0, 1.1, 1.0);
  tail.add(seg0);

  const seg1 = new THREE.Mesh(new THREE.IcosahedronGeometry(0.062, 0), coatMat);
  seg1.position.set(0, 0.135, 0);
  seg1.scale.set(1.05, 1.15, 1.05);
  tail.add(seg1);

  // Cream tail-tip — the fox's signature white brush end.
  const tip = new THREE.Mesh(new THREE.IcosahedronGeometry(0.05, 0), creamMat);
  tip.position.set(0, 0.205, 0);
  tail.add(tip);

  // --- Hand the parts to the shared animator -----------------------------------
  group.userData.parts = { head, tail, arms, ears };
  group.userData.bobPhase = rand() * Math.PI * 2;
  group.userData.swaySpeed = 3.5 + rand() * 2.5;
  group.userData.baseY = 0;

  return group;
}
