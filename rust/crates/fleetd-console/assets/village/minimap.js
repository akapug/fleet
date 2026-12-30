// minimap.js — a corner top-down map of the Commons for navigating a city that grows outward.
// A dark translucent disc in the bottom-right: the Fable plaza at center, a dot per house
// (gold hub · warm fabric spoke · cyan remote neighbour), faint rings for claimable lots, and
// a live wedge showing where the camera is + which way it looks. Click a dot to FLY there.
//
// CONTRACT (dependency-injected — no imports): wireMinimap({ camera, controls, houseGroups })
//   -> { update() }   (call update() each frame; it self-throttles + owns its canvas + clicks)
// houseGroups: the live Map<id, THREE.Group> (we read .position + .userData.kind each draw).

const WORLD_R = 30;   // world units mapped to the minimap radius (town + claimable ring fit)
const SIZE_WIDE = 184;    // canvas px (square)
const SIZE_NARROW = 118;  // phone width: the round map shrinks so it stops sitting on the head
const NARROW_W = 560;
let SIZE = SIZE_WIDE;
let C = SIZE / 2;                 // center px
let scale = (SIZE / 2 - 10) / WORLD_R; // world -> px
let _fitTop = '52px', _fitRight = '16px';

function kindColor(kind) {
  if (kind === 'hub') return '#ffcf6a';
  if (kind === 'remote') return '#5fd6ff';
  return '#e7b75f'; // spoke / fabric
}

export function wireMinimap(deps) {
  const { camera, controls, houseGroups } = deps;
  if (typeof document === 'undefined') return { update() {} };

  const stage = document.getElementById('village-stage') || document.body;
  const pos = stage === document.body ? 'fixed' : 'absolute';
  const cv = document.createElement('canvas');
  cv.id = 'minimap';
  cv.width = SIZE; cv.height = SIZE;
  // top-right, below the talk/clock bar — the bottom corners hold THE SQUARE + the tool ticker.
  // Narrow screens get a smaller map dropped a touch lower, clear of the decluttered head.
  cv.style.cssText = `position:${pos};right:16px;top:52px;z-index:25;width:184px;height:184px;`
    + 'border-radius:50%;border:1px solid rgba(231,183,95,0.4);box-shadow:0 6px 24px rgba(0,0,0,0.45);'
    + 'background:rgba(18,22,30,0.72);cursor:crosshair';
  cv.title = 'click to fly there · the Commons from above';
  stage.appendChild(cv);
  const ctx = cv.getContext('2d');
  // w2m is defined after fitSize() may re-derive C/scale — keep it a closure over the lets.
  const w2m = (x, z) => [C + x * scale, C + z * scale]; // world XZ -> minimap XY

  // Responsive fit: phone width -> smaller disc, nudged below the (now shorter) head row.
  function fitSize() {
    const w = stage.clientWidth || (typeof window !== 'undefined' ? window.innerWidth : 1024);
    const narrow = w < NARROW_W;
    const want = narrow ? SIZE_NARROW : SIZE_WIDE;
    const top = narrow ? '78px' : '52px';
    const right = narrow ? '12px' : '16px';
    if (want !== SIZE) {
      SIZE = want;
      C = SIZE / 2;
      scale = (SIZE / 2 - 10) / WORLD_R;
      cv.width = SIZE; cv.height = SIZE;
      cv.style.width = `${SIZE}px`; cv.style.height = `${SIZE}px`;
    }
    if (top !== _fitTop || right !== _fitRight) {
      _fitTop = top; _fitRight = right;
      cv.style.top = top; cv.style.right = right;
    }
    const land = document.getElementById('land');
    cv.style.display = (narrow && land && !land.classList.contains('hidden')) ? 'none' : '';
  }
  fitSize();

  // --- click-to-fly: nearest house dot to the click wins; tween camera + target to it ---
  let fly = null; // {t0, fromTgt, toTgt, fromCam, toCam}
  cv.addEventListener('click', (ev) => {
    const r = cv.getBoundingClientRect();
    const px = ev.clientX - r.left, py = ev.clientY - r.top;
    let best = null, bestD = 1e9;
    houseGroups.forEach((g) => {
      const [mx, my] = w2m(g.position.x, g.position.z);
      const d = Math.hypot(mx - px, my - py);
      if (d < bestD) { bestD = d; best = g; }
    });
    if (!best || bestD > 22) {
      // empty click -> fly to recenter on the plaza
      flyTo(0, 0);
      return;
    }
    flyTo(best.position.x, best.position.z);
  });

  function flyTo(wx, wz) {
    const now = performance.now();
    const toTgt = { x: wx, y: 1.0, z: wz };
    // a 3/4 vantage a few units back from the target, scaled to its distance from center
    const dist = Math.max(7, Math.hypot(wx, wz) * 0.5 + 7);
    const toCam = { x: wx + dist * 0.7, y: 5.5, z: wz + dist };
    fly = { t0: now,
      fromTgt: { x: controls.target.x, y: controls.target.y, z: controls.target.z },
      toTgt,
      fromCam: { x: camera.position.x, y: camera.position.y, z: camera.position.z },
      toCam };
  }

  function stepFly() {
    if (!fly) return;
    const t = Math.min(1, (performance.now() - fly.t0) / 800);
    const e = 1 - Math.pow(1 - t, 3); // easeOutCubic
    const L = (a, b) => a + (b - a) * e;
    controls.target.set(L(fly.fromTgt.x, fly.toTgt.x), L(fly.fromTgt.y, fly.toTgt.y), L(fly.fromTgt.z, fly.toTgt.z));
    camera.position.set(L(fly.fromCam.x, fly.toCam.x), L(fly.fromCam.y, fly.toCam.y), L(fly.fromCam.z, fly.toCam.z));
    controls.update();
    if (t >= 1) fly = null;
  }

  let tick = 0;
  function draw() {
    ctx.clearRect(0, 0, SIZE, SIZE);
    // playa disc + esplanade ring
    ctx.fillStyle = 'rgba(120,130,90,0.18)';
    ctx.beginPath(); ctx.arc(C, C, SIZE / 2 - 8, 0, Math.PI * 2); ctx.fill();
    ctx.strokeStyle = 'rgba(231,183,95,0.22)'; ctx.lineWidth = 1;
    ctx.beginPath(); ctx.arc(C, C, 9 * scale, 0, Math.PI * 2); ctx.stroke(); // plaza
    // the Fable statue at center
    ctx.fillStyle = '#ffe7a3';
    ctx.beginPath(); ctx.arc(C, C, 3, 0, Math.PI * 2); ctx.fill();
    // house dots
    houseGroups.forEach((g) => {
      const [mx, my] = w2m(g.position.x, g.position.z);
      ctx.fillStyle = kindColor(g.userData.kind);
      ctx.beginPath(); ctx.arc(mx, my, g.userData.kind === 'hub' ? 4.5 : 3.5, 0, Math.PI * 2); ctx.fill();
      // a soft halo if this box is "alive" (working) — reuse the glow flag on the chassis
      if (g.userData.alive) { ctx.globalAlpha = 0.3; ctx.beginPath(); ctx.arc(mx, my, 7, 0, Math.PI * 2); ctx.fill(); ctx.globalAlpha = 1; }
    });
    // camera wedge: position + facing
    const cx = C + camera.position.x * scale, cy = C + camera.position.z * scale;
    const dx = controls.target.x - camera.position.x, dz = controls.target.z - camera.position.z;
    const ang = Math.atan2(dz, dx);
    ctx.fillStyle = 'rgba(159,228,160,0.9)';
    ctx.beginPath();
    ctx.moveTo(cx + Math.cos(ang) * 9, cy + Math.sin(ang) * 9);
    ctx.lineTo(cx + Math.cos(ang + 2.5) * 5, cy + Math.sin(ang + 2.5) * 5);
    ctx.lineTo(cx + Math.cos(ang - 2.5) * 5, cy + Math.sin(ang - 2.5) * 5);
    ctx.closePath(); ctx.fill();
  }

  return {
    update() {
      fitSize(); // follow viewport resizes across the narrow/wide breakpoint
      stepFly();
      if (tick++ % 4 === 0) draw(); // ~15fps redraw is plenty for a map
    },
  };
}
