// village.js — The Pack Commons: a 3D agent village.
// Boxes are houses, agent sessions are books. Hub at center, spokes in a ring
// (nodes.toml order, as the server returns them). Vitals drive smoke + light.
//
// Offline law: three resolves via the importmap in index.html -> ./vendor/three.module.js.
// OrbitControls imports the bare specifier 'three', so it shares that single module instance.
import * as THREE from 'three';
import { OrbitControls } from './vendor/OrbitControls.js';
import { buildHouse, applyVitals, updateSmoke, updateHardware, makeLabel, updateHouseOccupancy } from './house.js';
import {
  buildResidents, buildLiveFigures, buildSquareCrowd, animateResidents,
  layoutVillageTags, pressVillageTags, selectVillageResident, getSelectedVillageResident, disposeObject,
} from './residents.js';
import { AVATAR_KINDS } from './avatars/index.js';
import { buildOffice } from './office.js';
import { wireScreen } from './screen.js';
import { wireEmber } from './backends/ember.js';
import { wireSessionMobility } from './session-mobility.js';
import { writeFetch, getPass } from './auth.js';
import { wireMinimap } from './minimap.js';
import { wireStream, onMsg, pushToolTick, onTool } from './stream.js';
import { plotSlot, streetPlan, PLAZA_R } from './townlayout.js';
import { wireChat } from './chat.js';
import {
  wireOverlays, renderHouse, openBookNook, renderSquare,
  setSquareSelectHandler, setSquareSelectedAgent, closeSquarePanel,
  showError, clearError, wireSearch, wireFeedBoards,
} from './book-export.js';

const API = {
  world: '/api/world',
  house: (id) => `/api/house/${encodeURIComponent(id)}`,
};

// ---- scene scaffold ----
const mount = document.getElementById('village-canvas') || document.getElementById('village');
const stage = document.getElementById('village-stage') || document.body;
const stagePos = stage === document.body ? 'fixed' : 'absolute';
const stageSize = () => ({
  w: Math.max(1, mount.clientWidth || stage.clientWidth || window.innerWidth),
  h: Math.max(1, mount.clientHeight || stage.clientHeight || window.innerHeight),
});
const scene = new THREE.Scene();
scene.background = new THREE.Color(0xf0d9a8); // warm dusk haze
scene.fog = new THREE.Fog(0xf0d9a8, 26, 64);

const _initSize = stageSize();
const camera = new THREE.PerspectiveCamera(52, _initSize.w / _initSize.h, 0.1, 400);
camera.position.set(0, 14, 22);

const renderer = new THREE.WebGLRenderer({ antialias: true, powerPreference: 'high-performance' });
renderer.setPixelRatio(Math.min(window.devicePixelRatio, 2));
renderer.setSize(_initSize.w, _initSize.h);
mount.appendChild(renderer.domElement);

// Map-style navigation (operator: "I need to truly navigate the world", not orbit-locked to center):
// LEFT-drag PANS across the ground (roam the city), RIGHT-drag orbits, scroll zooms; + WASD roam.
const controls = new OrbitControls(camera, renderer.domElement);
controls.enableDamping = true;
controls.dampingFactor = 0.08;
controls.maxPolarAngle = Math.PI * 0.495;   // stay just above the ground
controls.minDistance = 3;
controls.maxDistance = 240;                  // zoom way out over the growing city
controls.screenSpacePanning = false;         // pan ALONG the ground plane (map feel)
controls.panSpeed = 1.1;
controls.zoomSpeed = 1.15;
// Mouse: LEFT-drag ROTATES (look around — the RPG default operator expects), RIGHT-drag PANS, scroll
// zooms. The keyboard does the rest (move/turn), so you never feel locked to a point.
controls.mouseButtons = { LEFT: THREE.MOUSE.ROTATE, MIDDLE: THREE.MOUSE.DOLLY, RIGHT: THREE.MOUSE.PAN };
controls.touches = { ONE: THREE.TOUCH.ROTATE, TWO: THREE.TOUCH.DOLLY_PAN };
controls.target.set(0, 1.2, 0);

// Full RPG keyboard controls: WASD move, Q/E turn (yaw), R/F rise/fall, Z/X zoom. (Arrows mirror.)
const keyState = Object.create(null);
window.addEventListener('keydown', (e) => {
  if (e.target && /^(INPUT|TEXTAREA|SELECT)$/.test(e.target.tagName)) return; // don't hijack the chat box
  const k = e.key.toLowerCase();
  if (k === 'h' || k === '?') { toggleGuide(); return; } // optional onscreen guide
  keyState[k] = true;
  if (['w', 'a', 's', 'd', 'q', 'e', 'r', 'f', 'z', 'x', 'arrowup', 'arrowdown', 'arrowleft', 'arrowright'].includes(k)) e.preventDefault();
});
window.addEventListener('keyup', (e) => { keyState[e.key.toLowerCase()] = false; });

// Optional onscreen control guide (toggle with H or ?). Auto-shows briefly on first load.
// Each source line is a .ng-line so narrow screens can drop the keyboard line (a phone has
// no WASD) and read-only mode can drop the chat hint — see style.css + applyReadOnly.
let _guideEl = null;
function ensureGuide() {
  if (_guideEl) return _guideEl;
  _guideEl = document.createElement('div');
  _guideEl.id = 'nav-guide';
  _guideEl.innerHTML =
    '<div class="ng-line"><b>navigate</b> &nbsp;<small>(H to toggle)</small></div>'
    + '<div class="ng-line ng-kb"><span>W A S D</span> move &nbsp; <span>Q E</span> turn &nbsp; <span>R F</span> rise/fall &nbsp; <span>Z X</span> zoom</div>'
    + '<div class="ng-line"><span>drag</span> look &nbsp; <span>right-drag</span> pan &nbsp; <span>scroll</span> zoom</div>'
    + '<div class="ng-line"><span class="ng-chat"><span>click</span> an agent to chat</span> &nbsp; <span>click</span> a building for its shelf</div>';
  stage.appendChild(_guideEl);
  _syncGuideChatHint();
  return _guideEl;
}
function toggleGuide() { const g = ensureGuide(); g.classList.toggle('hidden'); }
// The chat hint lies on the read-only page (no writes reach a non-loopback caller) —
// hide it there; the building/shelf hint stays (the panel still opens, books aside).
function _syncGuideChatHint() {
  if (!_guideEl) return;
  const hint = _guideEl.querySelector('.ng-chat');
  if (hint) hint.style.display = READ_ONLY ? 'none' : '';
}

function handleKeys() {
  const fwd = (keyState.w || keyState.arrowup ? 1 : 0) - (keyState.s || keyState.arrowdown ? 1 : 0);
  const strafe = (keyState.d ? 1 : 0) - (keyState.a ? 1 : 0);
  const yaw = (keyState.e || keyState.arrowright ? 1 : 0) - (keyState.q || keyState.arrowleft ? 1 : 0);
  const rise = (keyState.r ? 1 : 0) - (keyState.f ? 1 : 0);
  const zoom = (keyState.z ? 1 : 0) - (keyState.x ? 1 : 0);
  const dist = camera.position.distanceTo(controls.target);
  // MOVE (W/S/A/D): translate camera + target together across the ground.
  if (fwd || strafe) {
    const dir = new THREE.Vector3(); camera.getWorldDirection(dir); dir.y = 0; dir.normalize();
    const right = new THREE.Vector3().crossVectors(dir, new THREE.Vector3(0, 1, 0)).normalize();
    const speed = 0.02 * Math.max(4, dist);
    const move = new THREE.Vector3().addScaledVector(dir, fwd * speed).addScaledVector(right, strafe * speed);
    camera.position.add(move); controls.target.add(move);
  }
  // TURN (Q/E): orbit the camera around the target on Y (look left/right).
  if (yaw) {
    const off = camera.position.clone().sub(controls.target);
    const a = -yaw * 0.02;
    const nx = off.x * Math.cos(a) - off.z * Math.sin(a);
    const nz = off.x * Math.sin(a) + off.z * Math.cos(a);
    camera.position.set(controls.target.x + nx, camera.position.y, controls.target.z + nz);
  }
  // RISE/FALL (R/F): lift camera + target together.
  if (rise) { const dy = rise * 0.025 * Math.max(4, dist); camera.position.y += dy; controls.target.y += dy; }
  // ZOOM (Z/X): dolly toward/away from the target.
  if (zoom) {
    const dir = camera.position.clone().sub(controls.target);
    const f = 1 - zoom * 0.03; const nd = THREE.MathUtils.clamp(dir.length() * f, controls.minDistance, controls.maxDistance);
    dir.setLength(nd); camera.position.copy(controls.target).add(dir);
  }
}

// Lights: warm key + soft ambient. Flat-shaded lambert reads as low-poly under these.
const ambient = new THREE.AmbientLight(0xffe9c2, 1.0);
scene.add(ambient);
const key = new THREE.DirectionalLight(0xfff0d0, 0.95);
key.position.set(8, 16, 10);
scene.add(key);
const fill = new THREE.DirectionalLight(0xc98a5a, 0.35);
fill.position.set(-10, 6, -8);
scene.add(fill);
// Hemisphere fill: warm sky over clay ground — guarantees no flat-shaded face
// (roofs/undersides facing away from the key) ever renders pure black.
const hemi = new THREE.HemisphereLight(0xffe9c2, 0x6a5238, 0.55);
scene.add(hemi);

// PBR environment: a procedural warm sky->ground gradient -> PMREM, so the new MeshStandard/
// MeshPhysical chassis (metal + glass) get soft realistic reflections. Offline (canvas only).
(function buildEnvironment() {
  try {
    const cnv = document.createElement('canvas');
    cnv.width = 16; cnv.height = 128;
    const cx = cnv.getContext('2d');
    const grad = cx.createLinearGradient(0, 0, 0, 128);
    grad.addColorStop(0.0, '#fff3d6'); // warm sky
    grad.addColorStop(0.5, '#e9d3a0');
    grad.addColorStop(1.0, '#5a5238'); // clay ground
    cx.fillStyle = grad; cx.fillRect(0, 0, 16, 128);
    const tex = new THREE.CanvasTexture(cnv);
    tex.mapping = THREE.EquirectangularReflectionMapping;
    const pmrem = new THREE.PMREMGenerator(renderer);
    scene.environment = pmrem.fromEquirectangular(tex).texture;
    tex.dispose(); pmrem.dispose();
  } catch (e) { /* env is a nicety; the scene renders without it */ }
})();
renderer.toneMapping = THREE.ACESFilmicToneMapping; // filmic grade flatters PBR metal/glass
renderer.toneMappingExposure = 1.05;

// Ground plane: a warm green-clay commons.
const ground = new THREE.Mesh(
  new THREE.CircleGeometry(40, 48),
  new THREE.MeshLambertMaterial({ color: 0x7e8c52, flatShading: true }),
);
ground.rotation.x = -Math.PI / 2;
scene.add(ground);

// A subtle path ring where the spokes sit (drawn as a thin torus on the ground).
let pathRing = null;

// ---- state ----
const houseGroups = new Map(); // id -> THREE.Group
const residentGroups = new Map(); // id -> THREE.Group (legacy door packs)
let liveFigures = null;           // active + needs_help agents standing on the central square, grouped by project
let focusDoorMarker = null;       // floating label shown on a house door when a resting agent is selected
let lastResidentsSig = null;      // signature of the live roster + houses, to skip needless updates
let lastAgentsCounts = null;      // exact counts from /api/agents matching the Agents page
let residentsMountCount = 0;
const disposedTotals = { geometries: 0, materials: 0, textures: 0 };
function trackDispose(obj) {
  const stats = disposeObject(obj);
  disposedTotals.geometries += stats.geometries;
  disposedTotals.materials += stats.materials;
  disposedTotals.textures += stats.textures;
  return stats;
}
let hubGroup = null;              // the hub house group (the agents' office + the jumbotron)
let screenCtl = null;            // the hub laptop's live jumbotron (chief broadcasts)
const skyGroup = new THREE.Group();
// Ember's message-arcs: a bb post arcs from the sender's figure up to the town beacon.
const arcsGroup = new THREE.Group();
scene.add(arcsGroup);
const arcs = [];                  // live arc records {g,curve,dot,line,lbl,born,dur}
const ARC_HEX = { claude: 0xd9923e, codex: 0x5fa86a, hermes: 0x9a6bd0, gemini: 0x5b86d4 };
const BEACON = new THREE.Vector3(0, 4.6, 0); // the town board: above the hub commons
scene.add(skyGroup);
// SESSION MOBILITY: the soul layer. Each cloud agent gets a soul orb (its open-session) it can
// migrate between the hardware it lives on — a local house (the chassisA/hub) and the ember
// cloud circle — rendered as teleport/walk/fly. wireEmber registers the cohort souls + the
// 'ember' anchor; here we register the 'hub' anchor (the local host machine) once it's built.
const sessionMobility = wireSessionMobility({ THREE, scene });
const raycaster = new THREE.Raycaster();
const pointer = new THREE.Vector2();
let pollTimer = null;
let lastWeatherFlips = 0;

// ---- TOWN layout: the Fable statue anchors a public square; boxes claim PLOTS on the streets
// around it (phyllotaxis-snapped-to-spokes, deterministic + pinned, so the town grows outward
// without re-shuffling). The hub laptop gets plot 0 (the prominent corner = the agents' office).
const plotPins = new Map(); // id -> pinned plot index (stable across reloads + box churn)
let plazaGroup = null;

function plotIndexFor(id, houses) {
  if (plotPins.has(id)) return plotPins.get(id);
  // pin by nodes.toml order (server houses[] order), hub first -> plot 0
  const ordered = houses.map((h) => h.id);
  const idx = ordered.indexOf(id);
  plotPins.set(id, idx < 0 ? plotPins.size : idx);
  return plotPins.get(id);
}

// Draw the Burning-Man street grid: the Man's plaza + concentric ARC streets (Esplanade outward)
// + radial AVENUES across the keyhole fan. Grid expands with the city (streetPlan derives extent).
const STREET_Y = 0.02;
function drawPlaza(plotCount) {
  if (plazaGroup) { scene.remove(plazaGroup); }
  plazaGroup = new THREE.Group();
  const roadMat = new THREE.MeshStandardMaterial({ color: 0x8f8252, roughness: 1, metalness: 0 });
  // the Man's plaza: a warm flagstone disc at the center.
  const disc = new THREE.Mesh(
    new THREE.CircleGeometry(PLAZA_R - 1, 56),
    new THREE.MeshStandardMaterial({ color: 0x9a8c5e, roughness: 0.95, metalness: 0 }),
  );
  disc.rotation.x = -Math.PI / 2; disc.position.y = 0.012;
  plazaGroup.add(disc);

  const plan = streetPlan(plotCount);
  // ARC streets (Esplanade + each ring) — a thin flat annulus per ring across the fan.
  // RingGeometry lives in the XY plane (theta = atan2(y,x)); rotate.x=-PI/2 maps it to XZ where
  // our plotSlot uses theta = atan2(z,x). The x=-PI/2 rotation flips y->z so a RingGeometry built
  // at thetaStart renders at the SAME world angle our buildings use — verified by eye.
  plan.arcs.forEach((a) => {
    const ring = new THREE.Mesh(
      new THREE.RingGeometry(a.radius - 0.7, a.radius + 0.7, 96, 1, a.thetaStart, a.thetaLength),
      roadMat,
    );
    ring.rotation.x = -Math.PI / 2; ring.position.y = STREET_Y;
    plazaGroup.add(ring);
  });
  // RADIAL avenues — a flat strip from the plaza out to the city edge along each radial.
  plan.avenues.forEach((av) => {
    const len = av.rOuter - av.rInner;
    const strip = new THREE.Mesh(new THREE.PlaneGeometry(1.4, len), roadMat);
    strip.rotation.x = -Math.PI / 2;
    strip.rotation.z = -av.theta + Math.PI / 2;
    const mid = av.rInner + len / 2;
    strip.position.set(Math.cos(av.theta) * mid, STREET_Y, Math.sin(av.theta) * mid);
    plazaGroup.add(strip);
  });
  scene.add(plazaGroup);
}

// ---- CLAIMABLE PLOTS + the FABRIC compound cue ------------------------------------------
// operator's boxes (his fabric) now CLUSTER (contiguous radials, townlayout.js) — we draw a warm
// "your fabric" pad + banner over them. The next open radials around the square render as
// COOL, hoverable, clickable "available — claim" lots: bring a box online (Tailscale /
// ember) and it lands on one as a neighbour. Friends & family welcome.
let claimGroup = null;
const claimPads = [];      // {group, ring, plus, label, index, baseOp}
let fabricGroup = null;
let hoveredPad = null;
let CLAIM_OFF = !!getPass();

let READ_ONLY = false;
function applyReadOnly() {
  if (READ_ONLY) return;
  READ_ONLY = true;
  CLAIM_OFF = true;
  window.__commonsReadOnly = true; // chat.js/book.js read this too
  ['chat-toggle', 'me-btn', 'search-box'].forEach((id) => {
    const el = document.getElementById(id);
    if (el) el.style.display = 'none';
  });
  _syncGuideChatHint(); // the guide's 'click an agent to chat' hint lies here too
}

function padLabel(text, warm) {
  const cv = document.createElement('canvas'); cv.width = 256; cv.height = 64;
  const x = cv.getContext('2d'); x.clearRect(0, 0, 256, 64);
  x.fillStyle = warm ? 'rgba(46,32,16,0.86)' : 'rgba(18,38,52,0.84)';
  roundRectV(x, 16, 12, 224, 40, 11); x.fill();
  x.strokeStyle = warm ? 'rgba(231,183,95,0.75)' : 'rgba(120,200,255,0.7)'; x.lineWidth = 2;
  roundRectV(x, 16, 12, 224, 40, 11); x.stroke();
  x.font = '600 22px system-ui, sans-serif'; x.textAlign = 'center'; x.textBaseline = 'middle';
  x.fillStyle = warm ? '#ffe7a3' : '#bfe3ff';
  x.fillText(text, 128, 33);
  const tex = new THREE.CanvasTexture(cv); tex.needsUpdate = true;
  const sp = new THREE.Sprite(new THREE.SpriteMaterial({ map: tex, transparent: true, depthTest: false }));
  sp.scale.set(2.4, 0.6, 1); sp.renderOrder = 12;
  return sp;
}

function buildClaimPad(slot, i, reserved) {
  const g = new THREE.Group(); g.name = `claim:${i}`; g.position.set(slot.x, 0, slot.z);
  // cool teal = an open lot; warm amber = reserved for a named friend (waiting for their beacon).
  const cool = !reserved;
  const ringMat = new THREE.MeshStandardMaterial({
    color: cool ? 0x2f5f7a : 0x7a5a2f, emissive: cool ? 0x1d4a63 : 0x6a4a18, emissiveIntensity: 0.5,
    roughness: 0.9, metalness: 0, transparent: true, opacity: 0.3, depthWrite: false,
  });
  const ring = new THREE.Mesh(new THREE.RingGeometry(1.5, 1.95, 40), ringMat);
  ring.rotation.x = -Math.PI / 2; ring.position.y = 0.03; g.add(ring);
  const disc = new THREE.Mesh(
    new THREE.CircleGeometry(1.5, 32),
    new THREE.MeshStandardMaterial({ color: cool ? 0x16313f : 0x2e2415, transparent: true, opacity: 0.15, depthWrite: false, roughness: 1 }),
  );
  disc.rotation.x = -Math.PI / 2; disc.position.y = 0.025; g.add(disc);
  // a floating "+" beacon (two emissive bars) + the label
  const plusMat = new THREE.MeshStandardMaterial({ color: 0x0a1a22, emissive: cool ? 0x4fd0ff : 0xffcf6a, emissiveIntensity: 1.1 });
  const plus = new THREE.Group();
  plus.add(new THREE.Mesh(new THREE.BoxGeometry(0.5, 0.1, 0.1), plusMat));
  plus.add(new THREE.Mesh(new THREE.BoxGeometry(0.1, 0.5, 0.1), plusMat));
  plus.position.set(0, 0.8, 0); g.add(plus);
  const text = reserved ? `reserved · ${String(reserved).slice(0, 18)}` : 'available · claim';
  const label = (CLAIM_OFF && !reserved) ? null : padLabel(text, !cool);
  if (label) { label.position.set(0, 1.5, 0); g.add(label); }
  g.traverse((o) => { o.userData.claimIndex = i; });
  return { group: g, ring, plus, label, index: i, baseOp: 0.3, reserved: reserved || null };
}

// occupied = current house count (incl. live remote neighbours); pending = world.claims
// (reserved-but-not-yet-beaconing). Reserved pads sit on the plots incoming friends will land
// on (so when a friend beacons in, the house fades in right where their pad was), then the open
// lots follow. Each plot stays PINNED, so the city grows outward without reshuffling.
function renderClaims(occupied, pending) {
  if (claimGroup) scene.remove(claimGroup);
  hoveredPad = null;
  claimGroup = new THREE.Group(); claimGroup.name = 'claims'; claimPads.length = 0;
  const pend = Array.isArray(pending) ? pending : [];
  let idx = occupied;
  pend.forEach((c) => {
    const pad = buildClaimPad(plotSlot(idx), idx, c.label || 'a friend');
    claimGroup.add(pad.group); claimPads.push(pad); idx += 1;
  });
  const K = 6; // open lots beyond the reserved ones
  for (let k = 0; k < K; k++) {
    const pad = buildClaimPad(plotSlot(idx), idx, null);
    claimGroup.add(pad.group); claimPads.push(pad); idx += 1;
  }
  scene.add(claimGroup);
}

// The warm "YOUR FABRIC" cue covers only the OPERATOR's own boxes (hub+spokes) — remote
// neighbours get their own plots around the square, not inside the fabric ring.
function drawFabricCue(houses) {
  if (fabricGroup) scene.remove(fabricGroup);
  if (!houses.length) return;
  let cx = 0, cz = 0;
  const pts = houses.map((h) => plotSlot(plotIndexFor(h.id, houses)));
  pts.forEach((s) => { cx += s.x; cz += s.z; });
  cx /= pts.length; cz /= pts.length;
  const maxR = Math.max(...pts.map((s) => Math.hypot(s.x - cx, s.z - cz))) + 3.2;
  fabricGroup = new THREE.Group(); fabricGroup.name = 'fabric-cue';
  const pad = new THREE.Mesh(
    new THREE.CircleGeometry(maxR, 56),
    new THREE.MeshStandardMaterial({ color: 0x8a6a3a, emissive: 0x3a2a12, emissiveIntensity: 0.22, transparent: true, opacity: 0.16, depthWrite: false, roughness: 1 }),
  );
  pad.rotation.x = -Math.PI / 2; pad.position.set(cx, 0.016, cz); fabricGroup.add(pad);
  const banner = padLabel('▣ YOUR FABRIC', true);
  banner.scale.set(3.0, 0.75, 1); banner.position.set(cx, 5.5, cz); fabricGroup.add(banner);
  scene.add(fabricGroup);
}

function _claimCardEl() {
  let el = document.getElementById('claim-card');
  if (!el) {
    el = document.createElement('div'); el.id = 'claim-card';
    el.style.cssText = 'position:fixed;top:50%;left:50%;transform:translate(-50%,-50%);z-index:40;'
      + 'background:rgba(16,28,40,0.97);color:#dbeeff;border:1px solid #3a6ea5;border-radius:14px;'
      + 'padding:20px 24px;max-width:420px;font:14px/1.5 system-ui;box-shadow:0 12px 48px rgba(0,0,0,0.5)';
    document.body.appendChild(el);
  }
  el.style.display = 'block';
  return el;
}
const _esc = (s) => String(s).replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[c]));

function showClaimCard(i, reserved) {
  if (CLAIM_OFF) return; // claim is off for this visitor — the window never opens
  const el = _claimCardEl();
  const closeBtn = '<button id="claim-x" style="margin-top:14px;background:#2a4a66;color:#cfe6ff;border:0;border-radius:8px;padding:7px 14px;cursor:pointer;font:13px system-ui">Close</button>';
  if (reserved) {
    el.innerHTML = `<div style="font-weight:600;font-size:16px;color:#ffd98a;margin-bottom:8px">⏳ Reserved for ${_esc(reserved)}</div>`
      + '<div>This plot is held for a friend. It lights up the moment their box <b>beacons in</b> — '
      + 'their house will rise here with a welcome arc. Until then, it waits.</div>' + closeBtn;
    document.getElementById('claim-x').onclick = () => { el.style.display = 'none'; };
    return;
  }
  // an open lot -> the claim FORM
  el.innerHTML = '<div style="font-weight:600;font-size:16px;color:#bfe3ff;margin-bottom:8px">＋ Claim this plot</div>'
    + '<div style="margin-bottom:10px">Give a friend or family box a home on the square. Name it, claim it, '
    + 'then run the beacon on that box (over Tailscale on your LAN or anywhere it can reach this server).</div>'
    + '<input id="claim-label" placeholder="name (e.g. Alice Laptop)" style="width:100%;box-sizing:border-box;margin-bottom:8px;background:#0e1a26;border:1px solid #3a6ea5;border-radius:8px;color:#dbeeff;padding:8px 10px;font:14px system-ui" />'
    + '<input id="claim-contact" placeholder="contact (optional)" style="width:100%;box-sizing:border-box;margin-bottom:10px;background:#0e1a26;border:1px solid #2a4a66;border-radius:8px;color:#dbeeff;padding:8px 10px;font:14px system-ui" />'
    + '<button id="claim-go" style="background:#2f7a4a;color:#eaffe9;border:0;border-radius:8px;padding:8px 16px;cursor:pointer;font:13px system-ui;font-weight:600">Claim plot</button>'
    + '<span id="claim-x" style="margin-left:10px;color:#8fb4d6;cursor:pointer;font-size:13px">Cancel</span>'
    + '<div id="claim-out" style="margin-top:12px"></div>';
  document.getElementById('claim-x').onclick = () => { el.style.display = 'none'; };
  document.getElementById('claim-go').onclick = async () => {
    const label = (document.getElementById('claim-label').value || '').trim();
    const contact = (document.getElementById('claim-contact').value || '').trim();
    const out = document.getElementById('claim-out');
    if (!label) { out.innerHTML = '<span style="color:#ff9a8a">a name is required</span>'; return; }
    out.textContent = 'claiming…';
    try {
      const r = await writeFetch('/api/plot/claim', { body: JSON.stringify({ label, contact }) });
      const j = await r.json();
      if (!r.ok || !j.ok) { out.innerHTML = `<span style="color:#ff9a8a">${_esc(j.error || ('HTTP ' + r.status))}</span>`; return; }
      // Use the SERVER-built one-liner (it embeds this box's REACHABLE address — tailscale/LAN —
      // not your browser's localhost, which a remote box can't reach). Falls back to origin only
      // if the server couldn't resolve an address.
      const oneLiner = j.join_cmd
        || `curl -s ${location.origin}/beacon.sh | sh -s -- ${location.origin} ${j.token} "${_esc(label)}"`;
      const usingLocalhost = /\/\/(localhost|127\.0\.0\.1)/.test(oneLiner);
      // Reachability is the #1 friction: the joiner must be able to REACH this server. Spell it out.
      let reach;
      if (j.bound_lan === false) {
        reach = `<div style="color:#ffcf6a;font-size:12px;margin:8px 0;padding:7px 9px;background:rgba(80,60,20,0.4);border:1px solid #7a5a2f;border-radius:8px">⚠ This server is bound to <b>localhost only</b> — a remote box can't reach it yet. Restart it with <code style="color:#ffe7a3">--lan</code> (binds your LAN + Tailscale), then re-open this card.</div>`;
      } else if (usingLocalhost) {
        reach = `<div style="color:#ffcf6a;font-size:12px;margin:8px 0">⚠ Couldn't detect a Tailscale/LAN address — the URL below is localhost. Set <code>COMMONS_PUBLIC_BASE</code> or run on a Tailscale box.</div>`;
      } else {
        const port = (j.base && j.base.split(':').pop()) || '8899';
        reach = `<div style="color:#8fd0a8;font-size:12px;margin:8px 0">Reachable at <b>${_esc(j.base || '')}</b>. The joiner must be able to reach it: on <b>your Tailscale net</b> — if they're on a <b>different tailnet</b>, either <b>share this node</b> with their account (admin console → Machines → Share) or run <code>tailscale funnel ${_esc(port)}</code> for a public URL — or your <b>LAN</b>.</div>`;
      }
      out.innerHTML = `<div style="color:#9be7a0;font-weight:600;margin-bottom:6px">✓ Plot claimed for ${_esc(label)}</div>`
        + `<div style="color:#bcd6ec;font-size:12.5px;margin-bottom:2px">Run this <b>one line</b> on that box. It beacons every 60s and the house rises here:</div>`
        + reach
        + `<textarea readonly style="width:100%;box-sizing:border-box;height:76px;background:#08131c;border:1px solid #2a4a66;border-radius:8px;color:#9fe6b6;font:11px/1.4 ui-monospace,monospace;padding:8px">${_esc(oneLiner)}</textarea>`
        + `<div style="color:#8fb4d6;font-size:12px;margin-top:6px">Its pad is now amber (reserved) — it goes live the moment the first beacon lands. Ctrl-C on the box to leave (it fades ~90s after).</div>`;
      refreshWorld(); // re-render so the new reserved pad shows immediately
    } catch (e) { out.innerHTML = `<span style="color:#ff9a8a">${_esc(String(e.message || e))}</span>`; }
  };
}

// ---- PEOPLE: humans (operator/friends/family) gathered by the Fable statue ------------------
let peopleGroup = null;
function layoutPeople(ppl) {
  if (peopleGroup) { scene.remove(peopleGroup); trackDispose(peopleGroup); peopleGroup = null; }
  const list = Array.isArray(ppl) ? ppl : [];
  if (!list.length) return;
  const records = list.map((p) => ({ agent: p.name, label: p.name, avatar: p.avatar || 'human', tint: p.tint, sessions: 0 }));
  peopleGroup = buildResidents(records, { facing: Math.PI, spread: 1.5 }); // face the statue
  peopleGroup.name = 'townsfolk';
  peopleGroup.position.set(0, 0, PLAZA_R - 2.6); // gathered at the open front of the plaza
  scene.add(peopleGroup);
}

// The in-world "me" picker: choose a name + avatar shape + tint + voice and join the square.
const _TINTS = ['#e7b75f', '#d9923e', '#5fa86a', '#9a6bd0', '#5b86d4', '#c85a54', '#46b3a3', '#cfd2d6'];
let _meVoice = null; // the viewer's chosen TTS voice name (used when their messages speak)
function localVoiceNames() {
  try {
    return (window.speechSynthesis ? speechSynthesis.getVoices() : [])
      .filter((v) => v.localService).map((v) => v.name).slice(0, 40);
  } catch (e) { return []; }
}
function showMePicker() {
  if (READ_ONLY) return; // joining the square writes /api/me — loopback page only
  let el = document.getElementById('me-card');
  if (!el) {
    el = document.createElement('div'); el.id = 'me-card';
    el.style.cssText = 'position:fixed;bottom:60px;left:50%;transform:translateX(-50%);z-index:41;'
      + 'background:rgba(28,22,16,0.97);color:#ffe7c4;border:1px solid #7a5a2f;border-radius:14px;'
      + 'padding:18px 22px;max-width:380px;font:14px/1.5 system-ui;box-shadow:0 12px 48px rgba(0,0,0,0.5)';
    document.body.appendChild(el);
  }
  const kinds = AVATAR_KINDS.map((k) => `<option value="${k}">${k}</option>`).join('');
  const voices = ['<option value="">(default voice)</option>']
    .concat(localVoiceNames().map((n) => `<option value="${n}">${n}</option>`)).join('');
  const swatches = _TINTS.map((c) => `<span class="me-sw" data-c="${c}" style="display:inline-block;width:22px;height:22px;border-radius:50%;background:${c};margin:2px;cursor:pointer;border:2px solid transparent"></span>`).join('');
  el.innerHTML = '<div style="font-weight:600;font-size:16px;color:#ffd98a;margin-bottom:8px">🧍 Join the square</div>'
    + '<div style="margin-bottom:8px;color:#e8d3b3;font-size:12.5px">Pick how you appear among the townsfolk by the Fable statue.</div>'
    + '<input id="me-name" placeholder="your name" maxlength="32" style="width:100%;box-sizing:border-box;margin-bottom:8px;background:#1a130c;border:1px solid #7a5a2f;border-radius:8px;color:#ffe7c4;padding:8px 10px;font:14px system-ui" />'
    + `<div style="margin-bottom:8px"><label style="font-size:12.5px;color:#cdb98f">shape </label><select id="me-avatar" style="background:#1a130c;border:1px solid #7a5a2f;border-radius:8px;color:#ffe7c4;padding:6px">${kinds}</select></div>`
    + `<div id="me-tints" style="margin-bottom:8px">${swatches}</div>`
    + `<div style="margin-bottom:12px"><label style="font-size:12.5px;color:#cdb98f">voice </label><select id="me-voice" style="background:#1a130c;border:1px solid #7a5a2f;border-radius:8px;color:#ffe7c4;padding:6px;max-width:220px">${voices}</select></div>`
    + '<button id="me-go" style="background:#2f7a4a;color:#eaffe9;border:0;border-radius:8px;padding:8px 16px;cursor:pointer;font:13px system-ui;font-weight:600">Join the square</button>'
    + '<span id="me-x" style="margin-left:10px;color:#cdb98f;cursor:pointer;font-size:13px">Cancel</span>'
    + '<div id="me-out" style="margin-top:10px"></div>';
  el.style.display = 'block';
  let tint = _TINTS[0];
  const marks = el.querySelectorAll('.me-sw');
  marks.forEach((s) => { if (s.dataset.c === tint) s.style.borderColor = '#fff'; s.onclick = () => { tint = s.dataset.c; marks.forEach((m) => { m.style.borderColor = m.dataset.c === tint ? '#fff' : 'transparent'; }); }; });
  document.getElementById('me-x').onclick = () => { el.style.display = 'none'; };
  document.getElementById('me-go').onclick = async () => {
    const name = (document.getElementById('me-name').value || '').trim();
    const avatar = document.getElementById('me-avatar').value;
    const voice = document.getElementById('me-voice').value;
    const out = document.getElementById('me-out');
    if (!name) { out.innerHTML = '<span style="color:#ff9a8a">a name is required</span>'; return; }
    out.textContent = 'joining…';
    try {
      const r = await writeFetch('/api/me', { body: JSON.stringify({ name, avatar, tint, voice }) });
      const j = await r.json();
      if (!r.ok || !j.ok) { out.innerHTML = `<span style="color:#ff9a8a">${_esc(j.error || ('HTTP ' + r.status))}</span>`; return; }
      _meVoice = voice || null;
      out.innerHTML = `<span style="color:#9be7a0">✓ welcome, ${_esc(name)} — you're by the statue</span>`;
      refreshWorld();
      setTimeout(() => { el.style.display = 'none'; }, 1400);
    } catch (e) { out.innerHTML = `<span style="color:#ff9a8a">${_esc(String(e.message || e))}</span>`; }
  };
}
function ensureMeButton() {
  if (document.getElementById('me-btn')) return;
  const b = document.createElement('button'); b.id = 'me-btn'; b.textContent = '🧍 me';
  b.title = 'join the square — pick your avatar';
  b.style.cssText = `position:${stagePos};bottom:16px;left:50%;transform:translateX(-50%);z-index:26;`
    + 'background:rgba(40,28,18,0.9);color:#ffe7a3;border:1px solid #7a5a2f;border-radius:18px;'
    + 'padding:7px 16px;cursor:pointer;font:13px system-ui;box-shadow:0 4px 16px rgba(0,0,0,0.4)';
  b.onclick = showMePicker;
  stage.appendChild(b);
}

function onPointerMove(ev) {
  if (ev.target !== renderer.domElement || !claimGroup) return;
  const rect = renderer.domElement.getBoundingClientRect();
  pointer.x = ((ev.clientX - rect.left) / rect.width) * 2 - 1;
  pointer.y = -((ev.clientY - rect.top) / rect.height) * 2 + 1;
  raycaster.setFromCamera(pointer, camera);
  let pad = null;
  if (!CLAIM_OFF) {
    const hits = raycaster.intersectObjects(claimGroup.children, true);
    if (hits.length) {
      let o = hits[0].object; while (o && o.userData.claimIndex == null) o = o.parent;
      if (o) pad = claimPads.find((p) => p.index === o.userData.claimIndex);
    }
  }
  if (pad !== hoveredPad) {
    if (hoveredPad) {
      hoveredPad.ring.material.opacity = hoveredPad.baseOp;
      if (hoveredPad.label) hoveredPad.label.scale.set(2.4, 0.6, 1);
    }
    hoveredPad = pad;
    if (pad) {
      pad.ring.material.opacity = 0.75;
      if (pad.label) pad.label.scale.set(2.8, 0.7, 1);
    }
  }
  // Cursor affordance for ANY clickable so you can tell what's interactive: a claim pad, a
  // live agent figure (-> chat), a statue (-> epitaph), or a house (-> panel).
  let clickable = !!pad;
  if (!clickable) {
    const t = []; houseGroups.forEach((g) => t.push(g));
    if (liveFigures) t.push(liveFigures);
    statueGroup.children.forEach((g) => t.push(g));
    const h2 = raycaster.intersectObjects(t, true);
    if (h2.length) {
      let o = h2[0].object;
      while (o && !o.userData.agent && !o.userData.session && !o.userData.houseId && !o.userData.statue) o = o.parent;
      clickable = !!o;
    }
  }
  renderer.domElement.style.cursor = clickable ? 'pointer' : '';
}

let _laidOutOnce = false;
let _userMovedCam = false;
let _framedHouses = false;
let _walkToken = 0;
controls.addEventListener('start', () => { _userMovedCam = true; _walkToken += 1; });

function clearFocusDoorMarker() {
  if (!focusDoorMarker) return;
  if (focusDoorMarker.parent) focusDoorMarker.parent.remove(focusDoorMarker);
  trackDispose(focusDoorMarker);
  focusDoorMarker = null;
}

function makeFocusDoorLabel(name, stateWord, houseId) {
  const c = document.createElement('canvas');
  c.width = 400; c.height = 96;
  const ctx = c.getContext('2d');
  ctx.clearRect(0, 0, 400, 96);
  ctx.fillStyle = 'rgba(24,30,48,0.95)';
  roundRectV(ctx, 8, 8, 384, 80, 16); ctx.fill();
  ctx.strokeStyle = 'rgba(255,231,163,0.92)'; ctx.lineWidth = 2.5;
  roundRectV(ctx, 8, 8, 384, 80, 16); ctx.stroke();
  ctx.textAlign = 'center'; ctx.textBaseline = 'middle';
  ctx.font = '700 24px system-ui, sans-serif';
  ctx.fillStyle = '#ffe7a3';
  ctx.fillText(String(name).slice(0, 24), 200, 34);
  ctx.font = '600 18px system-ui, sans-serif';
  ctx.fillStyle = '#c8d8f5';
  ctx.fillText(`${stateWord} · inside ${houseId}`.slice(0, 36), 200, 66);
  const tex = new THREE.CanvasTexture(c);
  tex.needsUpdate = true;
  const sp = new THREE.Sprite(new THREE.SpriteMaterial({ map: tex, transparent: true, depthTest: false }));
  sp.scale.set(2.3, 0.55, 1);
  sp.renderOrder = 14;
  sp.userData.focusAgent = name;
  return sp;
}

// Walk the camera smoothly to a chosen agent (standing on the square OR resting in its house)
// and pin its floating label.
function focusAgent(rawName) {
  const want = String(rawName || '').trim();
  if (!want) {
    selectVillageResident(null);
    setSquareSelectedAgent(null);
    clearFocusDoorMarker();
    layoutVillageTags(scene, camera);
    return false;
  }
  const rec = lastAgents.find((a) => (a.label || a.agent) === want)
    || lastAgents.find((a) => String(a.label || a.agent || '').toLowerCase() === want.toLowerCase());
  const exact = rec ? String(rec.label || rec.agent) : want;
  selectVillageResident(exact);
  setSquareSelectedAgent(exact);
  clearFocusDoorMarker();

  const figMap = liveFigures && liveFigures.userData && liveFigures.userData.figureByAgent;
  const fig = figMap && figMap.get(exact);
  if (fig) {
    const p = fig.getWorldPosition(new THREE.Vector3());
    const outLen = Math.hypot(p.x, p.z);
    const nx = outLen > 0.2 ? p.x / outLen : 0;
    const nz = outLen > 0.2 ? p.z / outLen : 1;
    const toTgt = { x: p.x, y: p.y + 0.9, z: p.z };
    const toCam = { x: p.x + nx * 3.8 + 1.4, y: p.y + 3.2, z: p.z + nz * 4.4 + 2.4 };
    layoutVillageTags(scene, camera);
    _userMovedCam = true;
    _tween(toTgt, toCam, 650);
    return true;
  }

  // Resting agent: walk to the front door of the house they live in and show their door focus tag.
  const boxName = rec && rec.box ? String(rec.box).trim().toLowerCase() : '';
  let house = null;
  houseGroups.forEach((g, id) => {
    if (!house && id.toLowerCase() === boxName) house = g;
  });
  if (!house) house = hubGroup || houseGroups.values().next().value || null;
  if (!house) return false;
  const hid = house.userData.houseId || 'house';
  const stateWord = (rec && (rec.state || rec.status)) || 'At rest';
  const marker = makeFocusDoorLabel(exact, stateWord, hid);
  const fz = house.userData.frontZ || (house.userData.chassis ? 2.4 : 1.4);
  marker.position.set(0, (house.userData.maxWallH || 2.0) + 0.35, fz + 0.35);
  house.add(marker);
  focusDoorMarker = marker;

  const doorWorld = new THREE.Vector3(0, 1.4, fz + 0.6).applyMatrix4(house.matrixWorld);
  const frontDir = new THREE.Vector3(0, 0, 1).applyQuaternion(house.quaternion).normalize();
  const toTgt = { x: doorWorld.x, y: 1.4, z: doorWorld.z };
  const toCam = { x: doorWorld.x + frontDir.x * 7.5, y: 4.8, z: doorWorld.z + frontDir.z * 7.5 };
  layoutVillageTags(scene, camera);
  _userMovedCam = true;
  _tween(toTgt, toCam, 650);
  return true;
}

function frameHousesInView() {
  if (_userMovedCam || !houseGroups.size) return;
  let minX = -7.5, maxX = 7.5, minZ = -7.5, maxZ = 7.5; // always include the central square
  houseGroups.forEach((g) => {
    minX = Math.min(minX, g.position.x - 2.6);
    maxX = Math.max(maxX, g.position.x + 2.6);
    minZ = Math.min(minZ, g.position.z - 2.2);
    maxZ = Math.max(maxZ, g.position.z + 3.4);
  });
  const cx = (minX + maxX) / 2;
  const cz = (minZ + maxZ) / 2;
  const halfW = Math.max(6.0, (maxX - minX) / 2);
  const halfH = 4.5;
  const vFov = (camera.fov * Math.PI) / 180;
  const hFov = 2 * Math.atan(Math.tan(vFov / 2) * Math.max(0.45, camera.aspect));
  const distW = halfW / Math.tan(hFov / 2);
  const distH = halfH / Math.tan(vFov / 2);
  const dist = THREE.MathUtils.clamp(Math.max(distW, distH) * 1.18, 16.5, 42);
  controls.target.set(cx, 1.2, cz + 0.5);
  camera.position.set(cx, 2.2 + dist * 0.46, cz + dist * 0.92);
  controls.update();
  _framedHouses = true;
}

function layoutHouses(houses, claims) {
  const present = new Set();
  const arrivals = []; // newly-appeared REMOTE neighbours -> a join ceremony (after layout)
  houses.forEach((h) => {
    present.add(h.id);
    let g = houseGroups.get(h.id);
    if (!g) {
      g = buildHouse(h);
      houseGroups.set(h.id, g);
      scene.add(g);
      if (h.kind === 'remote') arrivals.push(g); // a friend's box just beaconed in
    } else {
      applyVitals(g, h.vitals);
    }
    const slot = plotSlot(plotIndexFor(h.id, houses));
    g.position.set(slot.x, 0, slot.z);
    g.rotation.y = slot.rot; // face the plaza
    if (h.kind === 'hub') hubGroup = g; // remember for the office + screen
  });
  drawPlaza(houses.length);
  drawFabricCue(houses.filter((h) => h.kind === 'hub' || h.kind === 'spoke')); // operator boxes only
  renderClaims(houses.length, claims); // reserved (amber) + open (teal) lots around the square
  if (!_framedHouses && houseGroups.size) frameHousesInView();

  // Register each physical machine as a soul-migration anchor: 'hub' = the local host (the box
  // serve.py runs on — e.g. the chassisA), plus every house by id. A cloud agent's soul can fly
  // HOME to any of these (and back to 'ember'). Idempotent — overwrites with the live position.
  try {
    houses.forEach((h) => {
      const g = houseGroups.get(h.id);
      if (!g) return;
      const w = g.getWorldPosition(new THREE.Vector3()); w.y += 2.4;
      sessionMobility.setAnchor(h.id, w, g, h.id);
      if (h.kind === 'hub') sessionMobility.setAnchor('hub', w, g, `${h.id} (this machine)`);
    });
  } catch (e) { /* anchors are a nicety; never block layout */ }

  // Remove houses no longer present. A REMOTE neighbour going quiet fades out gracefully (a
  // gentle goodbye, mirroring the join); local boxes just leave.
  for (const [id, g] of houseGroups) {
    if (!present.has(id)) {
      houseGroups.delete(id);
      const oldRes = residentGroups.get(id);
      if (oldRes) {
        g.remove(oldRes);
        trackDispose(oldRes);
        residentGroups.delete(id);
      }
      if (g.userData.kind === 'remote') departCeremony(g);
      else scene.remove(g);
    }
  }
  // Join ceremony for friends who arrived THIS poll (not on the very first paint).
  if (_laidOutOnce) arrivals.forEach((g) => joinCeremony(g, g.userData.houseId));
  _laidOutOnce = true;
}

// A neighbour's beacon went quiet: shrink the house away over ~0.8s, then remove it. A soft
// goodbye instead of a hard vanish (mirrors joinCeremony).
function departCeremony(g) {
  const t0 = clock.getElapsedTime();
  const shrink = () => {
    const t = Math.min(1, (clock.getElapsedTime() - t0) / 0.8);
    const e = Math.pow(1 - t, 2);
    g.scale.setScalar(Math.max(0.001, e));
    if (t < 1) requestAnimationFrame(shrink);
    else scene.remove(g);
  };
  requestAnimationFrame(shrink);
}

// A friend's box just came online: grow the house in from nothing + a green welcome arc to the
// town beacon. Makes "someone moved in" a felt moment, not a silent diff.
function joinCeremony(g, label) {
  const t0 = clock.getElapsedTime();
  const grow = () => {
    const t = Math.min(1, (clock.getElapsedTime() - t0) / 0.9);
    const e = 1 - Math.pow(1 - t, 3); // easeOutCubic
    g.scale.setScalar(0.02 + e * 0.98);
    if (t < 1) requestAnimationFrame(grow);
    else g.scale.setScalar(1);
  };
  g.scale.setScalar(0.02);
  requestAnimationFrame(grow);
  const p = g.position.clone(); p.y = 1.2;
  try { spawnArc(p, BEACON, 0x9be7a0, `welcome ${label}`); } catch (e) { /* arc is a nicety */ }
}

// ---- residents: dog-spirits gathered at each house's door (doc-27, residents.js) ----
// Loaded once per house (residents change rarely, like statues). /api/house/:id carries
// the residents[] array; the dogs are added as a child of the house group so they inherit
// its position + rotation (the door faces +Z, where buildResidents clusters them).
async function loadResidentsFor(houseId, houseGroup) {
  if (residentGroups.has(houseId)) return; // already populated
  let data;
  try { data = await fetchJSON(API.house(houseId), `/api/house/${houseId}`); }
  catch (e) { return; } // residents are best-effort; never block the village
  const pack = buildResidents(data.residents || [], { facing: 0, spread: 0.95 });
  if (!pack.userData.count) return; // empty house: no dogs, no empty group on the lawn
  const frontZ = houseGroup.userData.frontZ || 1.2;
  pack.position.set(0, 0, frontZ + 0.55); // just outside the door
  houseGroup.add(pack);
  residentGroups.set(houseId, pack);
  applyPresence(lastPresence); // light up anyone already working when this house loads
}

let _rosterNote = null;
function rosterNote(text) {
  if (!_rosterNote) {
    _rosterNote = document.createElement('div');
    _rosterNote.id = 'roster-note';
    stage.appendChild(_rosterNote);
  }
  if (text) {
    _rosterNote.textContent = text;
    _rosterNote.classList.remove('hidden');
  } else {
    _rosterNote.classList.add('hidden');
  }
}
let lastAgents = [];
let lastSquare = null;
let lastOverflow = { total: 0, byHouse: {} };

function updateHudOverflow() {
  const title = document.getElementById('hud-title');
  if (!title) return;
  let el = document.getElementById('hud-overflow');
  if (!el) {
    el = document.createElement('small');
    el.id = 'hud-overflow';
    title.appendChild(el);
  }
  if (lastOverflow.total > 0) {
    el.textContent = `· +${lastOverflow.total} more`;
    const parts = Object.entries(lastOverflow.byHouse).map(([id, n]) => `${id}: +${n} more`);
    el.title = parts.join(', ');
    el.classList.remove('hidden');
  } else {
    el.textContent = '';
    el.title = '';
    el.classList.add('hidden');
  }
}

function updateHousesOccupancyFromAgents(agents) {
  const counts = new Map();
  const lookup = new Map();
  houseGroups.forEach((g, id) => {
    counts.set(id, { resting: 0, active: 0, help: 0 });
    lookup.set(id.toLowerCase(), id);
  });
  const hubId = hubGroup ? hubGroup.userData.houseId : (houseGroups.keys().next().value || null);
  for (const a of agents) {
    const rawBox = String(a.box || '').trim().toLowerCase();
    const targetId = lookup.get(rawBox) || hubId;
    if (!targetId || !counts.has(targetId)) continue;
    const c = counts.get(targetId);
    if (a.needs_help === true || a.blocked === true) c.help += 1;
    else if (a.resting === true) c.resting += 1;
    else if (a.active === true || a.awake === true) c.active += 1;
    else c.resting += 1;
  }
  houseGroups.forEach((g, id) => {
    const old = residentGroups.get(id);
    if (old) {
      g.remove(old);
      trackDispose(old);
      residentGroups.delete(id);
    }
    const c = counts.get(id) || { resting: 0, active: 0, help: 0 };
    updateHouseOccupancy(g, c.resting, c.active, c.help);
  });
  lastOverflow = { total: 0, byHouse: {} };
  updateHudOverflow();
}

async function loadLiveAgents() {
  let doc;
  try { doc = await fetchJSON('/api/agents', '/api/agents'); }
  catch (e) { return; } // best-effort; the rest of the village is unaffected
  const r = doc.roster || {};
  if (r.stale) {
    const when = r.as_of
      ? new Date(r.as_of * 1000).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })
      : null;
    rosterNote(when ? `roster not read since ${when}` : 'roster not read — seat facts unavailable');
  } else {
    rosterNote(null);
  }
  const agents = doc.agents || [];
  lastAgents = agents;
  lastAgentsCounts = doc.counts || null;
  const houseSig = Array.from(houseGroups.keys()).sort().join(',');
  const sig = `${houseSig}::square::` + agents
    .map((a) => `${a.label}:${a.state || a.status}:${a.active ? 1 : 0}:${a.needs_help ? 1 : 0}:${a.resting ? 1 : 0}:${a.project || a.workspace || ''}:${a.box || ''}:${a.face || ''}:${a.avatar || ''}:${a.tint || ''}:${a.session || ''}`)
    .sort()
    .join('|');
  if (sig === lastResidentsSig) {
    renderSquare(lastSquare, lastAgents, { counts: lastAgentsCounts });
    return;
  }
  lastResidentsSig = sig;
  residentsMountCount += 1;
  if (liveFigures) { scene.remove(liveFigures); trackDispose(liveFigures); liveFigures = null; }
  liveFigures = buildSquareCrowd(agents);
  scene.add(liveFigures);
  updateHousesOccupancyFromAgents(agents);
  applyPresence(lastPresence);
  layoutVillageTags(scene, camera);
  renderSquare(lastSquare, lastAgents, { counts: lastAgentsCounts });
}

// A bb post -> a brief arc from the sender's courtyard figure up to the town beacon, labeled
// with the intent, harness-tinted. Skips senders that aren't a live figure (e.g. tools/humans).
function harnessHex(sender) {
  const s = String(sender || '').toLowerCase();
  for (const h of ['codex', 'claude', 'hermes', 'gemini']) if (s.includes(h)) return ARC_HEX[h];
  return 0xe7b75f;
}
function handleMsgArc(ev) {
  if (!liveFigures) return;
  // figures now nest under per-workspace desk clusters -> traverse to find the sender.
  let fig = null;
  liveFigures.traverse((o) => {
    if (!fig && o.userData && o.userData.agent === ev.sender && o.userData.session) fig = o;
  });
  if (!fig) return; // sender has no figure (a tool/human/non-pane) — nothing to arc from
  const from = fig.getWorldPosition(new THREE.Vector3());
  from.y += 0.6;
  spawnArc(from, BEACON.clone(), harnessHex(ev.sender), ev.intent || ev.conv || 'post');
}
function spawnArc(from, to, colorHex, label) {
  const mid = from.clone().add(to).multiplyScalar(0.5);
  mid.y += 1.6 + from.distanceTo(to) * 0.12;
  const curve = new THREE.QuadraticBezierCurve3(from, mid, to);
  const g = new THREE.Group();
  const line = new THREE.Line(
    new THREE.BufferGeometry().setFromPoints(curve.getPoints(24)),
    new THREE.LineBasicMaterial({ color: colorHex, transparent: true, opacity: 0 }),
  );
  g.add(line);
  const dot = new THREE.Mesh(
    new THREE.SphereGeometry(0.1, 8, 8),
    new THREE.MeshBasicMaterial({ color: colorHex, transparent: true, opacity: 0 }),
  );
  g.add(dot);
  const lbl = makeLabel(String(label).slice(0, 22), false);
  lbl.position.copy(mid); lbl.material.opacity = 0;
  g.add(lbl);
  arcsGroup.add(g);
  if (arcs.length > 40) { const old = arcs.shift(); arcsGroup.remove(old.g); } // hard cap
  arcs.push({ g, curve, dot, line, lbl, born: clock.getElapsedTime(), dur: 2.6 });
}

// ---- sky islands: remote/tailnet-only peers float above. Empty sky => nothing. ----
function layoutSky(sky) {
  // Clear old islands.
  while (skyGroup.children.length) {
    const c = skyGroup.children.pop();
    skyGroup.remove(c);
  }
  if (!sky || !sky.length) return; // empty sky => no islands

  sky.forEach((peer, i) => {
    const island = new THREE.Group();
    // Floating slab (box) + a tiny house cone on top.
    const slab = new THREE.Mesh(
      new THREE.BoxGeometry(2.4, 0.5, 2.4),
      new THREE.MeshLambertMaterial({ color: 0x6a78a0, flatShading: true }),
    );
    island.add(slab);
    const hut = new THREE.Mesh(
      new THREE.ConeGeometry(0.9, 1.1, 4),
      new THREE.MeshLambertMaterial({ color: 0x8fa0c8, flatShading: true }),
    );
    hut.position.y = 0.8; hut.rotation.y = Math.PI / 4;
    island.add(hut);
    const a = (i / sky.length) * Math.PI * 2;
    const r = 16;
    island.position.set(Math.cos(a) * r, 13 + (i % 3) * 1.4, Math.sin(a) * r);
    island.userData.bob = Math.random() * Math.PI * 2;
    island.userData.peerId = peer.id;
    skyGroup.add(island);
  });
}

// ---- DAY/NIGHT + weather compose into one sky -------------------------------------------
// The town lives on the operator's wall clock: a sun arcs across the day, the sky shifts
// warm-haze -> golden dusk -> deep indigo night, the lights dim, and the boxes' LEDs/screens
// pop against the dark. Weather (model-flips) tints whatever the time-of-day base is.
let _weatherT = 0;                         // 0 clear .. 1 turbulent (from applyWeather)
let _forcedHour = null;                     // debug: pin the clock (via __commons.setHour)
let _dayBase = new THREE.Color(0xf0d9a8);  // time-of-day sky color (composed with weather)
let _nightT = 0;                            // 0 full day .. 1 full night (houses glow at night)
const _STORM = new THREE.Color(0xb9aec0);

function composeSky() {
  // weather hazes + cools whatever the daylight base is; fog tightens with turbulence.
  const c = _dayBase.clone().lerp(_STORM, _weatherT * 0.7);
  scene.background.copy(c);
  scene.fog.color.copy(c);
  scene.fog.near = (26 - _weatherT * 8) - _nightT * 4;   // night closes in a touch
  scene.fog.far = (64 - _weatherT * 14) - _nightT * 10;
}

function applyWeather(weather) {
  const flips = (weather && weather.recent_flips) || 0;
  lastWeatherFlips = flips;
  _weatherT = Math.min(1, flips / 6);
  composeSky();
}

const _SKY_NIGHT = new THREE.Color(0x161a30);
const _SKY_DUSK = new THREE.Color(0xe7975a);
const _SKY_DAY = new THREE.Color(0xf0d9a8);
const _SUN_DAY = new THREE.Color(0xfff0d0);
const _SUN_DUSK = new THREE.Color(0xff9442);
const _SUN_MOON = new THREE.Color(0x9fb4e6);

// ---- night magic: a starfield + moon that fade in at night, fireflies that drift at dusk ----
let _stars = null, _moon = null, _fireflies = null;
function buildNightMagic() {
  const N = 700, sp = new Float32Array(N * 3);
  for (let i = 0; i < N; i++) {
    const r = 58, th = Math.random() * Math.PI * 2, ph = Math.acos(Math.random() * 0.92 + 0.04);
    sp[i * 3] = r * Math.sin(ph) * Math.cos(th); sp[i * 3 + 1] = r * Math.cos(ph) + 6; sp[i * 3 + 2] = r * Math.sin(ph) * Math.sin(th);
  }
  const sg = new THREE.BufferGeometry(); sg.setAttribute('position', new THREE.BufferAttribute(sp, 3));
  _stars = new THREE.Points(sg, new THREE.PointsMaterial({ color: 0xfff0d6, size: 0.4, sizeAttenuation: true, transparent: true, opacity: 0, depthWrite: false }));
  scene.add(_stars);
  _moon = new THREE.Mesh(new THREE.SphereGeometry(2.1, 18, 16), new THREE.MeshBasicMaterial({ color: 0xe8eeff, transparent: true, opacity: 0, fog: false }));
  scene.add(_moon);
  const F = 48, fp = new Float32Array(F * 3);
  for (let i = 0; i < F; i++) { const a = Math.random() * Math.PI * 2, rr = 5 + Math.random() * 24; fp[i * 3] = Math.cos(a) * rr; fp[i * 3 + 1] = 0.5 + Math.random() * 2.6; fp[i * 3 + 2] = Math.sin(a) * rr; }
  const fg = new THREE.BufferGeometry(); fg.setAttribute('position', new THREE.BufferAttribute(fp, 3));
  _fireflies = new THREE.Points(fg, new THREE.PointsMaterial({ color: 0xffe79a, size: 0.2, sizeAttenuation: true, transparent: true, opacity: 0, depthWrite: false }));
  _fireflies.userData.base = fp.slice();
  scene.add(_fireflies);
}
function updateNightMagic() {
  if (_stars) _stars.material.opacity = _nightT * 0.9;
  if (_moon) { _moon.material.opacity = _nightT * 0.95; _moon.position.set(-key.position.x * 1.4, Math.max(8, 30 - key.position.y), -key.position.z * 1.4); }
  if (_fireflies) _fireflies.material.opacity = Math.max(0, _nightT - 0.25) * 1.1;
}

// Drive the lights + sky base from the local clock. Cheap; called on a throttle in animate().
function applyDaylight(forceH) {
  const d = new Date();
  const h = forceH != null ? forceH : d.getHours() + d.getMinutes() / 60;  // 0..24 local
  const theta = ((h - 6) / 12) * Math.PI;                 // 0 at 6h (E), PI at 18h (W)
  const elev = Math.sin(theta);                           // -1..1; >0 above horizon
  const day = THREE.MathUtils.clamp(elev * 1.6 + 0.32, 0, 1); // smooth dawn/dusk ramp
  _nightT = 1 - day;

  // sun/moon position on an east->west arc, kept above the floor so shadows read sane.
  key.position.set(-Math.cos(theta) * 22, Math.max(elev, -0.15) * 24 + 2, 9);
  key.intensity = 0.42 + day * 0.72;
  // colour: golden at the horizon, white-warm at noon, cool moonlight at night.
  const horizonish = 1 - THREE.MathUtils.clamp(elev / 0.55, 0, 1); // 1 near horizon, 0 high
  if (day > 0.06) key.color.copy(_SUN_DUSK).lerp(_SUN_DAY, 1 - horizonish);
  else key.color.copy(_SUN_MOON);
  ambient.intensity = 0.48 + day * 0.60;
  hemi.intensity = 0.30 + day * 0.36;
  fill.intensity = 0.22 + day * 0.22;

  // sky base: night indigo -> golden dusk band near the horizon -> warm day haze.
  if (elev > 0.16) _dayBase = _SKY_DUSK.clone().lerp(_SKY_DAY, THREE.MathUtils.clamp((elev - 0.16) / 0.6, 0, 1));
  else if (elev > -0.12) _dayBase = _SKY_NIGHT.clone().lerp(_SKY_DUSK, (elev + 0.12) / 0.28);
  else _dayBase = _SKY_NIGHT.clone();
  composeSky();
  updateNightMagic(); // stars/moon/fireflies fade with the night
}

// ---- data ----
async function fetchJSON(url, sourceName) {
  let res;
  try {
    res = await fetch(url, { cache: 'no-store' });
  } catch (e) {
    throw new Error(`${sourceName}: network error reaching ${url} (${e.message})`);
  }
  if (!res.ok) {
    // Surface the server's loud error body if present (it names the failing source).
    let detail = '';
    try { const j = await res.json(); detail = j.error || j.message || ''; }
    catch (_) { detail = await res.text().catch(() => ''); }
    throw new Error(`${sourceName}: HTTP ${res.status}${detail ? ' — ' + detail : ''}`);
  }
  return res.json();
}

async function refreshWorld() {
  let world;
  try {
    world = await fetchJSON(API.world, '/api/world');
  } catch (e) {
    showError(String(e.message || e));
    return; // keep the last good village on screen; ribbon tells the story
  }
  clearError();
  if (world.readonly) applyReadOnly(); // before layoutHouses -> renderClaims reads CLAIM_OFF

  const houses = world.houses || [];
  if (!houses.length) {
    showError('/api/world returned no houses — geography source (nodes.toml) may be empty');
  }
  layoutHouses(houses, world.claims || []);
  loadLiveAgents();  // the live agents at their workspace desks on the hub-laptop office floor
  // The hub laptop's screen = the town jumbotron: wire it once, feed it the broadcasts each poll.
  if (!screenCtl && hubGroup && hubGroup.userData.chassis
      && hubGroup.userData.chassis.userData.screen) {
    try { screenCtl = wireScreen(hubGroup.userData.chassis.userData.screen.mat, THREE); }
    catch (e) { /* screen is a nicety; never block the village */ }
  }
  if (screenCtl && world.square) { try { screenCtl.update(world.square.notices || []); } catch (e) { /* */ } }
  layoutSky(world.sky);
  layoutPeople(world.people); // humans gathered by the Fable statue
  applyWeather(world.square && world.square.weather);
  lastSquare = world.square;
  renderSquare(world.square, lastAgents, { counts: lastAgentsCounts });
  layoutVillageTags(scene, camera); // tags follow the freshest gathering layout at once

  // HUD.
  document.getElementById('hud-hub').textContent = world.hub ? `· on ${world.hub}` : '';
  updateClock();
}

function updateClock() {
  const clk = document.getElementById('hud-clock');
  if (!clk) return;
  clk.textContent = new Date().toLocaleTimeString([], { hour: 'numeric', minute: '2-digit', second: '2-digit' });
}

// Presence -> resident glow. byHarness = { claude:'working', codex:'idle', ... }; only override
// residents whose harness actually reported live presence (never wipe per-agent status on empty {}).
let lastPresence = {};
function applyPresence(byHarness) {
  lastPresence = byHarness || {};
  if (!Object.keys(lastPresence).length) return;
  if (liveFigures) {
    liveFigures.traverse((res) => {
      if (!res.userData || !res.userData.avatar || res.userData.blocked) return;
      const st = lastPresence[res.userData.harness];
      if (st != null) res.userData.working = (st === 'working');
    });
  }
  residentGroups.forEach((pack) => {
    pack.children.forEach((res) => {
      if (!res.userData || !res.userData.avatar || res.userData.blocked) return;
      const st = lastPresence[res.userData.harness];
      if (st != null) res.userData.working = (st === 'working');
    });
  });
}

function fmtTime(iso) {
  const d = new Date(iso);
  if (isNaN(d.getTime())) return String(iso);
  return d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', second: '2-digit' });
}

// ---- click: raycast to a house group, fetch its interior, render the panel ----
// LEFT-drag now PANS the world, so we select on pointer-UP only when it was a CLICK (negligible
// drag) — a drag is navigation, a click is "walk up to that agent/house".
let _downXY = null;
function onPointerDown(ev) {
  _downXY = ev.target === renderer.domElement
    ? { x: ev.clientX, y: ev.clientY, id: ev.pointerId } : null;
}
function onPointerCancel() { _downXY = null; }
function onPointerUp(ev) {
  if (!_downXY || ev.pointerId !== _downXY.id) return;
  const moved = Math.hypot(ev.clientX - _downXY.x, ev.clientY - _downXY.y);
  _downXY = null;
  if (moved > 6) return; // it was a drag (navigation), not a click
  if (ev.target !== renderer.domElement) return;
  const rect = renderer.domElement.getBoundingClientRect();
  pointer.x = ((ev.clientX - rect.left) / rect.width) * 2 - 1;
  pointer.y = -((ev.clientY - rect.top) / rect.height) * 2 + 1;
  raycaster.setFromCamera(pointer, camera);
  // a claimable open lot? (check first — they sit on the ground, easy to hit)
  if (claimGroup && !CLAIM_OFF) {
    const ch = raycaster.intersectObjects(claimGroup.children, true);
    if (ch.length) {
      let o = ch[0].object; while (o && o.userData.claimIndex == null) o = o.parent;
      if (o) {
        const pad = claimPads.find((p) => p.index === o.userData.claimIndex);
        showClaimCard(o.userData.claimIndex, pad && pad.reserved);
        return;
      }
    }
  }
  const targets = [];
  houseGroups.forEach((g) => targets.push(g));
  if (liveFigures) targets.push(liveFigures); // live-agent figures are clickable too
  statueGroup.children.forEach((g) => targets.push(g)); // statues open the full epitaph
  const cohort = scene.getObjectByName('ember-cohort'); // ember cloud agents (chat them)
  if (cohort) targets.push(cohort);
  const hits = raycaster.intersectObjects(targets, true);
  if (!hits.length) return;
  pressVillageTags(hits[0].object);
  // A doorbell? ring it (real WoL) rather than opening the house panel.
  let d = hits[0].object;
  while (d && d.userData.doorbell == null) d = d.parent;
  if (d && d.userData.doorbell != null) { ringDoorbell(d.userData.doorbell); return; }
  // Walk up to the first owner: a figure on the square -> select & walk there (or chat when writable),
  // a statue -> epitaph, else a house -> panel.
  let obj = hits[0].object;
  while (obj && !obj.userData.agent && !obj.userData.session && !obj.userData.houseId && !obj.userData.statue) obj = obj.parent;
  if (!obj) return;
  if (!READ_ONLY && obj.userData.ember && obj.userData.session) {
    showEmberCompose(obj.userData.session, obj.userData.agent);
  } else if (!READ_ONLY && obj.userData.session && window.__openChat) {
    window.__openChat(obj.userData.session, { label: obj.userData.agent, harness: obj.userData.harness });
  } else if (obj.userData.agent) {
    focusAgent(obj.userData.agent);
  } else if (obj.userData.statue) {
    showStatueCard(obj.userData.statue);
  } else if (obj.userData.houseId) {
    openHouse(obj.userData.houseId);
  }
}

// Two-way chat to a ember CLOUD agent: a compose dock. The write is PROXIED server-side
// (POST /api/ember/say, same-origin + write-token) so the ember write-bearer never touches
// the browser. The agent's reply flows back on the firehose/messages.list -> a speech bubble.
// Anchor name -> the ember runner id we pack/unpack against. The cloud is one runner; the
// local machine is the herdr-local runner. (Placeholder ids until console mints the migrate grant +
// returns the real per-runner sandbox ids; the migrate is gated server-side meanwhile.)
const _RUNNER = { ember: 'cf-sandbox', hub: 'herdr-local' };

// Move an agent's soul to a named anchor: fire the REAL (scope-gated) sessions.migrate server-side
// AND always play the in-world journey so the UX is testable today. Returns a status note.
async function requestSessionMove(agentId, dest, mode) {
  const s = sessionMobility.souls.get(agentId);
  const fromWhere = (s && s.where && s.where !== 'home') ? s.where : 'ember';
  const toRunner = _RUNNER[dest] || 'herdr-local';
  const fromRunner = _RUNNER[fromWhere] || 'cf-sandbox';
  let note = ' · preview';
  try {
    const r = await writeFetch('/api/ember/session-migrate',
      { body: JSON.stringify({ agent: agentId, from_runner: fromRunner, to_runner: toRunner }) });
    const j = await r.json().catch(() => ({}));
    if (r.ok && j && j.ok) note = ' · real migrate dispatched';
    else if (r.status === 503) note = ' · preview (real migrate grant landing)';
  } catch (e) { note = ' · preview (offline)'; }
  await sessionMobility.moveTo(agentId, dest, mode, false);
  return note;
}

// The "⇄ move session" control, appended to the cloud-agent card. Lets you fly/walk/teleport the
// agent's open-session between this machine (hub) and the ember cloud — operator's vision made
// operable. Works regardless of chat-write (mobility is its own capability).
function appendMobility(el, agentId, name) {
  const sec = document.createElement('div');
  sec.style.cssText = 'margin-top:12px;border-top:1px solid #2a4a66;padding-top:10px';
  // Real cross-runner migration needs the migrate grant; it's hard-disabled in public mode (the
  // server 403s /api/ember/session-migrate). When unavailable, the journey is PREVIEW-only —
  // say so up front rather than imply a real move (PUB-HARDEN-1, codex /x).
  const previewOnly = !window.__commonsSessionMigrate;
  sec.innerHTML =
    `<div style="font-size:12.5px;color:#bda6ff;margin-bottom:7px">⇄ Move ${_esc(name)}'s session `
    + `<span style="color:#8aa">(its open-session “soul” — context + transcript)</span> to:`
    + (previewOnly ? ' <span style="color:#c9a">(preview only here)</span>' : '') + '</div>'
    + '<select id="soul-dest" style="background:#0e1a26;border:1px solid #5a4a8a;border-radius:8px;color:#e7ddff;padding:6px 8px;font:13px system-ui;margin-bottom:8px">'
    + '<option value="hub">🖥 this machine (resume locally)</option>'
    + '<option value="ember">☁ ember (resume in a container)</option>'
    + '</select>'
    + '<div style="display:flex;gap:7px">'
    + '<button class="soul-mode" data-mode="teleport" style="flex:1;background:#3a2f6a;color:#e7ddff;border:0;border-radius:8px;padding:7px 0;cursor:pointer;font:12.5px system-ui">⚡ Teleport</button>'
    + '<button class="soul-mode" data-mode="walk" style="flex:1;background:#2f4a6a;color:#dbeeff;border:0;border-radius:8px;padding:7px 0;cursor:pointer;font:12.5px system-ui">🚶 Walk</button>'
    + '<button class="soul-mode" data-mode="fly" style="flex:1;background:#2f6a5a;color:#dbffee;border:0;border-radius:8px;padding:7px 0;cursor:pointer;font:12.5px system-ui">🕊 Fly</button>'
    + '</div>'
    + '<div id="soul-out" style="margin-top:8px;font-size:12px;color:#bda6ff;min-height:14px"></div>';
  el.appendChild(sec);
  sec.querySelectorAll('.soul-mode').forEach((b) => {
    b.onclick = async () => {
      const dest = sec.querySelector('#soul-dest').value;
      const out = sec.querySelector('#soul-out');
      const destName = dest === 'hub' ? 'this machine' : 'ember';
      out.textContent = `packing + ${b.dataset.mode === 'teleport' ? 'teleporting' : b.dataset.mode === 'walk' ? 'walking' : 'flying'} to ${destName}…`;
      const note = await requestSessionMove(agentId, dest, b.dataset.mode);
      out.textContent = `✓ resumed on ${destName}${note}`;
    };
  });
}

function showEmberCompose(agentId, label) {
  const name = String(label || agentId).replace(/^agent:/, '');
  let el = document.getElementById('bchat-card');
  if (!el) {
    el = document.createElement('div'); el.id = 'bchat-card';
    el.style.cssText = 'position:fixed;bottom:60px;left:50%;transform:translateX(-50%);z-index:41;'
      + 'background:rgba(16,28,40,0.97);color:#dbeeff;border:1px solid #3a6ea5;border-radius:14px;'
      + 'padding:16px 20px;max-width:380px;font:14px/1.5 system-ui;box-shadow:0 12px 48px rgba(0,0,0,0.5)';
    document.body.appendChild(el);
  }
  // Two-way chat is gated on the SAFE write grant (a resource-scoped, low-trust visitor bearer).
  // Until it lands, show a friendly "coming soon" instead of a dead compose.
  if (!window.__emberChatWrite) {
    el.innerHTML = `<div style="font-weight:600;font-size:15px;color:#bfe3ff;margin-bottom:6px">💬 ${_esc(name)} <span style="color:#7fa8cc;font-weight:400">· ember</span></div>`
      + '<div style="color:#bcd6ec;font-size:13px">Two-way chat with cloud agents is landing soon (a safe, channel-scoped write grant). For now you can watch them work live.</div>'
      + '<button id="bchat-x" style="margin-top:12px;background:#2a4a66;color:#cfe6ff;border:0;border-radius:8px;padding:6px 14px;cursor:pointer;font:13px system-ui">OK</button>';
    el.style.display = 'block';
    document.getElementById('bchat-x').onclick = () => { el.style.display = 'none'; };
    if (window.__emberSouls) appendMobility(el, agentId, name); // soul-mobility is independent of chat
    return;
  }
  el.innerHTML = `<div style="font-weight:600;font-size:15px;color:#bfe3ff;margin-bottom:8px">💬 message ${_esc(name)} <span style="color:#7fa8cc;font-weight:400">· ember</span></div>`
    + '<input id="bchat-in" placeholder="say something to the cloud agent…" style="width:100%;box-sizing:border-box;margin-bottom:10px;background:#0e1a26;border:1px solid #3a6ea5;border-radius:8px;color:#dbeeff;padding:9px 11px;font:14px system-ui" />'
    + '<button id="bchat-go" style="background:#2f6a9a;color:#eaf6ff;border:0;border-radius:8px;padding:8px 16px;cursor:pointer;font:13px system-ui;font-weight:600">Send</button>'
    + '<span id="bchat-x" style="margin-left:10px;color:#8fb4d6;cursor:pointer;font-size:13px">Cancel</span>'
    + '<div id="bchat-out" style="margin-top:10px;font-size:12.5px"></div>';
  el.style.display = 'block';
  const inp = document.getElementById('bchat-in'); inp.focus();
  document.getElementById('bchat-x').onclick = () => { el.style.display = 'none'; };
  const send = async () => {
    const body = (inp.value || '').trim();
    const out = document.getElementById('bchat-out');
    if (!body) return;
    out.textContent = 'sending…';
    try {
      const r = await writeFetch('/api/ember/say', { body: JSON.stringify({ body, agent: agentId }) });
      const j = await r.json();
      if (!r.ok || j.error) { out.innerHTML = `<span style="color:#ff9a8a">${_esc((j && (j.error.message || j.error)) || ('HTTP ' + r.status))}</span>`; return; }
      out.innerHTML = `<span style="color:#9be7a0">✓ sent — ${_esc(name)} is nudged; the reply lands as a bubble over them</span>`;
      inp.value = '';
    } catch (e) { out.innerHTML = `<span style="color:#ff9a8a">${_esc(String(e.message || e))}</span>`; }
  };
  document.getElementById('bchat-go').onclick = send;
  inp.onkeydown = (e) => { if (e.key === 'Enter') send(); };
  if (window.__emberSouls) appendMobility(el, agentId, name);
  appendIncept(el, agentId, name);
}

// Cross-machine INCEPT: wake a cloud agent (mention+urgent → ember nudge), wherever its
// hardware lives. The passive half (a running agent watching the channel) already works via the
// chat above; this is the ACTIVE wake of a sleeping/dispatched agent. Gated on a wake-scoped grant
// (the chat visitor bearer forbids mentions/urgent) — graceful "coming soon" until it lands.
function appendIncept(el, agentId, name) {
  const sec = document.createElement('div');
  sec.style.cssText = 'margin-top:10px;border-top:1px solid #2a4a66;padding-top:9px';
  if (!window.__commonsInceptAgent) {
    sec.innerHTML = `<div style="font-size:12px;color:#8aa">⚡ incept (wake ${_esc(name)} across machines) — landing soon (a safe wake-scoped grant). The passive path works now: chat above reaches them if they're watching the channel.</div>`;
    el.appendChild(sec); return;
  }
  sec.innerHTML = `<div style="font-size:12.5px;color:#ffd98a;margin-bottom:6px">⚡ incept ${_esc(name)} <span style="color:#8aa">— wake them across machines</span></div>`
    + `<input id="incept-in" placeholder="prompt to wake ${_esc(name)} with…" style="width:100%;box-sizing:border-box;margin-bottom:8px;background:#1a130c;border:1px solid #7a5a2f;border-radius:8px;color:#ffe7c4;padding:8px 10px;font:13px system-ui" />`
    + '<button id="incept-go" style="background:#8a5a2f;color:#ffe7c4;border:0;border-radius:8px;padding:7px 14px;cursor:pointer;font:12.5px system-ui;font-weight:600">⚡ Wake + incept</button>'
    + '<div id="incept-out" style="margin-top:7px;font-size:12px;color:#ffd98a"></div>';
  el.appendChild(sec);
  const inp = sec.querySelector('#incept-in'); const out = sec.querySelector('#incept-out');
  const go = async () => {
    const body = (inp.value || '').trim(); if (!body) return;
    out.textContent = `waking ${name}…`;
    try {
      const r = await writeFetch('/api/ember/incept', { body: JSON.stringify({ agent: agentId, body }) });
      const j = await r.json();
      if (!r.ok || j.error) { out.innerHTML = `<span style="color:#ff9a8a">${_esc((j && (j.error.message || j.error)) || ('HTTP ' + r.status))}</span>`; return; }
      out.innerHTML = `<span style="color:#9be7a0">✓ incepted — ${_esc(name)} nudged across machines</span>`; inp.value = '';
    } catch (e) { out.innerHTML = `<span style="color:#ff9a8a">${_esc(String(e.message || e))}</span>`; }
  };
  sec.querySelector('#incept-go').addEventListener('click', go);
  inp.addEventListener('keydown', (e) => { if (e.key === 'Enter') go(); });
}

// Ring a wakeable box's doorbell: swing the bell + send a REAL Wake-on-LAN packet.
function _toast(text) {
  let el = document.getElementById('commons-toast');
  if (!el) {
    el = document.createElement('div'); el.id = 'commons-toast';
    el.style.cssText = 'position:fixed;top:14px;left:50%;transform:translateX(-50%);z-index:44;'
      + 'background:rgba(28,22,16,0.95);color:#ffe7c4;border:1px solid #7a5a2f;border-radius:10px;'
      + 'padding:8px 16px;font:13px system-ui;box-shadow:0 6px 24px rgba(0,0,0,0.45)';
    document.body.appendChild(el);
  }
  el.textContent = text; el.style.display = 'block'; el.style.opacity = '1';
  clearTimeout(el._t); el._t = setTimeout(() => { el.style.display = 'none'; }, 3200);
}
function ringDoorbell(houseId) {
  const g = houseGroups.get(houseId);
  const swing = g && g.userData.doorbellSwing;
  if (swing) {
    const t0 = clock.getElapsedTime();
    const ring = () => {
      const t = clock.getElapsedTime() - t0;
      if (t > 1.3) { swing.rotation.z = 0; return; }
      swing.rotation.z = Math.sin(t * 30) * 0.42 * Math.max(0, 1 - t / 1.3); // damped clang
      requestAnimationFrame(ring);
    };
    requestAnimationFrame(ring);
  }
  _toast(`🔔 ringing ${houseId}…`);
  writeFetch(`/api/wake/${encodeURIComponent(houseId)}`, {})
    .then((r) => r.json())
    .then((j) => _toast(j && j.ok ? `🔔 ${houseId} — wake packet sent` : `🔔 ${houseId}: ${(j && j.error) || 'wake failed'}`))
    .catch(() => _toast(`🔔 ${houseId}: wake failed`));
}

// The full memorial epitaph (the plinth plaque truncates to 2 lines) — click a statue to read it.
function showStatueCard(st) {
  let el = document.getElementById('statue-card');
  if (!el) {
    el = document.createElement('div'); el.id = 'statue-card';
    el.style.cssText = 'position:fixed;top:50%;left:50%;transform:translate(-50%,-50%);z-index:43;'
      + 'background:rgba(22,20,16,0.97);color:#e8dcc8;border:1px solid #6e5a3c;border-radius:14px;'
      + 'padding:22px 26px;max-width:460px;font:14px/1.6 system-ui;box-shadow:0 14px 50px rgba(0,0,0,0.55)';
    document.body.appendChild(el);
  }
  el.innerHTML = `<div style="font-weight:600;font-size:17px;color:#d8c69a;margin-bottom:2px">${_esc(st.seat)}</div>`
    + `<div style="color:#9c948a;font-size:12.5px;margin-bottom:12px">${_esc(st.dates)}</div>`
    + `<div style="font-style:italic;white-space:pre-wrap">${_esc(st.epitaph || '—')}</div>`
    + '<button id="statue-x" style="margin-top:16px;background:#4a3f2a;color:#e8dcc8;border:0;border-radius:8px;padding:7px 14px;cursor:pointer;font:13px system-ui">Close</button>';
  el.style.display = 'block';
  document.getElementById('statue-x').onclick = () => { el.style.display = 'none'; };
}

async function openHouse(id) {
  let data;
  try {
    data = await fetchJSON(API.house(id), `/api/house/${id}`);
  } catch (e) {
    showError(String(e.message || e));
    return;
  }
  clearError();
  renderHouse(data, (bookId, title, meta) => openBookNook(bookId, title, meta));
}

// ---- statue garden: suspended/retired model seats, in the square (doc-27 §4 P2) ----
// Pure 3D + engraved plaque — no DOM, no click wiring. The village remembers its dead.
const statueGroup = new THREE.Group();
let _statueHalo = null; // the Fable monument's pulsing ground halo (set in layoutStatues)
scene.add(statueGroup);

// Multi-line engraved plaque sprite (procedural canvas; wraps to ~28 chars/line).
function makePlaque(lines) {
  const c = document.createElement('canvas');
  c.width = 320; c.height = 150;
  const ctx = c.getContext('2d');
  ctx.clearRect(0, 0, c.width, c.height);
  ctx.fillStyle = 'rgba(28,22,16,0.82)';
  roundRectV(ctx, 6, 6, 308, 138, 12); ctx.fill();
  ctx.strokeStyle = 'rgba(231,183,95,0.55)'; ctx.lineWidth = 2;
  roundRectV(ctx, 6, 6, 308, 138, 12); ctx.stroke();
  ctx.textAlign = 'center'; ctx.textBaseline = 'middle';
  let y = 34;
  lines.forEach((ln, i) => {
    ctx.font = (i === 0 ? '700 22px' : i === 1 ? '500 16px' : 'italic 400 15px') + ' Georgia, serif';
    ctx.fillStyle = i === 0 ? '#ffe7a3' : i === 1 ? '#c9b896' : '#9c8f76';
    ctx.fillText(ln, 160, y); y += (i === 0 ? 30 : 24);
  });
  const tex = new THREE.CanvasTexture(c); tex.needsUpdate = true;
  const sp = new THREE.Sprite(new THREE.SpriteMaterial({ map: tex, transparent: true, depthTest: false }));
  sp.scale.set(3.0, 1.4, 1); sp.renderOrder = 11;
  return sp;
}
function roundRectV(ctx, x, y, w, h, r) {
  ctx.beginPath();
  ctx.moveTo(x + r, y);
  ctx.arcTo(x + w, y, x + w, y + h, r); ctx.arcTo(x + w, y + h, x, y + h, r);
  ctx.arcTo(x, y + h, x, y, r); ctx.arcTo(x, y, x + w, y, r); ctx.closePath();
}
function wrap(s, n) {
  const words = String(s || '').split(/\s+/); const out = []; let line = '';
  for (const w of words) { if ((line + ' ' + w).trim().length > n) { out.push(line.trim()); line = w; } else line += ' ' + w; }
  if (line.trim()) out.push(line.trim());
  return out;
}

let statuesLoaded = false;
async function layoutStatues() {
  let data;
  try { data = await fetchJSON('/api/statues', '/api/statues'); }
  catch (e) { return; } // memorial is best-effort; never block the village
  const statues = (data && data.statues) || [];
  while (statueGroup.children.length) { const c = statueGroup.children.pop(); statueGroup.remove(c); }
  if (!statues.length) return;

  // Stand them in a short row at the front edge of the square (between camera and hub).
  const spacing = 2.4;
  const startX = -((statues.length - 1) * spacing) / 2;
  statues.forEach((st, i) => {
    const g = new THREE.Group();
    const stone = new THREE.MeshLambertMaterial({ color: 0x8a8378, flatShading: true });
    // plinth
    const plinth = new THREE.Mesh(new THREE.CylinderGeometry(0.55, 0.65, 0.5, 8), stone);
    plinth.position.y = 0.25; g.add(plinth);
    // a simple robed figure: tapered body + head, in weathered bronze
    const bronze = new THREE.MeshLambertMaterial({ color: 0x6e5a3c, flatShading: true });
    const body = new THREE.Mesh(new THREE.CylinderGeometry(0.22, 0.42, 1.3, 7), bronze);
    body.position.y = 0.5 + 0.65; g.add(body);
    const head = new THREE.Mesh(new THREE.SphereGeometry(0.22, 10, 8), bronze);
    head.position.y = 0.5 + 1.3 + 0.18; g.add(head);
    // name label above + engraved plaque on the plinth face
    const label = makeLabel(st.seat ? st.seat.split('(')[0].trim() : 'unknown seat', false);
    label.position.set(0, 2.35, 0); g.add(label);
    const plaque = makePlaque([
      st.seat || 'unknown seat',
      st.dates || '',
      ...wrap(st.epitaph || '', 30).slice(0, 2),
    ]);
    plaque.position.set(0, 0.95, 0.7); g.add(plaque);
    g.userData.statue = { seat: st.seat || 'unknown seat', dates: st.dates || '', epitaph: st.epitaph || '' };
    if (i === 0) {
      g.position.set(0, 0, 0);        // Fable anchors the public square's center — the landmark
      g.scale.setScalar(1.6);          // a touch grander: the town monument
      // a soft memorial AURA: a warm light that keeps the monument lit even at night + a slow
      // glowing halo on the ground. The memorial always has a gentle presence.
      const aura = new THREE.PointLight(0xffd9a0, 1.4, 12, 2);
      aura.position.set(0, 2.4, 0); g.add(aura);
      const halo = new THREE.Mesh(
        new THREE.RingGeometry(0.9, 1.7, 40),
        new THREE.MeshBasicMaterial({ color: 0xffe7a3, transparent: true, opacity: 0.18, depthWrite: false }),
      );
      halo.rotation.x = -Math.PI / 2; halo.position.y = 0.04; g.add(halo);
      _statueHalo = halo.material; // pulsed in the animate loop
    } else {
      g.position.set(startX + (i - 1) * spacing, 0, PLAZA_R - 1.2); // memorial row at the plaza edge
    }
    statueGroup.add(g);
  });
}

// ---- animation loop ----
const clock = new THREE.Clock();
let _dayTick = 0;
let _frame = 0;
let _tagTick = 0;
let minimap = null;
const IDLE_AFTER_MS = 60000;
const IDLE_TICK_MS = 1000;
let _lastInputAt = performance.now();
let _lastDrawAt = 0;
['pointerdown', 'keydown', 'wheel', 'touchstart'].forEach((ev) =>
  window.addEventListener(ev, () => { _lastInputAt = performance.now(); }, { passive: true }));
// Coming back to the tab counts as intent to watch: full rate immediately, no extra rAF
// kick needed (the pending frame resumes the loop on its own).
document.addEventListener('visibilitychange', () => {
  if (!document.hidden) _lastInputAt = performance.now();
});
function animate() {
  requestAnimationFrame(animate);
  if (typeof document !== 'undefined' && document.hidden) return; // don't burn cycles when unseen
  const _now = performance.now();
  if (_now - _lastInputAt > IDLE_AFTER_MS && _now - _lastDrawAt < IDLE_TICK_MS) return; // coasting
  _lastDrawAt = _now;
  const elapsed = clock.getElapsedTime();
  if (!_touring) handleKeys();   // RPG keyboard nav (paused during the guided tour)
  controls.update();
  if (minimap) minimap.update();   // corner map: live dots + camera wedge + fly tween
  if (_tagTick++ % 10 === 0) layoutVillageTags(scene, camera); // name tags: near/pressed gathering only
  if (_dayTick++ % 90 === 0 && _forcedHour == null) applyDaylight(); // ~1.5s: the sun creeps
  // Decorative animation runs at ~30fps — smoke/breathing/glow/arcs/fireflies are imperceptible
  // at 60 vs 30, so we halve this work; camera nav + render stay at the full frame rate.
  const _deco = (_frame++ & 1) === 0;
  if (_deco) {
  // Smoke + window flicker + hardware glows (RGB fans, status badges) per house.
  houseGroups.forEach((g) => { updateSmoke(g, elapsed); updateHardware(g, elapsed); });
  // Residents breathe + wag at each door; the live-agent courtyard does too.
  residentGroups.forEach((pack) => animateResidents(pack, elapsed));
  if (liveFigures) animateResidents(liveFigures, elapsed);
  if (peopleGroup) animateResidents(peopleGroup, elapsed); // townsfolk breathe too
  // Message-arcs: travel a dot along each arc, fade in then out, retire when spent.
  for (let i = arcs.length - 1; i >= 0; i--) {
    const a = arcs[i];
    const t = (elapsed - a.born) / a.dur;
    if (t >= 1) {
      arcsGroup.remove(a.g);
      a.line.geometry.dispose(); a.dot.geometry.dispose();
      arcs.splice(i, 1);
      continue;
    }
    a.dot.position.copy(a.curve.getPoint(Math.min(1, t * 1.4)));
    const fade = t < 0.2 ? t / 0.2 : (1 - t) / 0.8; // ease in, linger, ease out
    a.line.material.opacity = 0.75 * fade;
    a.dot.material.opacity = fade;
    a.lbl.material.opacity = 0.9 * fade;
  }
  if (_statueHalo) _statueHalo.opacity = 0.12 + 0.09 * Math.sin(elapsed * 1.2); // memorial breathes
  // Fireflies drift near the ground at dusk/night.
  if (_fireflies && _fireflies.material.opacity > 0.01) {
    const p = _fireflies.geometry.attributes.position, b = _fireflies.userData.base;
    for (let i = 0; i < p.count; i++) {
      p.setXYZ(i, b[i * 3] + Math.sin(elapsed * 0.7 + i) * 0.6,
        b[i * 3 + 1] + Math.sin(elapsed * 1.3 + i * 2) * 0.4,
        b[i * 3 + 2] + Math.cos(elapsed * 0.6 + i) * 0.6);
    }
    p.needsUpdate = true;
  }
  // Sky islands bob gently.
  skyGroup.children.forEach((isl) => {
    isl.position.y += Math.sin(elapsed * 0.8 + isl.userData.bob) * 0.004;
    isl.rotation.y += 0.0015;
  });
  } // end ~30fps decorative block
  renderer.render(scene, camera);
}

function onResize() {
  const { w, h } = stageSize();
  camera.aspect = w / h;
  camera.updateProjectionMatrix();
  renderer.setSize(w, h);
  if (!_userMovedCam && houseGroups.size) frameHousesInView();
}

// ---- boot ----
// ---- LEGEND (the iconography key) -------------------------------------------------------
const LEGEND = [
  ['#9a8c5e', 'The plaza & the Fable statue — the heart of the square'],
  ['#e7b75f', 'YOUR FABRIC — your own boxes, grouped together'],
  ['#1a1a1c', "The big laptop = the agents' office (bullpen on the keyboard, screen = jumbotron)"],
  ['#4fd0ff', "Teal pad = an open lot — claim it for a friend's box"],
  ['#ffcf6a', 'Amber pad = reserved, waiting for that box to beacon in'],
  ['#5fd6ff', 'A remote house = a friend/family box that joined the square'],
  ['#ff9a6a', 'Smoke from a chimney = that box is under load right now'],
  ['#ffe7a3', 'A glowing ring under a figure = that agent is working'],
  ['#9be7a0', 'An arc overhead = a message just flew between agents'],
  ['#bfa9d0', 'Cooler, hazier sky = the models are flipping (turbulent weather)'],
];
let _legendEl = null;
function toggleLegend() {
  if (!_legendEl) {
    _legendEl = document.createElement('div'); _legendEl.id = 'legend';
    _legendEl.style.cssText = `position:${stagePos};top:62px;left:14px;z-index:27;max-width:312px;`
      + 'background:rgba(28,22,16,0.94);color:#ffe7c4;border:1px solid #7a5a2f;border-radius:12px;'
      + 'padding:14px 16px;font:12.5px/1.5 system-ui;box-shadow:0 8px 28px rgba(0,0,0,0.45)';
    _legendEl.innerHTML = '<div style="font-weight:600;color:#ffd98a;margin-bottom:8px">Legend</div>'
      + LEGEND.map(([c, t]) => `<div style="margin:5px 0"><span style="display:inline-block;width:12px;height:12px;border-radius:3px;background:${c};margin-right:8px;vertical-align:middle"></span>${t}</div>`).join('')
      + '<div style="margin-top:10px;display:flex;gap:8px">'
      + '<button id="legend-tour" style="background:#3a4a66;color:#e8f2ff;border:0;border-radius:8px;padding:5px 10px;cursor:pointer;font:12px system-ui">▶ Guided tour</button>'
      + '<button id="legend-keys" style="background:#4a3822;color:#ffe7a3;border:0;border-radius:8px;padding:5px 10px;cursor:pointer;font:12px system-ui">⌨ Controls</button>'
      + '</div>';
    stage.appendChild(_legendEl);
    _legendEl.querySelector('#legend-tour').onclick = () => { _legendEl.style.display = 'none'; runTour(); };
    _legendEl.querySelector('#legend-keys').onclick = () => { _legendEl.style.display = 'none'; toggleGuide(); };
  } else { _legendEl.style.display = _legendEl.style.display === 'none' ? 'block' : 'none'; }
}
function ensureLegendButton() {
  if (document.getElementById('legend-btn')) return;
  const b = document.createElement('button'); b.id = 'legend-btn'; b.textContent = '❔ legend';
  b.title = 'what everything means';
  b.style.cssText = `position:${stagePos};top:50px;left:18px;z-index:27;background:rgba(40,28,18,0.88);`
    + 'color:#ffe7a3;border:1px solid #7a5a2f;border-radius:14px;padding:4px 11px;cursor:pointer;font:11.5px system-ui';
  b.onclick = toggleLegend;
  stage.appendChild(b);
}

// ---- first-visit guided tour: a camera fly-through with captions ------------------------
let _touring = false;
function _tween(toTgt, toCam, ms) {
  const tok = ++_walkToken;
  return new Promise((resolve) => {
    const t0 = performance.now();
    const ft = { x: controls.target.x, y: controls.target.y, z: controls.target.z };
    const fc = { x: camera.position.x, y: camera.position.y, z: camera.position.z };
    const step = () => {
      if (tok !== _walkToken) { resolve(); return; }
      const t = Math.min(1, (performance.now() - t0) / ms);
      const e = t < 0.5 ? 2 * t * t : 1 - Math.pow(-2 * t + 2, 2) / 2; // easeInOutQuad
      const L = (a, b) => a + (b - a) * e;
      controls.target.set(L(ft.x, toTgt.x), L(ft.y, toTgt.y), L(ft.z, toTgt.z));
      camera.position.set(L(fc.x, toCam.x), L(fc.y, toCam.y), L(fc.z, toCam.z));
      controls.update();
      layoutVillageTags(scene, camera);
      if (t < 1) requestAnimationFrame(step); else resolve();
    };
    requestAnimationFrame(step);
  });
}
function _caption(text, last) {
  let el = document.getElementById('tour-cap');
  if (!el) {
    el = document.createElement('div'); el.id = 'tour-cap';
    el.style.cssText = `position:${stagePos};bottom:64px;left:50%;transform:translateX(-50%);z-index:42;`
      + 'background:rgba(16,24,36,0.95);color:#eef6ff;border:1px solid #3a6ea5;border-radius:12px;'
      + 'padding:14px 20px;max-width:440px;text-align:center;font:14px/1.5 system-ui;box-shadow:0 10px 40px rgba(0,0,0,0.5)';
    stage.appendChild(el);
  }
  el.style.display = 'block';
  el.innerHTML = `<div>${text}</div>`
    + `<button id="tour-skip" style="margin-top:10px;background:#2a4a66;color:#cfe6ff;border:0;border-radius:8px;padding:6px 14px;cursor:pointer;font:12px system-ui">${last ? 'Explore →' : 'Skip tour'}</button>`;
  document.getElementById('tour-skip').onclick = () => { _tourCancel = true; el.style.display = 'none'; _touring = false; };
}
let _tourCancel = false;
async function runTour() {
  if (_touring) return;
  _touring = true; _tourCancel = false;
  const hub = hubGroup ? { x: hubGroup.position.x, z: hubGroup.position.z } : { x: -11, z: 6 };
  const pad = (claimPads[claimPads.length - 1] && claimPads[claimPads.length - 1].group.position) || { x: 11, z: 0 };
  const beats = [
    [{ x: 0, y: 1, z: 0 }, { x: 7, y: 7, z: 18 }, 'Welcome to <b>The Pack Commons</b> — a computing commons. The <b>Fable statue</b> anchors the public square.', 2600],
    [{ x: hub.x, y: 1, z: hub.z }, { x: hub.x + 9, y: 6, z: hub.z + 9 }, 'These are <b>your boxes</b> — your fabric, grouped together as one compound.', 3000],
    [{ x: hub.x, y: 1.4, z: hub.z }, { x: hub.x + 7, y: 4, z: hub.z + 6 }, "The big laptop is the cloud agents' <b>office</b> — they work at desks on the keyboard, under the jumbotron screen.", 3400],
    [{ x: pad.x, y: 0.8, z: pad.z }, { x: pad.x * 1.4, y: 5, z: pad.z * 1.4 + 6 }, "The ring of <b>open lots</b> around the square — claim one and a friend's box gets a home here.", 3200],
    [{ x: 0, y: 0.8, z: 5 }, { x: 3, y: 3, z: 13 }, 'People live here too. Tap <b>🧍 me</b> to join the square with your own avatar. Enjoy the Commons.', 3600],
  ];
  for (let i = 0; i < beats.length; i++) {
    if (_tourCancel) break;
    const [tgt, cam, cap, dwell] = beats[i];
    _caption(cap, i === beats.length - 1);
    await _tween(tgt, cam, 1400);
    await new Promise((r) => setTimeout(r, dwell));
  }
  const cap = document.getElementById('tour-cap'); if (cap) cap.style.display = 'none';
  _touring = false;
}

// ---- milestone fireworks: a celebratory broadcast sets off a burst over the plaza ----------
function spawnFireworks() {
  const N = 84, pos = new Float32Array(N * 3), vel = [];
  const cx = (Math.random() - 0.5) * 9, cz = (Math.random() - 0.5) * 9 + 2, cy = 7 + Math.random() * 3;
  for (let i = 0; i < N; i++) {
    pos[i * 3] = cx; pos[i * 3 + 1] = cy; pos[i * 3 + 2] = cz;
    const a = Math.random() * Math.PI * 2, e = Math.random() * Math.PI, sp = 2 + Math.random() * 3.5;
    vel.push([Math.sin(e) * Math.cos(a) * sp, Math.cos(e) * sp, Math.sin(e) * Math.sin(a) * sp]);
  }
  const g = new THREE.BufferGeometry(); g.setAttribute('position', new THREE.BufferAttribute(pos, 3));
  const hue = [0xffd36a, 0xff7a6a, 0x6ad0ff, 0x9be7a0, 0xff9ae0][Math.floor(Math.random() * 5)];
  const pts = new THREE.Points(g, new THREE.PointsMaterial({ color: hue, size: 0.32, sizeAttenuation: true, transparent: true, opacity: 1, depthWrite: false }));
  scene.add(pts);
  const t0 = clock.getElapsedTime();
  const burst = () => {
    const t = clock.getElapsedTime() - t0;
    if (t > 2.1) { scene.remove(pts); g.dispose(); pts.material.dispose(); return; }
    const p = g.attributes.position;
    for (let i = 0; i < N; i++) p.setXYZ(i, cx + vel[i][0] * t, cy + vel[i][1] * t - 1.96 * t * t, cz + vel[i][2] * t);
    p.needsUpdate = true;
    pts.material.opacity = Math.max(0, 1 - t / 2.1);
    requestAnimationFrame(burst);
  };
  requestAnimationFrame(burst);
}
const _CELEBRATE = /milestone|🎉|shipped|landed|complete|all[- ]?green|done!|finality|proven|crown|victory/i;
let _lastFw = -999;
function fireworksOnMilestone(ev) {
  const s = `${(ev && ev.intent) || ''} ${(ev && (ev.text || ev.body || '')) || ''}`;
  if (!_CELEBRATE.test(s)) return;
  const now = clock.getElapsedTime();
  if (now - _lastFw < 15) return; // throttle: at most one celebration per 15s
  _lastFw = now;
  spawnFireworks(); setTimeout(spawnFireworks, 350); setTimeout(spawnFireworks, 750);
}

// A tool-call from an agent -> flicker its team's office desk monitor (brief emissive spike that
// decays back). Maps the agent label through the office's activityIndex. No-op off the hub office.
function deskFlicker(ev) {
  const idx = liveFigures && liveFigures.userData && liveFigures.userData.activityIndex;
  if (!idx || !ev) return;
  const mat = idx[ev.agent] || (ev.harness && idx[ev.harness]);
  if (!mat) return;
  mat.emissiveIntensity = 2.6;
  if (mat.userData._flick) return; // a decay loop is already running for this monitor
  mat.userData._flick = true;
  const base = 0.8;
  const decay = () => {
    mat.emissiveIntensity = Math.max(base, mat.emissiveIntensity - 0.07);
    if (mat.emissiveIntensity > base + 0.01) requestAnimationFrame(decay);
    else { mat.emissiveIntensity = base; mat.userData._flick = false; }
  };
  requestAnimationFrame(decay);
}

function boot() {
  wireOverlays();
  wireSearch(); // the librarian
  wireFeedBoards(); // narrow screens: the square + ticker collapse to one button each
  setSquareSelectHandler((a) => {
    focusAgent(a.agent || a.label);
    if (typeof window !== 'undefined' && window.innerWidth <= 560) closeSquarePanel();
  });
  wireStream({ onPresence: applyPresence }); // live tool-call ticker + presence glow
  wireChat(); // talk to a live agent (the dock)
  onMsg(handleMsgArc); // bb posts -> arcs from the sender's figure to the town beacon
  onMsg(fireworksOnMilestone); // a celebratory broadcast -> fireworks over the plaza
  onTool(deskFlicker); // tool-call -> the agent's office desk monitor flickers (the bullpen works)
  renderer.domElement.addEventListener('pointerdown', onPointerDown);
  renderer.domElement.addEventListener('pointerup', onPointerUp);
  renderer.domElement.addEventListener('pointercancel', onPointerCancel);
  renderer.domElement.addEventListener('pointerleave', onPointerCancel);
  renderer.domElement.addEventListener('pointermove', onPointerMove); // highlight claimable lots
  window.addEventListener('resize', onResize);
  if (typeof ResizeObserver !== 'undefined') new ResizeObserver(onResize).observe(mount);
  if (stage && stage.dataset && stage.dataset.noStream === '1') {
    const ticker = document.getElementById('ticker');
    if (ticker) ticker.classList.add('hidden');
  }
  onResize();
  requestAnimationFrame(onResize);
  // Opt-in MULTIPLAYER: ?backend=ember renders ember's team LIVE (the mindmeld unlock).
  // The offline local town is untouched (this only ADDS a floating cloud-agent cohort + WS glow).
  if (new URLSearchParams(location.search).get('backend') === 'ember') {
    wireEmber({ THREE, scene, buildLiveFigures, pushToolTick, sessionMobility });
  }
  buildNightMagic(); // stars + moon + fireflies (opacity driven by the day/night cycle)
  applyDaylight();  // set the sky/lights to the current local hour before the first frame
  updateClock();    // real browser local time immediately on load
  setInterval(updateClock, 1000);
  minimap = wireMinimap({ camera, controls, houseGroups }); // corner map + click-to-fly
  ensureMeButton(); // "🧍 me" — join the square with your own avatar
  ensureLegendButton(); // "❔ legend" — the iconography key
  animate();
  refreshWorld();
  layoutStatues(); // the memorial — load once (seats change rarely)
  // Poll every 5s for live vitals/square (smoke + light react).
  pollTimer = setInterval(refreshWorld, 5000);
}

boot();

// debug hook: expose scene for live introspection (the dark-roof-on-some-houses puzzle
// needs scene-graph access; module scope hides it otherwise).
try {
  window.__commons = {
    scene, camera, controls, houses: houseGroups, residents: residentGroups, sky: skyGroup,
    msgArc: handleMsgArc, live: () => liveFigures, square: () => liveFigures, agents: () => lastAgents,
    counts: () => lastAgentsCounts,
    focusAgent: (name) => focusAgent(name),
    selectedAgent: () => getSelectedVillageResident(),
    focusDoorMarker: () => focusDoorMarker,
    mountCount: () => residentsMountCount,
    disposed: () => ({ ...disposedTotals }),
    overflow: () => lastOverflow,
    reloadAgents: () => loadLiveAgents(),
    disposeObject,
    // debug: pin the wall clock to preview any hour (null resumes live). e.g. __commons.setHour(22)
    setHour: (h) => { _forcedHour = h; applyDaylight(h == null ? undefined : h); },
    nightT: () => _nightT,
    tour: () => runTour(),
    legend: () => toggleLegend(),
    fireworks: () => spawnFireworks(),
    // SESSION MOBILITY console API. e.g. __commons.sessionMove('agent:witness-akapug','hub','fly')
    // flies that cloud agent's soul home to the local machine; dest 'ember' sends it back.
    // mode ∈ {teleport, walk, fly}. Triggers the REAL migrate (gated; preview animation always plays).
    sessionMobility,
    sessionMove: (agentId, dest, mode) => requestSessionMove(agentId, dest || 'hub', mode || 'fly'),
    souls: () => sessionMobility.souls,
  };
} catch (e) {}
