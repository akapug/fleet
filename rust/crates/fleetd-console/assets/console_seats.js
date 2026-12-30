const say = (text, bad) => {
  let out = document.getElementById("said");
  if (!out) {
    out = document.createElement("p");
    out.id = "said";
    out.setAttribute("role", "status");
    out.className = "press-said";
    document.querySelector(".sheet")?.prepend(out);
  }
  out.textContent = text;
  out.classList.toggle("bad", !!bad);
  return out;
};
const ASK = {
  resume: ["Resume", "Starting…", "It starts again where it left off. A rest it is on ends."],
  relaunch: ["Relaunch it", "Restarting…", "A new process takes over the same conversation, once its turn and its helpers are done. A rest it is on ends."],
  "end-rest": ["End its rest", "Ending…", "Its rest ends. This starts no program."],
  model: ["Change the model", "Changing…", "The answer says when it moves."],
  rest: ["Rest it", "Resting…", "Its turn ends now, also in the middle of it. Messages of agents no longer wake it until the rest ends. If its program runs, it stays open and you can still talk to it."],
};
const field = (label, set) => {
  const l = document.createElement("label"), i = document.createElement("input");
  Object.assign(i, set);
  if (set.other) i.dataset.else = set.other;
  l.append(label, i);
  return l;
};
// The form for one press, under the agent it is for. The same press again puts it away.
function ask(b) {
  const act = b.dataset.act, seat = b.dataset.seat, id = act + ":" + seat, [word, busy, says] = ASK[act];
  // One being sent stays with its words, and the same press does not open a second.
  if (document.querySelector('form.ask[data-busy][data-write="' + CSS.escape(id) + '"]')) return;
  const old = document.querySelector("form.ask:not([data-busy])");
  old?.remove();
  if (old?.dataset.write === id) return b.focus();
  const f = document.createElement("form");
  f.className = "press ask";
  f.dataset.press = "/api/owner/seat";
  f.dataset.write = id;
  f.dataset.once = "";
  // An older page can import this module without the current inline shell.
  f.onsubmit = e => {
    e.preventDefault();
    if (window.press) press(e, f, "/console_press.js");
    else out.value = "Try again.";
  };
  f.dataset.fixed = JSON.stringify({seat, action: act});
  const h = document.createElement("h3"), p = document.createElement("p"), go = document.createElement("button"), no = document.createElement("button"), out = document.createElement("output");
  h.textContent = word + ": " + seat;
  p.className = "sub";
  p.textContent = says;
  f.append(h, p);
  if (act === "rest") f.append(field("Why", {name: "because", placeholder: "Optional", other: "Rested from the console"}), field("Until", {name: "until", placeholder: "30m, 2h or 1d. Empty: until you end it"}));
  if (act === "model") f.append(field("Model", {name: "model", value: b.dataset.model || "", required: true, placeholder: "A full name, or opus, sonnet, haiku, fable", autocomplete: "off", autocapitalize: "off"}));
  go.textContent = word;
  go.dataset.busy = busy;
  no.type = "button";
  no.className = "soft";
  no.textContent = "Cancel";
  no.onclick = () => { f.remove(); b.focus(); };
  out.setAttribute("role", "status");
  f.append(go, no, out);
  (b.closest(".ph") || b.closest(".ag-act")).after(f);
  (f.querySelector("input") || go).focus();
}
let busy = false;
export async function open(b) {
  if (busy) return;
  if (b.dataset.act !== "dm") return ask(b);
  const form = b.form, text = form.elements.text.value.trim();
  if (!text) return;
  busy = true;
  say("…");
  let said, bad = true;
  // The same words sent again keep their `once`, as in a room (console_chat.js), so the agent gets them one time.
  const seat = form.dataset.seat, uk = "fleet.once.dm." + seat;
  let u;
  try { u = JSON.parse(localStorage[uk]); } catch {}
  const once = sendKey(u?.[0] === text ? u[1] : null), mine = JSON.stringify([text, once]);
  try { localStorage[uk] = mine; } catch {}
  try {
    const resp = await fetch("/api/owner/dm", {method: "POST", headers: {"Content-Type": "application/json", "X-Fleet-Page": document.body.dataset.key}, body: JSON.stringify({seat, text, once})});
    const a = await resp.json().catch(() => ({error: "The answer was cut off, so it is not known whether this was sent. Look here again before pressing twice."}));
    bad = !resp.ok || !!a.error;
    said = a.error || a.said || "Done.";
    if (!bad) {
      // What he writes while the press is on its way stays.
      const box = form.elements.text;
      if (box.value.trim() === text) { box.value = ""; box.dispatchEvent(new Event("input", {bubbles: true})); }
      try { if (localStorage[uk] === mine) localStorage.removeItem(uk); } catch {}
    } else document.dispatchEvent(new Event("fleet:back"));
  } catch {
    said = "No answer. Your words are in the box. Check the conversation before sending again.";
  }
  if (!bad) await window.refresh?.();
  // On Home the row may stand elsewhere now, or be gone.
  say(said, bad).scrollIntoView({block: "nearest"});
  busy = false;
}
