// A page's parts (Page.parts): a section the server draws without waiting on its source, named by
// the address that answers it alone (data-part). Each is asked for ONCE, as the page loads or is
// redrawn by his act (console.js refresh), and put in place of its holder. No timer is set: nothing polls.
// An agent's row (data-opens) is asked for when he opens it: its link's page draws the element of the same id.
const had = {}, open = new Set, SAID = ".press-said,form.ask";
// What a redraw of the page (console.js swap) takes out of main is read back here, in the same turn.
const gone = new MutationObserver(() => {});
gone.observe(document.querySelector("main"), {childList: true});
// An answer, and an open question, stay at their agent when what holds them is drawn anew; one whose agent is not drawn
// stands at the top.
function keep(nodes, root) {
  for (const n of nodes) {
    const seat = (n.closest("[data-seat]:is(.pane,details)") || n.previousElementSibling?.closest("details[data-seat]"))?.dataset.seat,
      own = seat && '[data-seat="' + CSS.escape(seat) + '"]:is(.pane,details)',
      at = own && (root.matches?.(own) ? root : root.querySelector(own));
    const after = at?.querySelector(".ph,p.ag-act");
    if (after) after.after(n);
    else if (at) at.append(n);
    else (root.querySelector("main .sheet,main .panel,main") || root).prepend(n);
  }
}
function parts() {
  for (let held of all("main [data-part],main details[open]>[data-opens]")) {
    const raw = held.dataset.part, id = held.id, row = raw == null;
    const url = row ? held.querySelector("a").href : raw.startsWith("/") ? raw : location.pathname + "?part=" + encodeURIComponent(raw);
    delete held.dataset.part;
    delete held.dataset.opens;
    let wait = held.querySelector("[data-part-wait]");
    if (row) wait.replaceChildren("opening ", wait.lastElementChild);
    // An open row stands as it was while a page that refreshed itself asks again, and longer while a form is open in it.
    if (row && had[id]) {
      keep(held.querySelectorAll(SAID), had[id]);
      held.replaceWith(had[id]);
      held = had[id];
      if (held.querySelector("form")) continue;
    }
    fetch(url).then(r => r.text()).then(text => {
      const got = new DOMParser().parseFromString(text, "text/html").getElementById(id);
      if (!held.isConnected || held.querySelector("form")) return;
      if (!got) throw 0;
      keep(held.querySelectorAll(SAID), got);
      held.replaceWith(got);
      if (row) {
        had[id] = got;
        // The form of the helper limit opens over the list he is on, and closes to it.
        const cap = got.querySelector('a[href*="&cap="]');
        if (cap) cap.href = cap.getAttribute("href").replace(/seat=[^&]*&/, "");
      }
      settle();
      const at = location.hash && document.getElementById(location.hash.slice(1));
      if (at && got.contains(at)) at.scrollIntoView();
    }).catch(() => {
      wait?.firstChild.replaceWith("Not answered: ");
      if (row) held.dataset.opens = "";
    });
  }
}
parts();
document.addEventListener("swapped", () => {
  for (const d of all(".ag-list>details")) d.open = open.has(d.dataset.seat);
  for (const {removedNodes} of gone.takeRecords())
    for (const n of removedNodes) if (n.querySelectorAll) keep(n.matches(SAID) ? [n] : n.querySelectorAll(SAID), document);
  parts();
});
document.addEventListener("toggle", ({target: d}) => {
  if (d.matches(".ag-list>details")) open[d.open ? "add" : "delete"](d.dataset.seat);
  parts();
}, true);
document.addEventListener("click", e => {
  const a = e.target.closest(".ag-list summary a"), d = a?.closest("details");
  if (d && !e.ctrlKey && !e.metaKey && !e.shiftKey) { e.preventDefault(); d.open = !d.open; }
});
