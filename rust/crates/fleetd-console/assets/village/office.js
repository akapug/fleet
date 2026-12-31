// office.js — The Pack Commons: the cloud agents' OFFICE.
//
// The cloud agents do not live in the boxes — the boxes are the machines. They WORK, and
// where they work is the hub laptop's KEYBOARD. So the office floor is literally the
// chassisA's recessed keyboard well: each herdr WORKSPACE gets a DESK standing on that
// felt, and its agents HUDDLE at that desk (a tight cluster, not a parked grid). A few
// teams or a dozen both read as an intentional bullpen because the desks lay out on a
// small deterministic grid across the well.
//
// CONTRACT (decoupled — NO village internals reached into):
//   buildOffice(agents, hubGroup, THREE, buildLiveFigures) -> THREE.Group  ("officeRoot")
//   - agents: [{ label, harness, status, session, workspace, avatar, tint, voice }]
//   - hubGroup: the hub house Group (carries userData.office {deckTopY,wellW,wellD,wellZ}
//     in LOCAL space — or carries userData.chassis whose model carries it; we resolve the
//     object that actually owns the office anchor and use ITS world matrix, so any nested
//     chassis scale / hub rotation / hub position is honoured exactly).
//   - THREE: injected (NOT imported) so we share the village's single module instance.
//   - buildLiveFigures: injected from residents.js (NOT imported) — built with {huddle:true}
//     so figures cluster tight around their desk. Every figure wrapper keeps userData.session
//     so the existing click-to-chat raycast still resolves.
//
// HARD LAW: zero top-level imports. THREE + buildLiveFigures arrive as params. Pure
// procedural geometry + a CanvasTexture nameplate (the makeLabel-style sprite technique
// lifted from residents.js / house.js). No assets, no fetch.

// ---- a small deterministic hash so workspace ordering + per-desk jitter is stable across
// reloads (same town, same desk arrangement — never reshuffles under the agents' feet). ----
function hashStr(s) {
  let h = 2166136261;
  const str = String(s || '');
  for (let i = 0; i < str.length; i++) { h ^= str.charCodeAt(i); h = Math.imul(h, 16777619); }
  return (h >>> 0);
}

// A workspace nameplate: the canvas-sprite technique from residents.makeNameLabel, scoped
// here so office.js stays self-contained (no residents.js import). Reads on the dark felt.
function makeDeskPlate(THREE, name, memberCount) {
  const noop = () => {};
  // Headless guard (node --check never RUNS this; a stray call elsewhere degrades cleanly).
  const c = (typeof document !== 'undefined' && document.createElement)
    ? document.createElement('canvas')
    : { width: 256, height: 80, getContext: () => ({
        clearRect: noop, fillRect: noop, beginPath: noop, closePath: noop, moveTo: noop,
        lineTo: noop, arcTo: noop, fill: noop, stroke: noop, fillText: noop,
        fillStyle: '', strokeStyle: '', lineWidth: 1, font: '', textAlign: '', textBaseline: '',
      }) };
  c.width = 256; c.height = 80;
  const ctx = c.getContext('2d');
  ctx.clearRect(0, 0, 256, 80);
  ctx.fillStyle = 'rgba(40,28,18,0.7)';
  roundRect(ctx, 8, 12, 240, 56, 12);
  ctx.fill();
  ctx.strokeStyle = 'rgba(231,183,95,0.5)'; ctx.lineWidth = 2;
  roundRect(ctx, 8, 12, 240, 56, 12);
  ctx.stroke();
  ctx.font = '600 24px system-ui, sans-serif';
  ctx.textAlign = 'center'; ctx.textBaseline = 'middle';
  ctx.fillStyle = '#ffe7a3';
  ctx.fillText(truncate(String(name || 'unfiled'), 16), 128, 32);
  ctx.font = '400 14px system-ui, sans-serif';
  ctx.fillStyle = '#cdb98f';
  ctx.fillText(`${memberCount} agent${memberCount === 1 ? '' : 's'}`, 128, 54);
  const tex = new THREE.CanvasTexture(c);
  tex.needsUpdate = true;
  const sp = new THREE.Sprite(new THREE.SpriteMaterial({ map: tex, transparent: true, depthTest: false }));
  sp.scale.set(0.9, 0.28, 1);
  sp.renderOrder = 11;
  return sp;
}
function truncate(s, n) { return s.length > n ? `${s.slice(0, n - 1)}…` : s; }
function roundRect(ctx, x, y, w, h, r) {
  ctx.beginPath();
  ctx.moveTo(x + r, y);
  ctx.arcTo(x + w, y, x + w, y + h, r);
  ctx.arcTo(x + w, y + h, x, y + h, r);
  ctx.arcTo(x, y + h, x, y, r);
  ctx.arcTo(x, y, x + w, y, r);
  ctx.closePath();
}

// ---- a desk cluster: a procedural slab desktop + four legs + a tiny monitor + the
// workspace nameplate. Sized so a huddle of figures (radius ~0.6–1.0 office units) reads as
// gathered AROUND it. Built at its own origin (base on y=0); the caller places the Group.
// memberCount nudges the desktop a touch wider so a big team's desk doesn't look cramped.
function buildDesk(THREE, name, memberCount, maxW) {
  const desk = new THREE.Group();
  desk.name = `desk:${name}`;

  // Warm-wood desktop materials (matches the town's wheat/clay palette; matte under the
  // village's lambert/standard lights). No env dependency — looks right unlit too.
  const woodTop = new THREE.MeshStandardMaterial({ color: 0x8a6a45, roughness: 0.78, metalness: 0.05 });
  const woodLeg = new THREE.MeshStandardMaterial({ color: 0x5f4a30, roughness: 0.85, metalness: 0.05 });

  // Desktop: a thin slab. Grows gently with the team — but NEVER wider than its grid cell
  // (maxW), so desks tile the well neatly instead of overlapping into one jumbled slab.
  const cap = maxW != null ? maxW : 1.5;
  const topW = THREE.MathUtils.clamp(0.62 + memberCount * 0.04, 0.5, cap);
  const topD = THREE.MathUtils.clamp(0.4, 0.32, cap * 0.7);
  const topThick = 0.05;
  const topY = 0.42; // desk height in office units (an agent stands ~0.9 tall — chest-high)
  const top = new THREE.Mesh(new THREE.BoxGeometry(topW, topThick, topD), woodTop);
  top.position.y = topY;
  desk.add(top);

  // Four legs from the desktop corners down to the floor.
  const legGeo = new THREE.BoxGeometry(0.05, topY, 0.05);
  const lx = topW / 2 - 0.06, lz = topD / 2 - 0.06;
  [[-lx, -lz], [lx, -lz], [-lx, lz], [lx, lz]].forEach(([px, pz]) => {
    const leg = new THREE.Mesh(legGeo, woodLeg);
    leg.position.set(px, topY / 2, pz);
    desk.add(leg);
  });

  // A tiny monitor on the desk (the shared screen the team works at) — a dark bezel slab on
  // a little stand, with a faint emissive "screen on" so the desk reads as ACTIVE.
  const monH = 0.26, monW = 0.4;
  const monStand = new THREE.Mesh(
    new THREE.CylinderGeometry(0.03, 0.045, 0.08, 8),
    new THREE.MeshStandardMaterial({ color: 0x202024, roughness: 0.6, metalness: 0.3 }),
  );
  monStand.position.set(0, topY + topThick / 2 + 0.04, -topD * 0.28);
  desk.add(monStand);
  const monBezel = new THREE.Mesh(
    new THREE.BoxGeometry(monW, monH, 0.03),
    new THREE.MeshStandardMaterial({ color: 0x101012, roughness: 0.5, metalness: 0.2 }),
  );
  monBezel.position.set(0, topY + topThick / 2 + 0.08 + monH / 2, -topD * 0.28);
  desk.add(monBezel);
  const monScreen = new THREE.Mesh(
    new THREE.PlaneGeometry(monW * 0.86, monH * 0.82),
    new THREE.MeshStandardMaterial({
      color: 0x05140d, roughness: 0.5, metalness: 0.1,
      emissive: 0x39ff8c, emissiveIntensity: 0.8,
    }),
  );
  // face +Z (the huddle/approach side) so the team appears to be looking at it
  monScreen.position.set(0, monBezel.position.y, -topD * 0.28 + 0.017);
  desk.add(monScreen);

  // Workspace nameplate floating just above the monitor.
  const plate = makeDeskPlate(THREE, name, memberCount);
  plate.position.set(0, monBezel.position.y + monH / 2 + 0.22, -topD * 0.28);
  desk.add(plate);

  desk.userData.topW = topW;
  desk.userData.monitorMat = monScreen.material; // exposed so the village flickers it on tool-use
  return desk;
}

// ---- buildOffice: group agents by workspace, drop a desk per workspace onto the hub's
// keyboard well (in WORLD space), and huddle each team at its desk. Returns "officeRoot",
// a single Group added to the scene at world origin (every child is already world-placed). ----
export function buildOffice(agents, hubGroup, THREE, buildLiveFigures) {
  const officeRoot = new THREE.Group();
  officeRoot.name = 'officeRoot';

  const list = (Array.isArray(agents) ? agents : []).filter((a) => a && (a.label || a.agent));
  officeRoot.userData.count = list.length;
  if (!list.length || !hubGroup) return officeRoot; // no live agents, or no hub yet → empty office

  // (1) Group by workspace (fallback "unfiled"). Deterministic team order by hash so the
  //     desk arrangement is stable across reloads (PINs the bullpen layout).
  const teams = new Map(); // workspace id -> members[]
  const wsLabels = new Map(); // workspace id -> friendly name (workspace_label), for the nameplate
  list.forEach((a) => {
    const ws = (a.workspace && String(a.workspace).trim()) || 'unfiled';
    if (!teams.has(ws)) teams.set(ws, []);
    teams.get(ws).push(a);
    if (!wsLabels.has(ws)) {
      const lbl = a.workspace_label && String(a.workspace_label).trim();
      wsLabels.set(ws, lbl || ws); // fall back to the id if the runner didn't supply a label
    }
  });
  const names = Array.from(teams.keys()).sort((x, y) => (hashStr(x) - hashStr(y)) || (x < y ? -1 : 1));
  const nTeams = names.length;

  // (2) The office FLOOR = the hub's keyboard well, in WORLD space. The office metrics live
  //     in LOCAL space on the object that owns userData.office — that is the chassis MODEL
  //     (house.js: group.userData.chassis = model; the model carries userData.office and is
  //     itself scaled 1.12 inside the hub). We resolve that owner and use ITS world matrix,
  //     so hub position + rotation AND the nested chassis scale all compose correctly. The
  //     brief's "scaled by hubGroup.scale.x" is exactly this world-scale, read off the matrix.
  const officeOwner =
    (hubGroup.userData && hubGroup.userData.office && hubGroup) ||
    (hubGroup.userData && hubGroup.userData.chassis && hubGroup.userData.chassis.userData && hubGroup.userData.chassis.userData.office && hubGroup.userData.chassis) ||
    hubGroup;
  const office = (officeOwner.userData && officeOwner.userData.office) || { deckTopY: 0.21, wellW: 2.2, wellD: 1.05, wellZ: -0.21 };

  // World transform of the office owner — composes hub position + rotation + any nested
  // chassis scale (the chassis model is scaled 1.12 inside the hub). Mapping each desk
  // cluster through this single matrix applies that world scale exactly once (the brief's
  // "hubGroup.scale.x" is this world-scale, taken straight off the matrix).
  officeOwner.updateWorldMatrix(true, false);
  const oworld = officeOwner.matrixWorld;

  // Local well anchor (center of the keyboard felt, at its top surface) and a basis to map
  // local office-units → world. We work in the owner's local frame then push through its
  // world matrix, so every desk lands ON the felt no matter how the hub is turned/placed.
  const floorYLocal = office.deckTopY + 0.02;        // a hair above the felt so legs don't z-fight
  const wellW = office.wellW;                         // local X extent of the well
  const wellD = office.wellD;                         // local Z extent
  const wellZ = office.wellZ;                          // local Z center of the well

  // (4) Deterministic grid across the well. The well is WIDE + SHALLOW (wellW >> wellD), so
  //     pick cols from the aspect ratio (not ceil(sqrt)) → desks tile in neat proportioned
  //     rows that FILL the keyboard instead of bunching. Cells are sized to the well; desks are
  //     then capped to their cell so they tile cleanly (no overlap into one jumbled slab).
  const aspect = wellW / Math.max(0.01, wellD);
  const cols = Math.max(1, Math.min(nTeams, Math.round(Math.sqrt(nTeams * aspect))));
  const rows = Math.max(1, Math.ceil(nTeams / cols));
  const cellW = wellW / cols;
  const cellD = wellD / rows;
  const deskMaxW = cellW * 0.6;        // desk never wider than ~60% of its cell
  const activityIndex = {};            // agent label -> its team desk's monitor material

  names.forEach((ws, idx) => {
    const members = teams.get(ws);
    const col = idx % cols;
    const row = Math.floor(idx / cols);

    // Cell center in the owner's LOCAL frame (well centered on X=0, Z=wellZ).
    const localX = -wellW / 2 + cellW * (col + 0.5);
    const localZ = (wellZ - wellD / 2) + cellD * (row + 0.5);
    const localCenter = new THREE.Vector3(localX, floorYLocal, localZ);

    // (3a) The desk, sized to FIT its cell (so the bullpen tiles neatly). The desk faces the
    //      hinge/back (-localZ) where the big lid screen stands — the team works toward the
    //      jumbotron, reading as a real bullpen facing the wall-monitor.
    // Nameplate shows the human-readable workspace NAME (console / workx / labhome …), not the
    // opaque w65… id; the id stays the stable grouping/cluster key underneath.
    const desk = buildDesk(THREE, wsLabels.get(ws) || ws, members.length, deskMaxW);

    // (3b) The huddle: a TIGHT cluster RIGHT AT the desk. Radius scales to the cell so figures
    //      stay in their own cell (no spilling into the neighbour's desk). They stand on the
    //      camera side (+localZ) of the desk, just behind it, facing the screen. Each wrapper
    //      keeps userData.session → click-to-chat still resolves on officeRoot.
    const huddleR = THREE.MathUtils.clamp(Math.min(cellW, cellD) * 0.34, 0.12, 0.38);
    const huddle = buildLiveFigures(members, { huddle: true, radius: huddleR });
    huddle.position.set(0, 0, Math.min(cellD * 0.34, 0.28));

    // A small "team cluster" group holding desk + huddle, placed at the cell center and then
    // pushed into WORLD space via the owner's world matrix (pos + rot + scale composed). The
    // matrix carries the world SCALE, so it scales desk + huddle as one — applied exactly once.
    const cluster = new THREE.Group();
    cluster.name = `team:${ws}`;
    cluster.add(desk);
    cluster.add(huddle);
    // Local placement first…
    cluster.position.copy(localCenter);
    // small deterministic in-cell jitter so a uniform grid feels lived-in, not stamped
    const jx = ((hashStr(`${ws}:x`) % 100) / 100 - 0.5) * cellW * 0.18;
    const jz = ((hashStr(`${ws}:z`) % 100) / 100 - 0.5) * cellD * 0.18;
    cluster.position.x += jx;
    cluster.position.z += jz;
    // …then map LOCAL → WORLD through the owner's world matrix (this carries rotation, so the
    // whole cluster — desk + figures — is placed AND oriented to stand on the tilted/placed hub).
    cluster.applyMatrix4(oworld);

    cluster.userData.workspace = ws;
    officeRoot.add(cluster);
    members.forEach((a) => { if (a && a.label) activityIndex[a.label] = desk.userData.monitorMat; });
  });

  officeRoot.userData.activityIndex = activityIndex; // village flickers a desk when its team works
  return officeRoot;
}
