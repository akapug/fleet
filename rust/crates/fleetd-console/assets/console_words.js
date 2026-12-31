// The word search of the Chat page (src/chat/shared/find.rs): the words go in the body of a POST, never in the address, and
// the finds stand under the field until he searches again.
// One form may have several searches in flight at once: a slow one answers after a fast one, and must not replace it.
// The latest submission per form is the only one that writes; earlier ones are ignored.
const latest = new Map();
export async function send(form) {
  const out = form.querySelector("output"), words = form.querySelector("input").value.trim();
  if (!words) { latest.set(form, Symbol()); return out.replaceChildren(); }
  const token = Symbol();
  latest.set(form, token);
  out.textContent = "Searching…";
  const mine = () => latest.get(form) === token;
  try {
    const r = await fetch("/api/owner/chat/find", {method: "POST", headers: {"Content-Type": "application/json", "X-Fleet-Page": document.body.dataset.key || ""}, body: JSON.stringify({words})});
    const a = await r.json();
    if (!mine()) return;
    if (a.error) out.textContent = a.error;
    else { out.innerHTML = a.html; window.settle?.(); }
  } catch { if (mine()) out.textContent = "No answer from fleet. Try again."; }
}
