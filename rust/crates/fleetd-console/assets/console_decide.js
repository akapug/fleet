(() => {
const $ = s => document.querySelector(s), key = document.body.dataset.key;
if (!key) return;
const store = window.sessionStorage, slot = id => "arc.decide.draft." + id;
function drafts() {
  for (const box of document.querySelectorAll("main .card[data-id] textarea[data-draft]"))
    if (!box.value) box.value = store?.getItem(slot(box.closest(".card").dataset.id)) || "";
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
  if(win && act!=="verdict")return;
  const say = (t, bad) => { const said = $("#said"); if (said) { said.textContent = t; said.className = bad ? "said bad" : "said"; } };
  const val = sel => (card?.querySelector(sel)?.value || "").trim(), draft = () => (card?.querySelector("textarea[data-draft]")?.value || "").trim();
  let body;
  if (act === "file") {
    body = {to: $("#file-to")?.value.trim(), title: $("#file-title")?.value.trim(), context: $("#file-context")?.value.trim()};
    if (!body.to || !body.title || !body.context) { say("Name an agent, what you need in one line, and why.", true); return; }
  } else if (act === "ask") {
    body = {to: b.dataset.to, title: "What exactly do you need from me?", context: "About your ask " + id + ": it does not say what I should do. Answer with the one thing to do, where, and how long it takes. Then file it again (fleet asks add, with --do, --where and --takes) and close the old one."};
  } else if (act === "revise") {
    body = {id, rev, title: val('input[data-field="title"]'), context: val('textarea[data-field="context"]')};
    if (!body.title || !body.context) { say("A title and the context, then save.", true); return; }
  } else if (act === "withdraw" || act === "dismiss") {
    body = {id, because: draft() || (act === "dismiss" && card.dataset.said) || ""};
    if (!body.because) { say("Say why in the box first.", true); return; }
  } else if (act === "verdict") {
    if (!(Number.isInteger(rev) && rev > 0)) { say("This card's revision is unknown: reload the page before you answer.", true); return; }
    body = {id, choice: b.dataset.choice, comment: draft(), rev};
    if (body.choice === "own-words" && !body.comment) { say("Write your answer in the box first.", true); return; }
  } else if (act === "comment") {
    body = {id, text: draft()};
    if (!body.text) { say("Type the comment first.", true); return; }
  } else body = {id};
  busy = true; if (card) card.style.opacity = ".5"; say("…");
  let ok = false, again = false, bad = true, msg = "";
  try {
    const r = await fetch("/api/decisions/" + (act === "ask" ? "file" : act), {method:"POST",mode:"same-origin",headers:{"Content-Type":"application/json","X-Fleet-Page":key,...win?.headers()}, body: JSON.stringify(body)});
    const a = await r.json().catch(() => ({error: "The console said " + r.status + "."}));
    ok = r.ok && !a.error;
    again = r.status === 409;
    const to = card?.dataset.who || "the agent", sent = "Sent to " + (a.to || to) + ".";
    const done = {file: sent, ask: sent, verdict: sent, comment: sent + " The card stays open.", revise: "Saved, revision " + (a.rev || "?") + ".",
                  withdraw: "Withdrawn.", dismiss: "Dismissed, and " + to + " was told."}[act];
    msg = ok ? (a.delivery_error ? "Recorded, but not delivered: " + a.delivery_error
                : (a.said || a.warning || done || "Sent again."))
             : (a.error || "Not recorded.");
    bad = !ok || !!a.delivery_error || !!a.warning;
    say(msg, bad);
  } catch (e) { msg = "No answer from the console. Nothing was recorded."; say(msg, true); }
  if (ok && act !== "deliver" && card) {
    store?.removeItem(slot(id));
    const box = card.querySelector("textarea[data-draft]");
    if (box) box.value = "";
  }
  if (ok && act === "file") for (const f of ["#file-to", "#file-title", "#file-context"]) { const el = $(f); if (el) el.value = ""; }
  const leaves = act === "verdict" || act === "dismiss";
  if (ok || again) {
    try { if (typeof refresh === "function") await refresh(); else location.reload(); } catch (e) {}
    if (!win && leaves && document.contains(card)) location.reload();
    // The page itself says who got an answer: say it twice only when that line is out of sight.
    const note = act === "verdict" && !bad && $(".sent")?.getBoundingClientRect();
    if (msg && !(note && note.top > 0 && note.bottom < innerHeight)) say(msg, bad);
  }
  busy = false;
  if (document.contains(card)) card.style.opacity = "";
});
})();
