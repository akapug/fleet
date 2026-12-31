// The owner's forms, sent where they stand (crate::press). A page asks for this file once it has loaded (console_hold.js).
// The press goes to the route the owner door serves, with the token the page was drawn with; the answer is shown in the form,
// and the page behind it is read again so the new value stands where the old one did.
const value = f => {
  if (f.type === "checkbox") return f.checked;
  const v = f.dataset.raw == null ? f.value.trim() : f.value;
  if (f.dataset.as === "json") return JSON.parse(v);
  if (f.dataset.as === "list") return v.split(",").map(w => w.trim()).filter(Boolean);
  if (v && f.dataset.as === "number") return Number(v);
  return v || f.dataset.else || "";
};
// What the form sends: its fixed fields, then what he typed. A name with a dot goes inside its first word ("seats.one");
// data-changed is sent only when he changed it; the button he pressed speaks last.
export function fields(form, by) {
  const body = JSON.parse(form.dataset.fixed || "{}");
  for (const f of form.elements) {
    if (!f.name || (f.localName === "button" && f !== by)) continue;
    const v = value(f), changed = f.dataset.changed != null;
    if (changed ? f.value === f.defaultValue : (v === "" || (Array.isArray(v) && !v.length)) && f.dataset.empty == null) continue;
    const dot = f.name.indexOf(".");
    if (dot > 0) (body[f.name.slice(0, dot)] ||= {})[f.name.slice(dot + 1)] = v;
    else body[f.name] = v;
  }
  if (by?.dataset.drop) delete body[by.dataset.drop];
  return body;
}
const words = o => Object.entries(o).map(([k, v]) => k.replaceAll("_", " ") + ": " + (typeof v === "number" ? v.toLocaleString() : v && typeof v === "object" ? JSON.stringify(v) : v)).join("\n");
// A word he has to put into another program, whole, with the button that copies it. Without https a browser lends no clipboard:
// then the press selects the word.
export const copied = word => {
  const c = document.createElement("code"), b = Object.assign(document.createElement("button"), {type: "button", textContent: "Copy"});
  c.textContent = word;
  c.style.overflowWrap = "anywhere";
  b.onclick = () => (navigator.clipboard?.writeText(word) ?? Promise.reject()).then(() => { b.textContent = "Copied"; }, () => getSelection().selectAllChildren(c));
  return [c, " ", b];
};
// The answer in its form. A form the new page no longer draws leaves its answer at the agent it was for, else at the top.
// It is brought into sight either way; "more", a command's own words, stays folded under it.
export function say(id, text, bad, {seat, more, link, still, copy = []} = {}) {
  document.querySelector(".press-said")?.remove();
  // One folded shut (the server's copy of a form script made) would hide the answer from him.
  const form = [...document.querySelectorAll("form[data-press]")].find(f => f.dataset.write === id && f.checkVisibility());
  let out = form?.querySelector("output");
  if (!out) {
    out = document.createElement("div");
    out.className = "press-said";
    out.setAttribute("role", "status");
    const at = seat && document.querySelector('main :is(.pane,details)[data-seat="' + CSS.escape(seat) + '"]');
    if (at) {
      out.classList.add("here");
      if (at.localName === "details") at.open = true;
      (at.querySelector(".ph,p.ag-act") || at).after(out);
    } else document.querySelector("main .sheet,main .panel,main").prepend(out);
  }
  // A time in an answer is drawn as every other time of the page is (console.js settle).
  out.replaceChildren(...text.split(/(\d{4}-\d\d-\d\dT[\d:]+Z)/).map((t, i) => i % 2 ? Object.assign(document.createElement("time"), {dateTime: t, textContent: t}) : t));
  if (text.startsWith("You are signed out")) out.append(". ", Object.assign(document.createElement("a"), {href: "/on-you#sign-in", textContent: "Sign in again."}));
  for (const [from, word] of copy) {
    const line = document.createElement("p");
    line.append(from + ": ", ...copied(word));
    out.append(line);
  }
  // Another site's page he is to open, or to hand on: its whole address stands under Details.
  if (/^https?:\/\//.test(link || "")) out.append(" ", Object.assign(document.createElement("a"), {href: link, target: "_blank", rel: "noreferrer", textContent: "Open the link"}));
  window.settle?.();
  out.classList.toggle("bad", !!bad);
  if (more) {
    const d = document.createElement("details"), s = document.createElement("summary");
    s.textContent = "Details";
    d.append(s, more);
    out.append(d);
  }
  if (text && !still) out.scrollIntoView({block: "nearest"});
}
export async function send(form, by) {
  const id = form.dataset.write;
  if (form.dataset.busy || (by?.dataset.ask && !confirm(by.dataset.ask))) return;
  let body;
  try { body = fields(form, by); } catch { return say(id, "That value does not read. Nothing was changed.", true); }
  form.dataset.busy = 1;
  const word = by?.textContent, buttons = [...form.querySelectorAll("button")];
  buttons.forEach(b => b.disabled = true);
  if (by) by.textContent = by.dataset.busy || "Saving…";
  say(id, "");
  let said, more, link, copy, at, bad = true, unknown = false, seat = body.seat;
  // A list is one press for each of its rows, in order; the first that is refused stops the rest.
  const each = Array.isArray(body) ? body : [body], told = [];
  try {
    for (const one of each) {
      const r = await fetch(form.dataset.press, {method: "POST", headers: {"Content-Type": "application/json", "X-Fleet-Page": document.body.dataset.key || ""}, body: JSON.stringify(one)});
      const a = await r.json().catch(() => ({error: "The answer was cut off, so it is not known whether this was done. Look here again before pressing twice.", code: "unknown"}));
      unknown = a.code === "unknown";
      bad = !r.ok || !!a.error;
      told.push(a.error || (a.estimate ? words(a.estimate) : a.said) || "Done.");
      more = a.detail;
      [link, copy] = [a.link, a.copy];
      at = a.at;
      if (bad) break;
    }
    said = told.join("\n");
  } catch {
    unknown = true;
    said = "No answer from fleet, so it is not known whether this was done. Look here again before pressing twice.";
  }
  delete form.dataset.busy;
  buttons.forEach(b => b.disabled = false);
  if (by) by.textContent = word;
  if (!bad) {
    if (form.dataset.once != null) form.remove(); else if (body.apply !== false) form.reset();
    // What the press moved or took out is read again where it is now.
    if (at) history.replaceState(null, "", at);
    // A renamed agent is read again under its new name.
    if (body.new && body.apply) history.replaceState(null, "", "/seats?seat=" + encodeURIComponent(seat = body.new));
    await window.refresh?.();
  } else if (unknown) {
    // What stands now is read, never sent again; what he typed stays.
    await window.refresh?.();
  }
  // An agent he started is followed until its new program is up, and the answer then says so. A form he has opened
  // meanwhile is left alone.
  const mark = kind => seat && /^(resume|relaunch)$/.test(body.action) ? document.querySelector('[data-' + kind + '="' + CSS.escape(seat) + '"]') : null;
  say(id, bad ? said : mark("done")?.dataset.said || said, bad, {seat, more, link, copy});
  for (let n = 0; !bad && mark("starting"); n++) {
    await new Promise(r => setTimeout(r, n < 24 ? 5000 : 30000));
    if (document.hidden || document.querySelector("form.ask") || document.activeElement?.matches("input,textarea,select")) continue;
    await window.refresh?.();
    say(id, mark("done")?.dataset.said || said, bad, {seat, more, still: true});
  }
}
