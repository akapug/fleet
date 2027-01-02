// A page's parts (Page.parts): a section the server draws without waiting on its source, named by
// the address that answers it alone (data-part). Each is asked for ONCE, as the page loads or is
// redrawn by his act (console.js refresh), and put in place of its holder. No timer is set: nothing polls.
// An agent's row is drawn closed, with its name and its link: opened, it gets a holder (data-opens) here, and its
// link's page draws the element of the same id. What an agent said to him, in its row on Home, opens the same way.
const ROW = ":is(.ag-list,.go)>details[data-seat]", part = d => d.querySelector(":scope>div[id]");
const had = {}, open = new Set([...all(ROW + "[open]")].map(d => d.dataset.seat)), SAID = ".press-said,form.ask";
// What a redraw of the page (console.js swap) takes out of main is read back here, in the same turn.
const gone = new MutationObserver(() => {});
gone.observe(document.querySelector("main"), {childList: true});
// An answer, and an open question, stay at their agent when what holds them is drawn anew; one whose agent is not drawn
// stands at the top.
function keep(nodes, root) {
  for (const n of nodes) {
    const seat = (n.closest("[data-seat]:is(.pane,details)") || n.previousElementSibling?.closest("details[data-seat]"))?.dataset.seat,
      // What is drawn anew may be the agent's opened part alone (#at-NAME), which names no agent of its own.
      own = seat && '[data-seat="' + CSS.escape(seat) + '"]:is(.pane,details),#at-' + CSS.escape(seat),
      at = own && (root.matches?.(own) ? root : root.querySelector(own));
    const after = at?.querySelector(".ph,p.ag-act");
    if (after) after.after(n);
    else if (at) at.append(n);
    else (root.querySelector("main .sheet,main .panel,main") || root).prepend(n);
  }
}
// The holder an opened row's part comes into, under its summary. Until then the name is the row's one link, so it is
// reached by Tab only where no script runs.
function hold() {
  for (const a of all(ROW + ">summary a")) a.tabIndex = -1;
  for (const d of all(ROW + "[open]")) {
    if (part(d)) continue;
    const row = d.firstElementChild, held = document.createElement("div"), wait = held.appendChild(document.createElement("p"));
    held.id = "at-" + d.dataset.seat;
    held.dataset.opens = wait.dataset.partWait = "";
    wait.appendChild(document.createElement("a")).href = row.querySelector("a").href;
    wait.firstChild.textContent = "Open its page";
    row.after(held);
  }
}
function named() {
  const name = location.hash.startsWith("#at-") && decodeURIComponent(location.hash.slice(4));
  const d = name && document.querySelector('.ag-list>details[data-seat="' + CSS.escape(name) + '"]');
  if (d) d.open = true;
  if (!location.hash.startsWith("#g-")) return;
  const at = document.getElementById(decodeURIComponent(location.hash.slice(1)));
  if (at) {
    for (let fold = at.closest("details"); fold; fold = fold.parentElement?.closest("details")) fold.open = true;
    mark(at);
    at.scrollIntoView();
  } else {
    // The question stands in a part not yet asked for: open its fold, and parts() fetches it and scrolls there.
    for (const fold of all("details:not([open])")) if (fold.querySelector(":scope>[data-opens]")) fold.open = true;
  }
}
function mark(el) {
  el.classList.add("gd-mark");
  setTimeout(() => el.classList.remove("gd-mark"), 2500);
}
// He is at something in an opened part: an act's form, or the box with his words or his cursor in it.
const busy = held => [...held.querySelectorAll("form")].some(f => f.id !== "write" || f.elements.text.value || f.elements.text === document.activeElement);
function parts() {
  hold();
  for (let held of all("main [data-part],main details[open]>[data-opens]")) {
    const raw = held.dataset.part, id = held.id, row = raw == null;
    const url = row ? held.querySelector("a").href : raw.startsWith("/") ? raw : location.pathname + "?part=" + encodeURIComponent(raw);
    delete held.dataset.part;
    delete held.dataset.opens;
    let wait = held.querySelector("[data-part-wait]");
    if (row) wait.replaceChildren("opening ", wait.lastElementChild);
    // An open row stands as it was while a page that refreshed itself asks again, and longer while he is at something in it.
    if (row && had[id]) {
      keep(held.querySelectorAll(SAID), had[id]);
      held.replaceWith(had[id]);
      held = had[id];
      if (busy(held)) continue;
    }
    fetch(url, {headers: win?.headers()}).then(r => r.text()).then(text => {
      const got = new DOMParser().parseFromString(text, "text/html").getElementById(id);
      if (!held.isConnected || busy(held)) return;
      if (!got) throw 0;
      keep(held.querySelectorAll(SAID), got);
      // What was said of his last press stands under the same words.
      const told = held.querySelector("form #said"), words = p => p.querySelector(":scope>.words")?.textContent;
      if (told && words(held) === words(got)) got.querySelector("#said")?.replaceWith(told);
      held.replaceWith(got);
      if (row) {
        had[id] = got;
        // The form of the helper limit opens over the list he is on, and closes to it.
        const cap = got.querySelector('a[href*="&cap="]');
        if (cap) cap.href = cap.getAttribute("href").replace(/seat=[^&]*&/, "");
      }
      settle();
      if (got.querySelector("form[data-seat]")) import("/console_box.js").then(() => document.dispatchEvent(new Event("fleet:back")));
      const at = location.hash && document.getElementById(location.hash.slice(1));
      if (at && got.contains(at)) { mark(at); at.scrollIntoView(); }
    }).catch(() => {
      wait?.firstChild.replaceWith("Not answered: ");
      if (row) held.dataset.opens = "";
    });
  }
}
named();
parts();
addEventListener("hashchange", named);
document.addEventListener("swapped", () => {
  for (const d of all(ROW)) d.open = open.has(d.dataset.seat);
  for (const {removedNodes} of gone.takeRecords())
    for (const n of removedNodes) if (n.querySelectorAll) keep(n.matches(SAID) ? [n] : n.querySelectorAll(SAID), document);
  parts();
});
document.addEventListener("toggle", ({target: d}) => {
  if (d.matches(ROW)) {
    open[d.open ? "add" : "delete"](d.dataset.seat);
    // Home has one box a page: a row he opens closes the other, and a closed one keeps no part. His words in it wait where
    // console_box.js keeps them.
    if (d.matches(".saying")) {
      if (d.open) for (const o of all(".saying[open]")) o.open = o === d;
      else { delete had["at-" + d.dataset.seat]; part(d)?.remove(); }
    }
  }
  parts();
}, true);
document.addEventListener("click", e => {
  const a = e.target.closest(ROW + ">summary a"), d = a?.closest("details");
  if (d && !e.ctrlKey && !e.metaKey && !e.shiftKey) { e.preventDefault(); d.open = !d.open; }
});
