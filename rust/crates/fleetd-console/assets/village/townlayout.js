// townlayout.js — a REAL Burning-Man-style radial-arc city grid for the Computing Commons.
// operator: "no hub-and-spoke. real plaza with real streets... like the city layout of Burning Man...
// but it needs grid expansion capability." So: the Fable statue is the Man at the center; an
// Esplanade ring; concentric ARC streets going out (A,B,C…); radial AVENUES across a keyhole fan
// (open toward the camera so you see the Man through the playa). Buildings sit on the BLOCKS
// between an arc-ring and a radial. Grid EXPANDS outward (more rings) + fills radials — deterministic
// + pinned per box, so the city grows without re-shuffling. Pure functions, no THREE.

export const PLAZA_R = 9;          // the Man's plaza radius (Esplanade inner edge) — no plots inside
const BLOCK = 6.5;                 // ring-to-ring depth (a block + its arc street)
const RADIALS = 8;                 // radial avenues across the fan (clean separation between neighbouring houses)
// Center-first radial order: plots 0 & 1 sit side-by-side across the center-back of the plaza facing
// the camera, and additional machines fan smoothly outward left and right without piling up on one edge.
const RADIAL_ORDER = [3, 4, 2, 5, 1, 6, 0, 7];
// Keyhole fan: camps fill everything EXCEPT a ~90° open playa toward +Z (the default camera), so
// the Man/Fable statue is visible down the open mouth. Angles are atan2(z,x)-style on the (x,z) plane.
const GAP_HALF = Math.PI * 0.27;   // half-width of the open mouth (~49° each side of +Z)
const PLAYA = Math.PI / 2;         // +Z direction (the open mouth faces the camera)
const FAN_START = PLAYA + GAP_HALF;            // camps begin just past the mouth, sweep clockwise
const FAN_SPAN = Math.PI * 2 - GAP_HALF * 2;   // ~262° of camps

// Deterministic world slot for plot index n (n>=0): {x,z,rot,ring,radial,theta,r}.
// Fills the innermost ring's radials from center outward, then steps out — a real city growing ring by ring.
export function plotSlot(n, opts) {
  const o = opts || {};
  const plazaR = o.plazaR != null ? o.plazaR : PLAZA_R;
  const block = o.block != null ? o.block : BLOCK;
  const radials = o.radials != null ? o.radials : RADIALS;
  const ring = Math.floor(n / radials);            // 0 = first block past the Esplanade
  const within = n % radials;
  const radial = radials === RADIALS ? RADIAL_ORDER[within] : within;
  const r = plazaR + block * (ring + 0.5);          // building centered within its block
  const theta = FAN_START + ((radial + 0.5) / radials) * FAN_SPAN;
  const x = r * Math.cos(theta);
  const z = r * Math.sin(theta);
  const rot = Math.atan2(-x, -z);                   // face the Man (plaza center)
  return { x, z, rot, ring, radial, theta, r };
}

// The street network to draw, derived from how many plots are occupied. Returns the arc-ring roads
// (Esplanade + each occupied ring's outer arc) and the radial avenues spanning the fan.
export function streetPlan(plotCount, opts) {
  const o = opts || {};
  const plazaR = o.plazaR != null ? o.plazaR : PLAZA_R;
  const block = o.block != null ? o.block : BLOCK;
  const radials = o.radials != null ? o.radials : RADIALS;
  const maxRing = Math.max(0, Math.ceil(plotCount / radials));   // how far out the city reaches
  const arcs = [];   // {radius, thetaStart, thetaLength} — concentric arc roads (incl Esplanade)
  for (let ring = 0; ring <= maxRing + 1; ring++) {
    arcs.push({ radius: plazaR + block * ring, thetaStart: FAN_START, thetaLength: FAN_SPAN });
  }
  const avenues = [];  // {theta, rInner, rOuter} — radial roads across the rings
  const rOuter = plazaR + block * (maxRing + 1);
  for (let a = 0; a <= radials; a++) {
    avenues.push({ theta: FAN_START + (a / radials) * FAN_SPAN, rInner: plazaR, rOuter });
  }
  return { arcs, avenues, plazaR, fanStart: FAN_START, fanSpan: FAN_SPAN };
}
