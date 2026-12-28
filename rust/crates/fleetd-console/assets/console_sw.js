const CARD = /^[A-Za-z0-9_.:-]{1,128}$/;
const target = (card) => (typeof card === "string" && CARD.test(card) ? "/on-you?card=" + encodeURIComponent(card) : "/on-you");

self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (event) => event.waitUntil(self.clients.claim()));

self.addEventListener("push", (event) => {
  // Always show something: a push that shows nothing costs the phone's trust in this subscription.
  let sent = {};
  try { sent = event.data?.json() ?? {}; } catch { /* not ours to read: the default text below is shown */ }
  const card = typeof sent?.card === "string" && CARD.test(sent.card) ? sent.card : null;
  const alarm = typeof sent?.alarm === "string" && sent.alarm ? sent.alarm : null;
  const id = typeof sent?.id === "string" && /^[0-9a-f]{12}$/.test(sent.id) ? sent.id : null;
  event.waitUntil(self.registration.showNotification("fleet", {
    body: !alarm && !card && sent?.kind === "test" ? "Test: this device gets fleet's messages." : (alarm ?? "A card is waiting on you."),
    icon: "/icon-192.png",
    badge: "/icon-192.png",
    tag: card ? "card:" + card : alarm ? "alarm:" + alarm : "fleet",
    renotify: true,
    data: { card, id },
  }).then(() => id && report("shown", id)));
});

// Tells the console this device showed or opened the message, with its signed-in cookie and the page key console_push.js left.
// Unsaid is safe: offline or signed out stays quiet, and "shown" absence sends the message the other way too.
async function report(action, id) {
  try {
    const key = await (await (await caches.open("fleet-push")).match("/push-page-key"))?.text();
    if (!key) return;
    await fetch("/api/owner/push", { method: "POST", mode: "same-origin", credentials: "same-origin", headers: { "Content-Type": "application/json", "X-Fleet-Page": key }, body: JSON.stringify({ action, id }) });
  } catch { /* offline or signed out: unsaid */ }
}

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const id = typeof event.notification.data?.id === "string" && /^[0-9a-f]{12}$/.test(event.notification.data.id) ? event.notification.data.id : null;
  const url = new URL(target(event.notification.data?.card), self.location.origin).href;
  event.waitUntil((async () => {
    // Only a page already on this very card is brought forward. Any other console page is left alone: it may hold a draft.
    const open = (await self.clients.matchAll({ type: "window", includeUncontrolled: true })).find((c) => c.url === url);
    await (open ? open.focus() : self.clients.openWindow(url));
    if (id) await report("opened", id);
  })());
});
