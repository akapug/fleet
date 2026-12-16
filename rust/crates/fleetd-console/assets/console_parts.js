// A page's parts (Page.parts): a section the server draws without waiting on its source, named by
// the address that answers it alone (data-part). Each is asked for ONCE, as the page loads or is
// redrawn by his act (console.js refresh), and put in place of its holder. No timer is set: nothing polls.
function parts() {
  for (const held of document.querySelectorAll("main [data-part]")) {
    const raw = held.dataset.part;
    const url = raw.startsWith("/") ? raw : location.pathname + "?part=" + encodeURIComponent(raw);
    delete held.dataset.part;
    fetch(url).then(r => r.text()).then(text => {
      const got = new DOMParser().parseFromString(text, "text/html").getElementById(held.id);
      if (!got || !held.isConnected) return;
      held.replaceWith(got);
      settle();
      const at = location.hash && document.getElementById(location.hash.slice(1));
      if (at && got.contains(at)) at.scrollIntoView();
    }).catch(() => { const w = held.querySelector("[data-part-wait]"); if (w) w.prepend("Not answered: "); });
  }
}
parts();
document.addEventListener("swapped", parts);
