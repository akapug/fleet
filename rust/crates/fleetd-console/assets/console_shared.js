// What only an open shared room asks for (src/chat/shared.rs): a call without an end counts its minutes between two draws, a
// thread opens under its message, and a card in the room is pressed as On You's are. A notification's link names one message, and the room opens at it.
import "/console_decide.js";
const all = (s, d = document) => [...d.querySelectorAll(s)], open = new Set();
const count = () => {
  for (const s of all("#rows [data-since]")) {
    const m = Math.floor((Date.now() - s.dataset.since) / 6e4);
    if (m >= 5) s.textContent = s.dataset.no + (m < 120 ? m + " minutes" : m < 2880 ? Math.floor(m / 60) + " hours" : Math.floor(m / 1440) + " days");
  }
};
const tick = () => { count(); setTimeout(tick, 1e4); };
tick();
// The answers in a thread, as the page of that thread draws them after its message.
const show = async a => {
  const root = a.closest("article"), box = Object.assign(document.createElement("div"), {className: "thread"});
  try {
    const page = new DOMParser().parseFromString(await (await fetch(a.href, {headers: win?.headers()})).text(), "text/html");
    box.append(...all("#rows > article", page).filter(e => e.dataset.id !== root.dataset.id));
  } catch { return location.assign(a.href); }
  // Each speaker keeps the colour it has in the room.
  const tone = new Map(all("#rows > article[data-tone]").map(a => [a.querySelector("b").textContent, a.dataset.tone]));
  for (const one of box.children) if (tone.has(one.querySelector("b").textContent)) one.dataset.tone = tone.get(one.querySelector("b").textContent);
  all(".thread", root).forEach(b => b.remove());
  if (open.has(root.dataset.id)) root.append(box);
  settle(); count();
};
document.addEventListener("click", ev => {
  const a = ev.target.closest("a[data-thread]"), root = a?.closest("article");
  if (!a) return;
  ev.preventDefault();
  if (open.delete(root.dataset.id)) all(".thread", root).forEach(b => b.remove());
  else { open.add(root.dataset.id); show(a); }
});
// A press puts the page's one line of answer beside the button; the draw that takes the card, or his next words, bring it back.
const one = (s, d = document) => d.querySelector(s), said = one("#said");
for (const what of ["submit", "fleet:chat-drawn"]) document.addEventListener(what, () => {
  if (said && (what === "submit" ? said.closest(".card") : !one("#said"))) one("form.post")?.after(said);
}, true);
// A draw brings a message anew when its count of answers changed: its thread opens again as it was, and vote cards update in place.
document.addEventListener("fleet:chat-drawn", ev => {
  const pg = ev.detail;
  if (pg) {
    const v = one(".votes"), nv = one(".votes", pg);
    if (nv) {
      if (!v) one("#rows")?.before(nv);
      else if (v.dataset.v !== nv.dataset.v) { v.replaceChildren(...nv.childNodes); v.dataset.v = nv.dataset.v; }
    } else v?.remove();
  }
  all("#rows a[data-thread]").forEach(a => {
    const root = a.closest("article");
    if (open.has(root.dataset.id) && !root.querySelector(".thread")) show(a);
  });
});
const at = () => {
  const id = location.hash.replace("#", ""), to = id && one('#rows [data-id="' + CSS.escape(id) + '"]');
  if (!to) return;
  to.scrollIntoView({block: "center"});
  to.classList.add("flash");
  setTimeout(() => to.classList.remove("flash"), 1500);
};
addEventListener("hashchange", at);
at();
