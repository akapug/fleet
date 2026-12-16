// Copied from gen3 fleetd/console.js at 7de2de59df72 (duty 12 slice 1, the chat page); behaviour unchanged.
// What every page carries: times in the reader's zone, a chat room opened at its newest row, a refresh on his own act that
// keeps whatever he typed, and the chat beacon (the title's unread count and the icon's dot come drawn; a refresh carries them
// over, and raises a notification on a new mention where he allowed one). A chat room adds console_chat.js.
//
// NOTHING POLLS (owner, 11-11; the guard is console.page_budget_pollers). This script sets no timer: the page asks again only
// when he acts, which is a write, a navigation, or coming back to the tab (visibilitychange/focus below). An idle page costs
// no request at all.
function settle() {
  for (const t of document.querySelectorAll("time[datetime]")) {
    const at = new Date(t.dateTime);
    if (!isNaN(at)) { t.textContent = at.toLocaleTimeString([], {hour: "2-digit", minute: "2-digit"}); t.title = at.toString(); }
  }
}
function bottom() { const r = document.getElementById("rows"); if (r) r.scrollTop = r.scrollHeight; if (r && getComputedStyle(r).overflowY === "visible") r.lastElementChild?.scrollIntoView(); }
// A field's key across a refresh: its form's write kind and seat, and its name.
const fieldKey = f => [f.form?.dataset.write, f.form?.dataset.seat, f.name].join("|");
const draftFields = () => document.querySelectorAll("main textarea, main input[name], main select[name]");
async function refresh() {
  const $ = (s, d = document) => d.querySelector(s);
  try {
    const page = new DOMParser().parseFromString(await (await fetch(location.href)).text(), "text/html");
    const rows = $("#rows"), list = $(".items");
    const held = rows && rows.scrollHeight - rows.scrollTop - rows.clientHeight < 40 ? null : rows?.scrollTop, top = list?.scrollTop, y = scrollY;
    // A draft he typed survives the swap, focused or not: only a field whose value differs from what the page drew is kept.
    // Single-choice selects have no defaultValue; absent a selected attribute, their first option is the drawn value.
    const drafts = new Map([...draftFields()]
      .filter(f => f.value !== (f.options ? (f.querySelector("[selected]") || f.options[0])?.value ?? "" : f.defaultValue))
      .map(f => [fieldKey(f), f.value]));
    const folds = new Set([...document.querySelectorAll("main details[open] > summary")].map(x => x.firstChild.textContent));
    $("main").innerHTML = $("main", page).innerHTML;
    for (const x of document.querySelectorAll("main details > summary")) if (folds.has(x.firstChild.textContent)) x.parentNode.open = true;
    // The stamp names the age of the data this page's tiles hold (server-side, in console.py's _stamp), with its unread
    // count and read span beside it: swap the whole stamp, or a refresh would leave those words at the old draw's.
    if ($(".asof")) $(".asof").innerHTML = $(".asof", page).innerHTML;
    document.title = page.title;
    $("link[rel=icon]").href = $("link[rel=icon]", page).href;
    const named = +page.body.dataset.mentions;
    if (named > +document.body.dataset.mentions && window.Notification?.permission === "granted") new Notification("fleet", {body: named + " chat rows name you", tag: "fleet-mention"});
    document.body.dataset.mentions = named;
    for (const f of draftFields()) if (drafts.has(fieldKey(f))) f.value = drafts.get(fieldKey(f));
    settle();
    const again = $("#rows");
    if (again) { if (held == null) again.scrollTop = again.scrollHeight; else again.scrollTop = held; }
    if ($(".items")) $(".items").scrollTop = top ?? 0;
    scrollTo(0, y);
    document.dispatchEvent(new Event("swapped"));
  } catch (e) { /* his next act tries again */ }
}
settle(); bottom();
// Coming back to the tab is his act: the page he left is read again then, and never on a timer.
document.addEventListener("visibilitychange", () => { if (!document.hidden) refresh(); });