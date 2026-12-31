const CARD = /^[A-Za-z0-9_.:-]{1,128}$/;
// A page of this console and nothing else: a second slash or a backslash would name another host.
const PAGE = /^\/[a-z][\w\/.?=&#%-]{0,200}$/;
const text = (x) => (typeof x === "string" ? x : "");
const target = (d) => (CARD.test(text(d?.card)) ? "/on-you?card=" + encodeURIComponent(d.card) : PAGE.test(text(d?.page)) ? d.page : "/on-you");

self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (event) => event.waitUntil(self.clients.claim()));

self.addEventListener("push", (event) => {
  // Always show something: a push that shows nothing costs the phone's trust in this subscription.
  let sent = {};
  try { sent = event.data?.json() ?? {}; } catch { /* not ours to read: the default text below is shown */ }
  const card = typeof sent?.card === "string" && CARD.test(sent.card) ? sent.card : null;
  const alarm = typeof sent?.alarm === "string" && sent.alarm ? sent.alarm : null;
  const id = typeof sent?.id === "string" && /^[0-9a-f]{12}$/.test(sent.id) ? sent.id : null;
  const words = alarm ? text(sent.text) : "", page = text(sent?.page);
  // The notice comes first: while the private network sleeps each word to the console may hang until the phone ends this worker.
  event.waitUntil(self.registration.showNotification(words ? alarm : "fleet", {
    body: !alarm && !card && sent?.kind === "test" ? "Test: this device gets fleet's messages." : words || (alarm ?? "A card is waiting on you."),
    icon: "/icon-192.png",
    badge: "/icon-192.png",
    tag: card ? "card:" + card : alarm ? "alarm:" + alarm + page : "fleet",
    renotify: true,
    data: { card, id, page, told: words && { title: alarm, text: words, at: Date.now() } },
  }).then(() => id && showed(id)).then(sayUnsaid));
});

// Tells the console this device showed or opened the message, with its signed-in cookie and the page key console_push.js left;
// a "shown" goes with `at`, the hour in milliseconds the phone showed it. True: the console answered, and the word is said
// (200, or a 4xx that says it never will be taken). False: the word did not arrive, offline or because the console could not
// take it. Unsaid is safe: offline or signed out stays quiet, and "shown" absence sends the message the other way too.
async function report(action, id, at) {
  try {
    const key = await (await (await caches.open("fleet-push")).match("/push-page-key"))?.text();
    if (!key) return false;
    const answer = await fetch("/api/owner/push", { method: "POST", mode: "same-origin", credentials: "same-origin", headers: { "Content-Type": "application/json", "X-Fleet-Page": key }, body: JSON.stringify({ action, id, ...(at ? { at } : {}) }) });
    if (answer.ok || (answer.status >= 400 && answer.status < 500)) return true;
  } catch { /* offline or signed out: unsaid */ }
  return false;
}

const UNSAID = "/push-unsaid", UNSAID_MAX = 20, ID = /^[0-9a-f]{12}$/;
async function unsaid() {
  try {
    const kept = JSON.parse(await (await (await caches.open("fleet-push")).match(UNSAID))?.text() ?? "[]");
    return Array.isArray(kept) ? kept.filter((k) => k && typeof k.id === "string" && ID.test(k.id)) : [];
  } catch { return []; }
}
async function keepUnsaid(id, at) {
  if (!ID.test(id)) return;
  try {
    const cache = await caches.open("fleet-push"), kept = (await unsaid()).filter((k) => k.id !== id);
    kept.push({ id, at });
    await cache.put(UNSAID, new Response(JSON.stringify(kept.slice(-UNSAID_MAX))));
  } catch { /* the cache refused: nothing more to keep */ }
}
// Says what was kept, the oldest first. What the console answered goes out; what it did not take stays for the next time.
async function sayUnsaid() {
  const kept = await unsaid();
  if (!kept.length) return;
  const left = [];
  for (const k of kept) if (!(await report("shown", k.id, k.at))) left.push(k);
  try {
    const cache = await caches.open("fleet-push");
    if (left.length) await cache.put(UNSAID, new Response(JSON.stringify(left)));
    else await cache.delete(UNSAID);
  } catch { /* it stays as it was */ }
}
// The phone showed `id` now: say it, and keep the word when it does not arrive.
async function showed(id) {
  const at = Date.now();
  if (!(await report("shown", id, at))) await keepUnsaid(id, at);
}

// A console page opened (console_push.js): say now what was kept.
self.addEventListener("message", (event) => {
  if (event.data === "fleet-push:page-open") event.waitUntil(sayUnsaid());
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const id = typeof event.notification.data?.id === "string" && /^[0-9a-f]{12}$/.test(event.notification.data.id) ? event.notification.data.id : null;
  const url = new URL(target(event.notification.data), self.location.origin).href;
  event.waitUntil((async () => {
    // The phone drops the words with the press: the page that opens says them once more (console_push.js).
    const told = event.notification.data?.told;
    if (told) await caches.open("fleet-push").then((c) => c.put("/push-told", new Response(JSON.stringify(told)))).catch(() => {});
    // Only a page already on this very card is brought forward. Any other console page is left alone: it may hold a draft.
    const open = (await self.clients.matchAll({ type: "window", includeUncontrolled: true })).find((c) => c.url === url);
    await (open ? (open.postMessage("told"), open.focus()) : self.clients.openWindow(url));
    if (id) await report("opened", id);
    await sayUnsaid();
  })());
});
