(() => {
const $ = s => document.querySelector(s), field = s => $("#file-" + s), key = document.body.dataset.key;
if (!key) return;
const store = window.sessionStorage, slot = id => "arc.decide.draft." + id;
function drafts() {
  for (const box of document.querySelectorAll("main .card[data-id] textarea[data-draft]"))
    if (box.value ||= store?.getItem(slot(box.closest(".card").dataset.id)) || "") box.closest("details").open = true;
}
drafts();
document.addEventListener("swapped", drafts);
document.addEventListener("input", ev => {
  const box = ev.target.closest?.("textarea[data-draft]"), id = box?.closest(".card[data-id]")?.dataset.id;
  if (id) box.value ? store?.setItem(slot(id), box.value) : store?.removeItem(slot(id));
});
let busy = false;
document.addEventListener("click", async ev => {
  const b = ev.target.closest("button[data-decide]");
  if (!b || busy) return;
  const act = b.dataset.decide, card = b.closest(".card[data-id]"), id = card?.dataset.id, rev = Number(card?.dataset.rev);
  const say = (t, bad) => {
    const said = $("#said"); if (!said) return;
    // Beside the button he pressed; a redrawn card takes it at its foot, and a card that left keeps the line at the top.
    if (b.isConnected) b.after(said); else if (act !== "file") $('.card[data-id="' + id + '"]')?.append(said);
    said.textContent = t; said.className = bad ? "said bad" : "said";
  };
  const val = sel => (card?.querySelector(sel)?.value || "").trim(), draft = () => val("textarea[data-draft]");
  let body;
  if (act === "file") {
    // From a task's card: his answer to the agent that works on it.
    const {to} = b.dataset;
    body = to ? {to, title: "My answer about " + id, context: draft()} : {to: field("to")?.value.trim(), title: field("title")?.value.trim(), context: field("context")?.value.trim()};
    if (!body.to || !body.title || !body.context) return say(to ? "Write your answer first." : "Name an agent, what you need, and why.", true);
  } else if (act === "ask") {
    body = {to: b.dataset.to, title: "What exactly do you need from me?", context: "About your ask " + id + ": it does not say what I should do. Answer with the one thing to do, where, and how long it takes. Then file it again (fleet asks add, with --do, --where and --takes) and close the old one."};
  } else if (act === "revise") {
    body = {id, rev, title: val('input[data-field="title"]'), context: val('textarea[data-field="context"]')};
    if (!body.title || !body.context) return say("A title and the context, then save.", true);
  } else if (act === "dismiss") {
    body = {id, kind: b.dataset.kind, because: draft() || card.dataset.said || "", send: b.value};
  } else if (act === "later") {
    body = {id, kind: b.dataset.kind, later: true};
  } else if (act === "withdraw") {
    body = {id, because: draft()};
    if (!body.because) return say("Say why first.", true);
  } else if (act === "verdict") {
    if (!(Number.isInteger(rev) && rev > 0)) return say("Reload the page, then answer.", true);
    body = {id, choice: b.dataset.choice, comment: draft(), rev};
    if (body.choice === "own-words" && !body.comment) return say("Write your answer first.", true);
  } else if (act === "comment") {
    body = {id, text: draft()};
    if (!body.text) return say("Type the comment first.", true);
  } else body = {id};
  // What he typed, and no button's words, is kept as his; the door drops what is no field of the press.
  if (act !== "ask") body.said = act !== "revise" && draft() || body.context;
  // The same request sent again keeps its `once`, as a room's message does, so it is filed one time.
  const uk = (act === "file" || act === "ask") && "fleet.once.file";
  let mine;
  if (uk) {
    const words = JSON.stringify(body);
    let u;
    try { u = JSON.parse(localStorage[uk]); } catch {}
    body.once = sendKey(u?.[0] === words ? u[1] : null);
    mine = JSON.stringify([words, body.once]);
    try { localStorage[uk] = mine; } catch {}
  }
  // An answer takes away only what was sent: what he writes while it is on its way stays.
  const was = draft();
  busy = document.body.ariaBusy = true; if (card) card.style.opacity = ".5"; say(["later", "withdraw", "revise"].includes(act) ? "…" : "Sending your answer…");
  let ok = false, again = false, bad = true, msg = "Not known whether it was saved. Look again.";
  try {
    const r = await fetch("/api/decisions/" + ({ask: "file", later: "dismiss"}[act] || act), {method:"POST",mode:"same-origin",headers:{"Content-Type":"application/json","X-Fleet-Page":key,...win?.headers()}, body: JSON.stringify(body)});
    const a = await r.json().catch(() => ({error: msg, code: "unknown"}));
    ok = r.ok && !a.error;
    again = r.status === 409 || a.code === "unknown";
    const to = card?.dataset.who || "the agent", sent = "Sent to " + (a.to || to) + ".";
    const done = {file: sent, ask: sent, verdict: sent, comment: sent + " The card stays open.", revise: "Saved, revision " + (a.rev || "?") + ".",
                  withdraw: "Withdrawn.", dismiss: b.value ? sent : "Done. It is closed.", later: "Back " + (a.back || "later") + "."}[act];
    msg = ok ? (a.delivery_error ? "Recorded, but not delivered: " + a.delivery_error
                : (a.said || a.warning || done || "Sent again."))
             : (a.error || "Not recorded.");
    bad = !ok || !!a.delivery_error || !!a.warning;
    say(msg, bad);
  } catch (e) { again = !e.said; msg = e.said || msg; say(msg, true); }
  if (ok && uk) try { if (localStorage[uk] === mine) localStorage.removeItem(uk); } catch {}
  if (ok && act !== "deliver" && act !== "later" && card) {
    const box = card.querySelector("textarea[data-draft]");
    if (draft() === was) { store?.removeItem(slot(id)); if (box) box.value = ""; }
  }
  if (ok && act === "file" && !card) for (const s of ["to", "title", "context"]) if (field(s)?.value.trim() === body[s]) field(s).value = "";
  const leaves = ["verdict", "dismiss", "later"].includes(act);
  if (ok || again) {
    try { await refresh(); } catch {}
    if (ok && !win && leaves && document.contains(card)) location.reload();
    say(msg, bad);
  }
  busy = document.body.ariaBusy = false;
  if (document.contains(card)) card.style.opacity = "";
});
})();
