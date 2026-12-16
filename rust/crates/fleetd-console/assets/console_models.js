// Models' own script: a model's role, its disqualification and undo, and the ranked reviewer fallback, in place (docs/console-parity.md
// item 15, the old console's views/models.mjs:366-376,278-347,391). Sent only with a page the loopback listener drew with its token
// (console.py `_shell`), so the phone's page carries none of it. Each press posts to this console's own listener, which runs the
// door's handler for the route (console.py `_write`): fleetd/ownerweb.py `models_route` -> fleetd/models.py, the one settings
// writer, so every land is one logged settings-changes.jsonl row named to him and the page reads the change back after it.
(() => {
const $ = s => document.querySelector(s), key = document.body.dataset.key;
if (!key) return;
const val = s => (document.querySelector(s)?.value || "").trim();
const say = (t, bad) => { const said = $("#said"); if (said) { said.textContent = t; said.className = bad ? "said bad" : "said"; } };
const rowWhy = row => (row?.querySelector("input[data-why-for]")?.value || "").trim();
let busy = false;
document.addEventListener("click", async ev => {
  const b = ev.target.closest("button[data-models]");
  if (!b || busy) return;
  const act = b.dataset.models, row = b.closest("tr[data-model]");
  let body;
  if (act === "set") {
    // A row's select edits a model that is already in the table; the New model box creates one by its first role.
    const name = row ? row.dataset.model : val("#model-name");
    const role = row ? (row.querySelector("select[data-role-for]")?.value || "") : val("#model-role");
    const why = row ? rowWhy(row) : val("#model-why");
    if (!name || !role) { say("Name the model and pick its role.", true); return; }
    if (!why) { say("Say why: the ledger keeps it.", true); return; }
    body = {action: "set", name, role, because: why};
  } else if (act === "drop" || act === "trial") {
    const why = rowWhy(row);
    if (!why) { say(act === "trial" ? "Say why it comes back: the ledger keeps it." : "Say why it is disqualified: the ledger keeps it.", true); return; }
    body = {action: act, name: row.dataset.model, because: why};
  } else if (act === "tree-set") {
    const words = val("#tree-words").split(",").map(w => w.trim()).filter(Boolean);
    if (!words.length || !val("#tree-why")) { say("Name at least one rung, in order, and say why.", true); return; }
    body = {action: "tree-set", tree: words, because: val("#tree-why")};
  } else if (act === "tree-add" || act === "tree-rm") {
    if (!val("#tree-word") || !val("#tree-why")) { say("Name the rung and say why.", true); return; }
    body = {action: act, word: val("#tree-word"), because: val("#tree-why")};
    if (act === "tree-add") {
      // A new rung goes BEFORE the last one, as the old console's own add did (views/models.mjs:241): the last rung is the
      // fallback's end (wait-for-reset, or council), and appending past it is the one edit the verb refuses.
      const order = val("#tree-words").split(",").map(w => w.trim()).filter(Boolean);
      if (order.length) body.at = order.length;
    }
  } else return;
  busy = true; if (row) row.style.opacity = ".5"; say("…");
  let ok = false, unknown = false, msg = "";
  try {
    const r = await fetch("/api/owner/models", {method: "POST", headers: {"Content-Type": "application/json", "X-Fleet-Page": key}, body: JSON.stringify(body)});
    const a = await r.json().catch(() => ({error: "Outcome UNKNOWN: the console reply was incomplete (" + r.status + ").", code: "unknown"}));
    ok = r.ok && !a.error;
    unknown = a.code === "unknown";
    msg = ok ? (a.said || "Saved.") : (a.error || "Not saved.");
    say(msg, !ok);
  } catch (e) { unknown = true; msg = "Outcome UNKNOWN: no answer from the console. It may already have saved; check the refreshed page before pressing again."; say(msg, true); }
  // One read of the page after a write, in place (console.js `refresh`), so the table shows what the ledger now holds; the write
  // invalidated the page's held read (console.py `forget`), so what reads back is the write. Every field here has a name, so a
  // why typed into a field this press did NOT send survives the swap; the why it did send is cleared first, so a stale why does
  // not ride back into the fresh page. The word goes in AFTER the swap, which replaces #said.
  if (ok || unknown) {
    // An uncertain answer is reconciled by a read, never by retrying the write or discarding its draft.
    if (ok) {
      const used = [row?.querySelector("input[data-why-for]")];
      if (act === "set" && !row) used.push($("#model-why"));
      if (act.startsWith("tree-")) used.push($("#tree-why"), $("#tree-word"));
      for (const el of used) if (el) el.value = "";
    }
    try { if (typeof refresh === "function") await refresh(); else location.reload(); } catch (e) { location.reload(); }
    if (msg) say(msg, !ok);
  }
  busy = false; if (document.contains(row)) row.style.opacity = "";
});
})();
