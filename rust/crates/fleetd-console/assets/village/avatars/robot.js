// robot.js — a friendly low-poly robot avatar for The Pack Commons.
// One module, one creature: a boxy little helper-bot that stands by the door,
// bobs gently, tilts its head when curious, and sways its arms. Pure procedural
// geometry (boxes/cones/cylinders/spheres), flat-shaded, warm palette, no assets,
// no network. Matches house.js / residents.js conventions: every material is a
// MeshLambertMaterial({ color, flatShading:true }); dark accents use 0x2a211b.
//
// Coat = the agent tint (the bot's painted chassis), accent = a darker coat for
// panel-edges/peg-legs, nose = the dark eye/visor-frame color. The visor "glows"
// via a bright Lambert material (NOT emissive/Basic) so it reads as a lit face.
import * as THREE from 'three';

export const meta = { kind: 'robot', label: 'Robot', height: 0.55 };

// Build one robot Group. `spec` per the shared contract:
//   spec = { rand, seed, sessions, coat, accent, nose }
//   rand = ()=>float in [0,1)  — DETERMINISTIC; the ONLY source of variation.
export function build(spec) {
  const s = spec || {};
  const rand = typeof s.rand === 'function' ? s.rand : () => 0.5;
  const coat = s.coat != null ? s.coat : 0x9c948a;   // chassis paint (agent tint)
  const accent = s.accent != null ? s.accent : 0x6a655d; // darker panel/leg color
  const nose = s.nose != null ? s.nose : 0x2a211b;   // dark eye/visor-frame color
  // A bright warm cyan-amber for the visor glow. Tasteful, reads as "lit" without
  // emissive — just a high-value Lambert that catches the scene light brightly.
  const visorColor = 0x8fe3d0;

  const coatMat = new THREE.MeshLambertMaterial({ color: coat, flatShading: true });
  const accentMat = new THREE.MeshLambertMaterial({ color: accent, flatShading: true });
  const darkMat = new THREE.MeshLambertMaterial({ color: nose, flatShading: true });
  const visorMat = new THREE.MeshLambertMaterial({ color: visorColor, flatShading: true });

  const group = new THREE.Group();
  group.name = 'robot';

  // Small per-bot jitter so a crowd isn't cloned. Kept subtle/tasteful.
  const j = (amt) => (rand() - 0.5) * 2 * amt; // symmetric jitter in [-amt, amt]
  const torsoW = 0.20 + j(0.02);
  const torsoH = 0.22 + j(0.02);
  const torsoD = 0.13 + j(0.015);

  // --- Peg legs: two short cylinders, feet at y=0 so the bot stands ON ground. ---
  const legH = 0.12 + j(0.012);
  const legR = 0.028;
  const footR = 0.05;
  const legGeo = new THREE.CylinderGeometry(legR, legR, legH, 6);
  const footGeo = new THREE.CylinderGeometry(footR, footR, 0.03, 6);
  const legGap = torsoW * 0.42;
  [-1, 1].forEach((side) => {
    const foot = new THREE.Mesh(footGeo, accentMat);
    foot.position.set(side * legGap, 0.015, 0);
    group.add(foot);
    const leg = new THREE.Mesh(legGeo, accentMat);
    leg.position.set(side * legGap, 0.03 + legH / 2, 0);
    group.add(leg);
  });

  // --- Torso: a box chassis sitting atop the legs. ---
  const torsoBaseY = 0.03 + legH;
  const torsoCenterY = torsoBaseY + torsoH / 2;
  const torso = new THREE.Mesh(new THREE.BoxGeometry(torsoW, torsoH, torsoD), coatMat);
  torso.position.y = torsoCenterY;
  group.add(torso);

  // A little chest panel (a bright visor-ish indicator) so the body reads as a bot,
  // plus two tiny dark button-lights flanking it.
  const panel = new THREE.Mesh(
    new THREE.BoxGeometry(torsoW * 0.42, torsoH * 0.3, 0.02),
    visorMat,
  );
  panel.position.set(0, torsoCenterY + torsoH * 0.08, torsoD / 2 + 0.011);
  group.add(panel);
  [-1, 1].forEach((side) => {
    const btn = new THREE.Mesh(new THREE.SphereGeometry(0.012, 6, 5), darkMat);
    btn.position.set(side * torsoW * 0.3, torsoCenterY - torsoH * 0.18, torsoD / 2 + 0.012);
    group.add(btn);
  });

  // --- Arms: two simple cylinders hanging off the torso sides. Each arm is its
  // own Object3D and the animator sways arms[i].rotation.x, so the pivot is the
  // SHOULDER: build the arm as a Group anchored at the shoulder with the limb
  // hanging below, then a rotation.x swing reads as a natural arm sway.
  const arms = [];
  const armLen = torsoH * 0.7;
  const armGeo = new THREE.CylinderGeometry(0.022, 0.026, armLen, 6);
  const handGeo = new THREE.SphereGeometry(0.034, 6, 5);
  [-1, 1].forEach((side) => {
    const arm = new THREE.Group();
    arm.position.set(side * (torsoW / 2 + 0.02), torsoCenterY + torsoH * 0.28, 0);
    // Slight resting splay so the arms don't look stiff; varied per bot.
    arm.rotation.z = side * (0.12 + j(0.05));

    const limb = new THREE.Mesh(armGeo, coatMat);
    limb.position.y = -armLen / 2; // hang below the shoulder pivot
    arm.add(limb);

    const hand = new THREE.Mesh(handGeo, accentMat);
    hand.position.y = -armLen; // at the wrist
    arm.add(hand);

    group.add(arm);
    arms.push(arm);
  });

  // --- Head: its own Object3D (a box) so the animator's head.rotation.z reads as a
  // curious side-tilt. Sits on a short neck above the torso.
  const head = new THREE.Group();
  const neckGap = 0.02;
  const headSize = 0.16 + j(0.012);
  const headCenterLocalY = headSize / 2; // head's own geometry centered at this local y
  head.position.set(0, torsoBaseY + torsoH + neckGap, 0);
  group.add(head);

  // Neck stub (drawn in group space, between torso and head — not part of the
  // tilting head so the tilt pivots cleanly at the neck joint).
  const neck = new THREE.Mesh(new THREE.CylinderGeometry(0.03, 0.035, neckGap + 0.02, 6), accentMat);
  neck.position.y = torsoBaseY + torsoH;
  group.add(neck);

  const skull = new THREE.Mesh(
    new THREE.BoxGeometry(headSize, headSize, headSize * 0.86),
    coatMat,
  );
  skull.position.y = headCenterLocalY;
  head.add(skull);

  // Glowing visor: a bright Lambert box across the face (+Z), framed by a dark
  // recessed plate so the bright band reads as a lit screen.
  const frame = new THREE.Mesh(
    new THREE.BoxGeometry(headSize * 0.86, headSize * 0.5, 0.02),
    darkMat,
  );
  frame.position.set(0, headCenterLocalY + headSize * 0.06, headSize * 0.43 - 0.005);
  head.add(frame);
  const visor = new THREE.Mesh(
    new THREE.BoxGeometry(headSize * 0.7, headSize * 0.32, 0.02),
    visorMat,
  );
  visor.position.set(0, headCenterLocalY + headSize * 0.06, headSize * 0.43 + 0.006);
  head.add(visor);

  // Two dark "eye" dots floating on the lit visor so the face reads as friendly.
  [-1, 1].forEach((side) => {
    const eye = new THREE.Mesh(new THREE.SphereGeometry(0.012, 6, 5), darkMat);
    eye.position.set(side * headSize * 0.18, headCenterLocalY + headSize * 0.06, headSize * 0.43 + 0.018);
    head.add(eye);
  });

  // Two little side-bolts (ears, cosmetic) — kept in the parts.ears array so the
  // shared animator has them if it ever wiggles ears; harmless otherwise.
  const ears = [];
  [-1, 1].forEach((side) => {
    const bolt = new THREE.Mesh(new THREE.CylinderGeometry(0.022, 0.022, 0.03, 6), accentMat);
    bolt.rotation.z = Math.PI / 2; // lie flat against the side of the head
    bolt.position.set(side * (headSize / 2 + 0.005), headCenterLocalY, 0);
    head.add(bolt);
    ears.push(bolt);
  });

  // --- Antenna / aerial: a thin stalk topped with a small bright bulb, rising from
  // the head. (Brief: a small aerial instead of a tail; tail omitted.) A gentle
  // per-bot lean so the aerials aren't identical across a crowd.
  const aerialH = 0.1 + j(0.02);
  const stalk = new THREE.Mesh(new THREE.CylinderGeometry(0.006, 0.008, aerialH, 5), darkMat);
  stalk.position.set(0, headSize + aerialH / 2, 0);
  stalk.rotation.z = j(0.18); // slight lean
  head.add(stalk);
  const bulb = new THREE.Mesh(new THREE.SphereGeometry(0.022, 7, 6), visorMat);
  // Place the bulb at the leaned stalk's tip.
  bulb.position.set(Math.sin(stalk.rotation.z) * aerialH * 0.5 * -1, headSize + aerialH, 0);
  head.add(bulb);

  // --- Shared-animator contract: only include parts that exist (no tail). ---
  group.userData.parts = { head, arms, ears };
  group.userData.bobPhase = rand() * Math.PI * 2;
  group.userData.swaySpeed = 3.5 + rand() * 2.5;
  group.userData.baseY = 0;

  return group;
}
