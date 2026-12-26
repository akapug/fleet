// The charts under a pointer (crate::nodes_page): one line and one readout for every open track, a drag to zoom, a double
// press to leave the zoom. The page works without this; it only reads the values each path carries (data-v).
// The boxes he opened also stay in this browser: an address naming none brings them back, one naming some wins.
{
  const q = new URLSearchParams(location.search);
  const keep = open => { try { localStorage.setItem("nodes.open", open); } catch {} };
  let had;
  try { had = localStorage.getItem("nodes.open"); } catch {}
  if (q.has("open")) keep(q.get("open"));
  else if (had) {
    q.set("open", had);
    document.documentElement.style.visibility = "hidden";
    location.replace("?" + q + location.hash);
  }
  // A link of the page itself that names no box is a close. The menu's links are outside main, and bring them back.
  addEventListener("click", e => {
    const a = e.target.closest?.("main a");
    if (a?.pathname === "/nodes") keep(new URLSearchParams(a.search).get("open") || "");
  });
}
{
  const all = s => document.querySelectorAll(s);
  let box, from;
  const clear = () => { all(".now-line,.drag").forEach(e => e.remove()); box?.remove(); box = null; };
  const at = (p, x) => { const r = p.getBoundingClientRect(); return Math.min(1, Math.max(0, (x - r.left) / r.width)); };
  const bar = (p, cls, l, w) => { const e = document.createElement("i"); e.className = cls; e.style.left = l * 100 + "%"; if (w) e.style.width = w * 100 + "%"; p.append(e); };
  const asked = () => new URLSearchParams(location.search);
  const go = (f, t) => {
    const q = asked();
    for (const k of ["from", "to", "range"]) if (f || k !== "range") q.delete(k);
    if (f) { q.set("from", Math.round(f)); q.set("to", Math.round(t)); }
    location.search = q;
  };
  const time = (p, x) => +p.dataset.from + (p.dataset.to - p.dataset.from) * x;
  addEventListener("pointermove", e => {
    const p = e.target.closest?.(".plot[data-from]");
    clear();
    if (from && (!p || !e.buttons)) from = 0;
    if (!p || e.pointerType === "touch") return;
    const x = at(p, e.clientX), says = [new Date(time(p, x) * 1000).toLocaleString(undefined, { month: "short", day: "numeric", hour: "numeric", minute: "2-digit", timeZoneName: "short" })];
    all(".plot[data-from]").forEach(q => bar(q, "now-line", x));
    if (from) bar(p, "drag", Math.min(x, from), Math.abs(x - from));
    p.closest("td").querySelectorAll(".track").forEach(t => {
      const parts = [...t.querySelectorAll("path[data-v]")].map(l => { const v = l.dataset.v.split(","); return [l.dataset.n, v[Math.min(v.length - 1, Math.floor(x * v.length))]]; }).filter(l => l[1] !== "0" || l[0] === "used");
      if (parts.length) says.push(t.querySelector("h4").textContent + ": " + parts.map(l => l[0] + " " + (l[1] || "unread")).join(", "));
    });
    box = document.createElement("div");
    box.className = "readout";
    box.textContent = says.join("\n");
    document.body.append(box);
    box.style.left = Math.min(innerWidth - box.offsetWidth - 8, e.clientX + 14) + "px";
    box.style.top = Math.min(innerHeight - box.offsetHeight - 8, e.clientY + 16) + "px";
  });
  addEventListener("pointerdown", e => { const p = e.target.closest?.(".plot[data-from]"); if (p && e.pointerType !== "touch") { from = at(p, e.clientX) || 1e-6; e.preventDefault(); } });
  addEventListener("pointerup", e => {
    const p = e.target.closest?.(".plot[data-from]"), f = from;
    from = 0;
    if (!f || !p) return;
    const a = time(p, f), b = time(p, at(p, e.clientX));
    if (Math.abs(b - a) > 120) go(Math.min(a, b), Math.max(a, b));
  });
  addEventListener("dblclick", e => { if (e.target.closest?.(".plot[data-from]") && asked().has("from")) go(); });
}
