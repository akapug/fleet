const held = new WeakSet(), parts = new WeakMap();
function part(box) {
  const say = box.querySelector("p"), screen = box.querySelector("pre"), form = box.querySelector("form");
  let asked = 0, drawn = 0, busy = false, seen;
  const enable = () => form?.querySelectorAll("button").forEach(b => b.disabled = busy || !screen.dataset.mark);
  async function read(anew) {
    const n = ++asked;
    // A window he approved signs its asks (console_windows.js).
    const a = await fetch("/api/agent/window?seat=" + encodeURIComponent(box.dataset.window) + (anew ? "&anew=1" : ""), {cache: "no-store", headers: typeof win == "undefined" ? undefined : win?.headers()})
      .then(r => r.ok ? r.json() : {why: "Sign in again to see it."}).catch(() => ({why: "No answer from fleet."}));
    // An older ask that answers late never takes the place of a newer screen.
    if (a.busy || n < drawn) return !a.busy;
    drawn = n;
    // One scrolled up to read stays there; one at the foot follows it.
    const foot = screen.hidden || screen.scrollTop + screen.clientHeight > screen.scrollHeight - 8;
    say.textContent = a.why || "";
    say.hidden = !a.why;
    screen.hidden = !a.text;
    if (screen.textContent !== (a.text || "")) screen.textContent = a.text || "";
    screen.dataset.mark = a.mark || "";
    if (foot) screen.scrollTop = screen.scrollHeight;
    enable();
    return true;
  }
  if (form) {
    const out = form.querySelector("output"), field = form.elements.line;
    // What he saw as his finger went down, not what came while it was down.
    const note = () => seen = screen.dataset.mark;
    form.addEventListener("pointerdown", e => e.target.closest("button") && note());
    field.addEventListener("keydown", e => e.key === "Enter" && !e.repeat && note());
    field.addEventListener("focus", () => screen.scrollIntoView({block: "start"}));
    async function press(what) {
      const mark = seen ?? screen.dataset.mark;
      seen = undefined;
      if (busy || !mark) return;
      busy = true;
      enable();
      out.classList.remove("bad");
      out.textContent = "";
      const r = await fetch("/api/owner/pane/press", {method: "POST", headers: {"Content-Type": "application/json", "X-Fleet-Page": document.body.dataset.key || ""}, body: JSON.stringify({seat: box.dataset.window, mark, ...what})}).catch(() => null);
      const a = await r?.json().catch(() => null);
      const bad = !r?.ok || !a?.ok;
      out.classList.toggle("bad", bad);
      out.textContent = !a ? "No answer from fleet, so it is not known whether it went in. Look at the window."
        : bad ? a.error + (a.code === "held" ? " The keys still go." : "")
        : a.line != null ? "Typed: " + a.line : a.said;
      if (!bad && what.line != null && field.value === what.line) field.value = "";
      // The next press is made on the screen as it stands after this one.
      for (let n = 0; n < 10 && !await read(true); n++) await new Promise(done => setTimeout(done, 200));
      busy = false;
      enable();
    }
    // The second tap of a double tap is not a second press.
    form.addEventListener("click", e => {
      const key = e.target.closest("button[data-key]");
      if (e.detail > 1) e.preventDefault();
      else if (key) press({key: key.dataset.key});
    });
    form.addEventListener("submit", e => {
      e.preventDefault();
      if (field.value.trim()) press({line: field.value});
    });
  }
  return {read};
}
export async function open(box) {
  if (held.has(box)) return;
  held.add(box);
  const {read} = parts.get(box) || parts.set(box, part(box)).get(box);
  while (box.open && box.isConnected) {
    if (!document.hidden) await read();
    await new Promise(done => setTimeout(done, 2000));
  }
  held.delete(box);
}
