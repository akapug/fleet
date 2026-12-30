// avatars/dog.js — a low-poly dog familiar, now one CHOOSABLE avatar among many
// (it used to be the only resident shape; operator's steer made humans the default).
// Same conventions: only `three`, pure primitives, MeshLambertMaterial flatShading,
// no assets/network. ~0.5u tall, feet at y=0, faces +Z. Animator wags the tail + nods.
import * as THREE from 'three';

export const meta = { kind: 'dog', label: 'Dog', height: 0.5 };

function lam(color) { return new THREE.MeshLambertMaterial({ color, flatShading: true }); }

export function build(spec) {
  const s = spec || {};
  const rand = s.rand || Math.random;
  const coat = s.coat != null ? s.coat : 0x9c948a;
  const accent = s.accent != null ? s.accent : 0x6e655c;
  const nose = s.nose != null ? s.nose : 0x2a211b;

  const coatMat = lam(coat);
  const accentMat = lam(accent);
  const noseMat = lam(nose);

  const dog = new THREE.Group();
  dog.name = 'avatar:dog';

  // Body: a stretched low-poly loaf, sitting low.
  const body = new THREE.Mesh(new THREE.IcosahedronGeometry(0.14, 0), coatMat);
  body.scale.set(1.5, 0.95, 1.0);
  body.position.y = 0.16;
  dog.add(body);

  // Four stubby legs.
  const legGeo = new THREE.CylinderGeometry(0.025, 0.03, 0.12, 5);
  const legX = 0.085, legZ = 0.12, legY = 0.06;
  [[legX, legZ], [-legX, legZ], [legX, -legZ], [-legX, -legZ]].forEach(([x, z]) => {
    const leg = new THREE.Mesh(legGeo, accentMat);
    leg.position.set(x, legY, z);
    dog.add(leg);
  });

  // Head (its own Object3D so the animator can nod it), lifted into a sit.
  const head = new THREE.Group();
  head.position.set(0, 0.28, 0.16);
  const skull = new THREE.Mesh(new THREE.IcosahedronGeometry(0.1, 0), coatMat);
  skull.scale.set(1.05, 1.0, 1.1);
  head.add(skull);
  const snout = new THREE.Mesh(new THREE.ConeGeometry(0.045, 0.1, 5), coatMat);
  snout.rotation.x = Math.PI / 2;
  snout.position.set(0, -0.01, 0.11);
  head.add(snout);
  const noseTip = new THREE.Mesh(new THREE.IcosahedronGeometry(0.02, 0), noseMat);
  noseTip.position.set(0, -0.01, 0.165);
  head.add(noseTip);
  [-1, 1].forEach((side) => {
    const eye = new THREE.Mesh(new THREE.IcosahedronGeometry(0.012, 0), noseMat);
    eye.position.set(side * 0.04, 0.025, 0.075);
    head.add(eye);
  });
  // Ears: coin-flip lowears vs perky.
  const lowears = rand() < 0.5;
  const earGeo = new THREE.ConeGeometry(0.04, 0.1, 4);
  const ears = [];
  [-1, 1].forEach((side) => {
    const ear = new THREE.Mesh(earGeo, accentMat);
    if (lowears) { ear.position.set(side * 0.06, 0.03, -0.03); ear.rotation.z = side * 0.9; }
    else { ear.position.set(side * 0.06, 0.08, -0.03); ear.rotation.z = side * 0.18; }
    head.add(ear);
    ears.push(ear);
  });
  dog.add(head);

  // Tail: a stub cone on a wag Group pivoted at the base.
  const tail = new THREE.Group();
  tail.position.set(0, 0.2, -0.18);
  const tailCone = new THREE.Mesh(new THREE.ConeGeometry(0.03, 0.14, 4), coatMat);
  tailCone.rotation.x = -Math.PI / 4;
  tailCone.position.set(0, 0.05, -0.04);
  tail.add(tailCone);
  dog.add(tail);

  dog.userData.parts = { head, tail, ears, arms: [] };
  dog.userData.bobPhase = rand() * Math.PI * 2;
  dog.userData.swaySpeed = 3.5 + rand() * 2.5; // tail wags faster than a human sways
  dog.userData.baseY = 0;

  return dog;
}
