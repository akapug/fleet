// fleet console: register the push worker and run the menu's line "Messages on this device". Load on every console page.
// The menu holds one element when its viewer is a signed-in owner device (render.rs): the switch, the test, a sentence.
//   <div id="push" data-push-key="<public key, base64url>"><button>…</button> <button hidden>…</button> <span role="status"></span></div>
(() => {
if (!("serviceWorker" in navigator)) return;
// At once, never on window load: an iPhone home-screen app does not reliably fire load (README.md, lesson 2).
// navigator.serviceWorker.ready never settles when registering failed, so everything below waits on this instead.
let registration;
const ready = () => registration ??= navigator.serviceWorker.register("/sw.js", { scope: "/", updateViaCache: "none" }).then(async (reg) => {
  reg.update().catch(() => {});
  if (reg.active) return reg;
  const worker = reg.installing || reg.waiting;
  await new Promise((done, fail) => {
    const look = () => { if (worker.state === "activated") done(); else if (worker.state === "redundant") fail(new Error("The message worker did not start.")); };
    worker.addEventListener("statechange", look); look();
  });
  return reg;
}).catch((err) => { registration = null; throw err; });
ready().catch((err) => console.error("push worker:", err));

const box = document.getElementById("push"), key = document.body.dataset.key;
if (!box || !key) return;
// The worker cannot read the page: leave it the key its "shown" is sent with.
globalThis.caches?.open("fleet-push").then((c) => c.put("/push-page-key", new Response(key))).catch(() => {});
const [button, tester] = box.querySelectorAll("button"), status = box.querySelector("[role=status]");
const say = (text) => { status.textContent = text; };
if (!("PushManager" in window) || !("Notification" in window)) {
  button.hidden = true;
  say("Messages on this device: on an iPhone or iPad, Share, Add to Home Screen, then open fleet from there.");
  return;
}
const bytes = (b64) => Uint8Array.from(atob(b64.replace(/-/g, "+").replace(/_/g, "/")), (c) => c.charCodeAt(0));
const wanted = bytes(box.dataset.pushKey);
const sameKey = (sub) => {
  const have = sub.options?.applicationServerKey;
  if (!have) return false;
  const a = new Uint8Array(have);
  return a.length === wanted.length && a.every((v, i) => v === wanted[i]);
};
async function post(body) {
  const r = await fetch("/api/owner/push", { method: "POST", mode: "same-origin", headers: { "Content-Type": "application/json", "X-Fleet-Page": key }, body: JSON.stringify(body) });
  const a = await r.json().catch(() => ({}));
  if (!r.ok || a.error) throw new Error(a.error || "The console said " + r.status + ".");
  return a;
}
const current = async () => (await ready()).pushManager.getSubscription();
const enrol = (sub, action = "subscribe") => {
  const { endpoint, keys } = sub.toJSON();
  if (!endpoint || !keys?.p256dh || !keys?.auth) throw new Error("This browser gave an incomplete subscription.");
  return post({ action, endpoint, keys: { p256dh: keys.p256dh, auth: keys.auth }, installed: matchMedia("(display-mode: standalone)").matches });
};
// The line says how it stands and a press switches it: act is set together with the text and never worked out again at
// the press. The sentence is there only for what the line cannot say, and the test only where a message can arrive.
let act = null;
const show = (next, stands, text = "") => {
  act = next; button.textContent = "Messages on this device: " + stands; button.disabled = !next;
  tester.hidden = next !== "stop" || Notification.permission !== "granted"; tester.disabled = false; say(text);
};
const BLOCKED = "Notifications are blocked for fleet in this device's settings.";

async function forget(sub) {
  // The console first: a row it keeps after the browser forgot is a phone that looks subscribed and is not.
  await post({ action: "remove", endpoint: sub.endpoint });
  await sub.unsubscribe();
}
async function draw() {
  const sub = await current();
  if (sub && sameKey(sub)) {
    // Asked on every open. "renew" never adds a device: one the owner removed elsewhere, or one the console
    // dropped after a 404 or 410, must not come back by itself. Only a plain yes or no counts as an answer.
    const { known } = await enrol(sub, "renew");
    if (known === true) return show("stop", "on", Notification.permission === "granted" ? "" : BLOCKED);
    if (known !== false) throw new Error("The console did not say whether it knows this device.");
    return show("get", "off");
  }
  if (Notification.permission === "denied") return show(null, "off", BLOCKED);
  show("get", "off", sub ? "The key changed: press to switch them on again." : "");
}
async function get() {
  // First await in the press: iOS shows the question only straight from a tap.
  if (Notification.permission !== "granted" && (await Notification.requestPermission()) !== "granted") return draw();
  let sub = await current();
  if (sub && !sameKey(sub)) { await forget(sub); sub = null; }
  sub ??= await (await ready()).pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: wanted });
  await enrol(sub);
  await test();
}
async function test() {
  const sub = await current();
  if (!sub) return draw();
  try {
    await post({ action: "test", endpoint: sub.endpoint });
    show("stop", "on", "A test message is on its way.");
  } catch (err) { show("stop", "on", "The test failed: " + err.message); }
}
async function stop() {
  const sub = await current();
  if (sub) await forget(sub);
  await draw();
}
const run = async (what) => {
  button.disabled = tester.disabled = true;
  try { await what(); } catch (err) { show("look", "not known", err.message + " Press to look again."); }
};
button.addEventListener("click", () => { const what = { get, stop, look: draw }[act]; if (what) run(what); });
tester.addEventListener("click", () => run(test));
run(draw);
})();
