// Copied from gen3 fleetd/console_sensors.js: one EventSource on the page's own ?stream=1.
// No timer is set here: between changes nothing is asked.
(() => {
const box = document.querySelector(".sx[data-stream]"), url = box && box.dataset.stream;
if (!url || !window.EventSource) return;
let busy = false, again = false, lost = false, word = "connecting";
const show = () => { const l = document.getElementById("sx-link"), s = document.getElementById("sx-state");
if (l) l.className = "link " + (word === "live" ? "up" : "down");
if (s) s.textContent = word === "live" ? "live: redraws when this seat is fed" : word + ": the next change redraws it"; };
const swap = async () => {
  if (typeof refresh === "function") return refresh();
  const p = new DOMParser().parseFromString(await (await fetch(location.href)).text(), "text/html");
  const m = document.querySelector("main"), nm = p.querySelector("main");
  if (m && nm) m.innerHTML = nm.innerHTML;
  document.dispatchEvent(new Event("swapped"));
};
const pull = async () => { if (busy) { again = true; return; } busy = true;
try { await swap(); } finally { busy = false; show(); if (again) { again = false; pull(); } } };
const es = new EventSource(url);
es.addEventListener("hello", () => { word = "live"; show(); if (lost) { lost = false; pull(); } });
es.addEventListener("change", () => { word = "live"; pull(); });
es.addEventListener("gone", e => { word = "off (" + e.data + ")"; show(); es.close(); });
es.onerror = () => { lost = true; word = "reconnecting"; show(); };
document.addEventListener("swapped", show);
show();
})();
