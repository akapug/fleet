const say = (text, bad) => {
  let out = document.getElementById("said");
  if (!out) {
    out = document.createElement("p");
    out.id = "said";
    out.setAttribute("role", "status");
    document.querySelector(".sheet")?.prepend(out);
  }
  out.textContent = text;
  out.className = bad ? "bad" : "";
};
const ASK = {
  resume: ["Resume", "Starting…", "It starts again where it left off. A rest it is on ends."],
  relaunch: ["Relaunch it", "Restarting…", "A new process takes over the same conversation, once its turn and its helpers are done. A rest it is on ends."],
  "end-rest": ["End its rest", "Ending…", "Its rest ends. This starts no program."],
  model: ["Change the model", "Changing…", "The answer says when it moves."],
  rest: ["Rest it", "Resting…", "Its turn ends now, also in the middle of it. Its program stays open, and nothing wakes it until the rest ends."],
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
  const old = document.querySelector("form.ask");
  old?.remove();
  if (old?.dataset.write === id) return b.focus();
  const f = document.createElement("form");
  f.className = "press ask";
  f.dataset.press = "/api/owner/seat";
  f.dataset.write = id;
  f.dataset.once = "";
  f.onsubmit = e => { e.preventDefault(); import("/console_press.js").then(m => m.send(f, e.submitter), () => out.textContent = "No answer from fleet. Try again."); };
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
  (b.closest(".nr,.ph") || b.closest(".ag-act")).after(f);
  (f.querySelector("input") || go).focus();
}
// A yellow or red dot opens its row at its reason and what to do, read off the agent's own page.
async function dot(b) {
  const row = b.closest("details"), at = [...b.parentNode.children].indexOf(b);
  let why = row.querySelector(".why");
  if (!why) {
    why = document.createElement("p");
    why.className = "why";
    why.setAttribute("role", "status");
    row.lastElementChild.prepend(why);
  }
  row.open = true;
  why.textContent = "…";
  const page = await fetch("/seats?seat=" + encodeURIComponent(row.dataset.seat)).then(r => r.ok ? r.text() : "").catch(() => "");
  const line = new DOMParser().parseFromString(page, "text/html").querySelector('[data-dot="' + at + '"]');
  if (line) why.replaceChildren(...line.childNodes);
  else why.textContent = page ? "It reads right now." : "Its reason could not be read. Press again.";
}
let busy = false;
export async function open(b) {
  if (!b.dataset.act) return b.matches(".y,.r") && dot(b);
  if (busy) return;
  if (b.dataset.act !== "dm") return ask(b);
  const form = b.form, text = form.elements.text.value.trim();
  if (!text) return;
  busy = true;
  say("…");
  let said, bad = true;
  try {
    const resp = await fetch("/api/owner/dm", {method: "POST", headers: {"Content-Type": "application/json", "X-Fleet-Page": document.body.dataset.key}, body: JSON.stringify({seat: form.dataset.seat, text})});
    const a = await resp.json().catch(() => ({error: "Outcome UNKNOWN: the console's answer was incomplete. Look here again before pressing twice."}));
    bad = !resp.ok || !!a.error;
    said = a.error || a.said || "Done.";
    if (!bad) form.elements.text.value = "";
  } catch {
    said = "Outcome UNKNOWN: no answer from the console. Look here again before pressing twice.";
  }
  if (!bad) await window.refresh?.();
  say(said, bad);
  busy = false;
}
