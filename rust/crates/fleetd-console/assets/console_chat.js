// Copied from gen3 fleetd/console_chat.js at 7de2de59df72 (duty 12 slice 1, the chat page); behaviour unchanged.
// A chat room's own script. Reading: the room opens at "new since you last looked" when there is one, a Latest button while
// he is scrolled up, a reply's quote jumps to the row it answers, and a "notify me" for the beacon. Writing, when the page
// carries its token, to this console's own listener (console.py `_write`, the door's handlers): post, reply, react, message a
// seat, @ completion, and the read mark on his own gesture. One react bar moves to the row he points at, so a row carries no
// buttons. Nothing is fetched until he acts; a write answers with one refresh of the page.
(() => {
const $ = s => document.querySelector(s), on = document.addEventListener.bind(document), el = t => document.createElement(t);
const cap = {capture: true, passive: true};
const room = () => $("section.room[data-room]"), text = () => $('form[data-write] textarea');
$("#new")?.scrollIntoView({block: "start"});
function latest() {
  const rows = $("#rows"), last = rows?.lastElementChild, b = $("button.jump");
  if (b && last) b.hidden = last.getBoundingClientRect().top < Math.min(innerHeight, rows.getBoundingClientRect().bottom) + 80;
}
on("scroll", latest, cap);
on("click", ev => {
  if (ev.target.closest("button.jump")) { bottom(); latest(); return; }
  const row = ev.target.closest(".txt")?.parentNode, to = row?.dataset.reply && $('#rows article[data-id="' + CSS.escape(row.dataset.reply) + '"]');
  if (to) { to.scrollIntoView({block: "center"}); to.classList.add("flash"); setTimeout(() => to.classList.remove("flash"), 1500); }
});
// The beacon's notification asks his leave once, from his own press (a browser asks only on a gesture, and only on the desk's
// loopback address: the phone's plain-http address has no notifications).
function offer() {
  if (window.Notification?.permission !== "default" || $("button.notify")) return;
  const n = el("button"); n.type = "button"; n.className = "notify"; n.textContent = "Notify me when a row names me";
  n.onclick = () => Notification.requestPermission().then(() => n.remove());
  $("section.room h2")?.after(n);
}
// Drag the room list. Width is remembered (arc.rail.chat); a double-click clears it. The phone hides the handle in CSS.
function rail(){const h=$("#chatrail"),g=$(".chat");if(!h||!g||h.wired)return;h.wired=1;
  const k="arc.rail.chat",c=n=>Math.max(180,Math.min(g.clientWidth>>1,n|0));
  let w=+localStorage[k]||0,put=n=>g.style.setProperty("--railw",(w=c(n))+"px");
  if(w)put(w);
  h.ondblclick=()=>{localStorage[k]=0;g.style.removeProperty("--railw")};
  h.onpointerdown=e=>{if(e.button)return;h.setPointerCapture(e.pointerId);const x=e.clientX,a=g.firstElementChild.clientWidth;
    h.onpointermove=v=>put(a+v.clientX-x);
    h.onpointerup=()=>{localStorage[k]=w;h.onpointermove=h.onpointerup=null}};}
rail(); offer(); latest();
on("swapped", () => { offer(); latest(); rail(); });
const key = document.body.dataset.key;
if (!key) return;
let reply = null, acked = "", ac = [], aci = 0;
async function send(path, body, quiet) {
  const said = $("#said");
  if (said && !quiet) { said.textContent = "…"; said.className = "said"; }
  try {
    const r = await fetch(path, {method: "POST", headers: {"Content-Type": "application/json", "X-Fleet-Page": key}, body: JSON.stringify(body)});
    const a = await r.json().catch(() => ({error: "The console said " + r.status + "."}));
    if (said && (!quiet || a.error)) { said.textContent = a.error || a.said || "Done."; said.className = a.error ? "said bad" : "said"; }
    return !a.error;
  } catch (e) { if (said) { said.textContent = "No answer from the console."; said.className = "said bad"; } return false; }
}
// The reply line above the composer: who and what it answers, and a way out (Esc too). Drawn again after each refresh.
function drawReply() {
  const f = $('form[data-write="chat"]');
  if (!f) return;
  let line = $("p.replying");
  if (!reply) { line?.remove(); return; }
  if (!line) { line = el("p"); line.className = "replying"; f.before(line); }
  line.textContent = "Replying to " + reply.who + ": " + reply.text.slice(0, 80) + " ";
  const x = el("button"); x.type = "button"; x.textContent = "✕"; x.title = "Cancel (Esc)";
  x.onclick = () => { setReply(null); text()?.focus(); };
  line.append(x);
}
function setReply(row) {
  const t = text(), seed = reply ? "@" + reply.who + " " : "";
  if (t && seed && t.value.startsWith(seed)) t.value = t.value.slice(seed.length);
  reply = row && {id: row.dataset.id, who: row.querySelector(".meta b")?.textContent || "", text: row.querySelector(".txt")?.textContent || ""};
  if (t && reply && !t.value.includes("@" + reply.who)) t.value = "@" + reply.who + " " + t.value;
  drawReply();
}
// The one react bar: the room's react set and a reply, moved to whichever row he points at or taps.
const bar = el("span");
bar.className = "reacts";
function fillBar() {
  bar.replaceChildren(...(room()?.dataset.reacts || "").split(" ").filter(Boolean).concat("↩").map(e => {
    const b = el("button"); b.type = "button"; b.className = "react"; b.textContent = e;
    b.title = e === "↩" ? "Reply to this row" : "React " + e;
    return b;
  }));
}
fillBar();
on("pointerover", ev => {
  const row = ev.target.closest?.("#rows article[data-id]");
  if (row && bar.parentNode !== row.firstChild) row.firstChild.append(bar);
});
bar.addEventListener("click", async ev => {
  const b = ev.target.closest("button"), row = bar.closest("article"), r = room();
  if (!b || !row || !r) return;
  if (b.textContent === "↩") { setReply(row); text()?.focus(); return; }
  if (await send("/api/owner/react", {room: r.dataset.room, id: row.dataset.id, emoji: b.textContent})) refresh();
});
// @ completion from the roster's names on the page: exact tokens only, up to eight, arrows and Enter or Tab to pick.
function token(t) {
  const m = /(^|\s)@([\w.-]*)$/.exec(t.value.slice(0, t.selectionStart));
  return m && {frag: m[2].toLowerCase(), start: t.selectionStart - m[2].length - 1, end: t.selectionStart};
}
function drawAc(t) {
  const k = token(t), names = (room()?.dataset.names || "").split(" ").filter(Boolean);
  ac = k ? names.filter(n => n.toLowerCase().startsWith(k.frag)).slice(0, 8) : [];
  let box = $("div.ac");
  if (!ac.length) { box?.remove(); return; }
  if (!box) { box = el("div"); box.className = "ac"; t.form.before(box); }
  aci = Math.min(aci, ac.length - 1);
  box.replaceChildren(...ac.map((n, i) => { const d = el("div"); d.textContent = "@" + n; d.className = i === aci ? "on" : ""; d.onmousedown = e => { e.preventDefault(); pick(t, i); }; return d; }));
}
function pick(t, i) {
  const k = token(t);
  if (!k) return;
  t.value = t.value.slice(0, k.start) + "@" + ac[i] + " " + t.value.slice(k.end);
  const at = k.start + ac[i].length + 2;
  t.setSelectionRange(at, at);
  ac = []; $("div.ac")?.remove();
}
on("input", ev => { if (ev.target.matches("form[data-write] textarea")) { aci = 0; drawAc(ev.target); } });
on("keydown", ev => {
  const t = ev.target;
  if (!t.matches?.("form[data-write] textarea")) return;
  if (ac.length && (ev.key === "ArrowDown" || ev.key === "ArrowUp")) { aci = (aci + (ev.key === "ArrowDown" ? 1 : ac.length - 1)) % ac.length; drawAc(t); ev.preventDefault(); }
  else if (ac.length && (ev.key === "Enter" || ev.key === "Tab")) { pick(t, aci); ev.preventDefault(); }
  else if (ev.key === "Escape") { if (ac.length) { ac = []; $("div.ac")?.remove(); } else setReply(null); }
  else if (ev.key === "Enter" && !ev.shiftKey && !ev.isComposing) { ev.preventDefault(); t.form.requestSubmit(); }
});
on("submit", async ev => {
  const f = ev.target;
  if (!f.matches("form[data-write]")) return;
  ev.preventDefault();
  const t = f.querySelector("textarea"), words = t.value.trim(), r = room();
  if (!words) return;
  const ok = f.dataset.write === "dm" ? await send("/api/owner/dm", {seat: f.dataset.seat, text: words})
    : reply ? await send("/api/owner/reply", {room: r.dataset.room, to: reply.id, text: words})
    : await send("/api/owner/chat", {room: r.dataset.room, text: words});
  if (!ok) return;
  t.value = ""; reply = null; drawReply();
  await refresh(); bottom();
});
// The read mark moves only on his own gesture, in a visible, focused room with rows past it: a load, a refresh or a script
// never spends his unread (the old console's rule).
function seen(ev) {
  const r = room(), at = r && r.dataset.unread && r.dataset.room + "@" + r.dataset.unread;
  if (!at || !ev.isTrusted || document.hidden || !document.hasFocus() || at === acked) return;
  acked = at;
  send("/api/owner/chat/read", {room: r.dataset.room}, true).then(ok => { if (!ok) acked = ""; });
}
for (const k of ["pointerdown", "keydown", "wheel", "touchmove"]) on(k, seen, cap);
on("swapped", () => { fillBar(); drawReply(); });
})();