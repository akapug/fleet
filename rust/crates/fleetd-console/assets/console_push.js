// fleet console: register the push worker on every page, and run the line Messages of "This device" on Settings.
// The line holds this only when its viewer is a signed-in owner device (crate::places): the switch, the test, a sentence.
//   <div id="push" data-push-key="<public key, base64url>"><button>…</button> <button hidden>…</button> <span role="status"></span></div>
(() => {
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
const worker = "serviceWorker" in navigator, key = document.body.dataset.key;
if (worker) ready().catch((err) => console.error("push worker:", err));
if (!key) return;
// The worker cannot read the page: leave it the key its "shown" is sent with.
globalThis.caches?.open("fleet-push").then((c) => c.put("/push-page-key", new Response(key))).catch(() => {});
// The page opened: the worker says now what it kept of "shown" while the console could not be reached (only where a worker can be: an insecure page has none, and to ask for one there is a script error).
if (worker) ready().then((reg) => reg.active?.postMessage("fleet-push:page-open")).catch(() => {});
// The message whose press opened this page, once: the phone dropped its words with the press.
let told;
const stand = () => { if (told && !told.isConnected) document.querySelector("main").before(told); };
const tell = async () => {
  const c = await caches.open("fleet-push"), kept = await (await c.match("/push-told"))?.json();
  if (!kept) return;
  await c.delete("/push-told");
  if (Date.now() - kept.at > 864e5) return;
  told?.remove(); told = document.createElement("p"); told.className = "notice";
  const title = document.createElement("b"); title.textContent = kept.title;
  told.append(title, document.createElement("br"), kept.text); stand();
};
if (globalThis.caches) {
  tell().catch(() => {});
  navigator.serviceWorker?.addEventListener("message", (e) => { if (e.data === "told") tell().catch(() => {}); });
  document.addEventListener("swapped", stand);
}
// The line's parts, drawn anew with the page.
let button, tester, status, line, wanted;
const say = (text) => { status.textContent = text; };
const bytes = (b64) => Uint8Array.from(atob(b64.replace(/-/g, "+").replace(/_/g, "/")), (c) => c.charCodeAt(0));
const sameKey = (sub) => {
  const have = sub.options?.applicationServerKey;
  if (!have) return false;
  const a = new Uint8Array(have);
  return a.length === wanted.length && a.every((v, i) => v === wanted[i]);
};
async function post(body) {
  let r;
  try {
    r = await fetch("/api/owner/push", { method: "POST", mode: "same-origin", headers: { "Content-Type": "application/json", "X-Fleet-Page": key }, body: JSON.stringify(body) });
  } catch {
    throw new Error("No answer from fleet. Check your connection, then try again.");
  }
  const a = await r.json().catch(() => ({}));
  if (!r.ok || a.error) throw new Error(a.error || "Fleet did not take that. Try again in a minute.");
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
const WORDS = { get: "Turn on", stop: "Turn off", look: "Look again" };
const show = (next, stands, text = "") => {
  act = next; line.textContent = stands; button.textContent = WORDS[next] || "Turn on"; button.disabled = !next;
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
    if (known === true) return show("stop", "On", Notification.permission === "granted" ? "" : BLOCKED);
    if (known !== false) throw new Error("The console did not say whether it knows this device.");
    return show("get", "Off");
  }
  if (Notification.permission === "denied") return show(null, "Blocked", BLOCKED);
  show("get", "Off", sub ? "The key changed: press to switch them on again." : "");
}
async function get() {
  // First await in the press: iOS shows the question only straight from a tap.
  if (Notification.permission !== "granted" && (await Notification.requestPermission()) !== "granted") return draw();
  let sub = await current();
  if (sub && !sameKey(sub)) { await forget(sub); sub = null; }
  try {
    sub ??= await (await ready()).pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: wanted });
  } catch {
    throw new Error("This phone did not turn messages on. Try again in a minute.");
  }
  await enrol(sub);
  await test();
}
async function test() {
  const sub = await current();
  if (!sub) return draw();
  try {
    await post({ action: "test", endpoint: sub.endpoint });
    show("stop", "On", "A test message is on its way.");
  } catch (err) { show("stop", "On", "The test failed: " + err.message); }
}
async function stop() {
  const sub = await current();
  if (sub) await forget(sub);
  await draw();
}
const run = async (what) => {
  button.disabled = tester.disabled = true;
  try { await what(); } catch (err) { show("look", "Not known", err.message); }
};
function mount() {
  const box = document.getElementById("push");
  if (!box) return;
  [button, tester] = box.querySelectorAll("button"); status = box.querySelector("[role=status]"); line = box.closest("details").querySelector("summary span");
  if (!worker || !("PushManager" in window) || !("Notification" in window)) {
    show(null, worker ? "Not set up" : "Needs HTTPS", worker ? "On an iPhone or iPad: press " + HOME_STEPS + ", and open fleet from there."
      : "The browser takes no messages from a page without HTTPS: see About this connection, below.");
    button.hidden = true;
    return;
  }
  wanted = bytes(box.dataset.pushKey);
  button.onclick = () => { const what = { get, stop, look: draw }[act]; if (what) run(what); };
  tester.onclick = () => run(test);
  run(draw);
}
mount();
document.addEventListener("swapped", mount);
})();
