const held = new WeakSet();
const MARK = seat => `<button type="button" class="again" hidden>Go on</button>
<div class="seen" hidden><div class="row"><select aria-label="Which page" hidden></select><button type="button" class="near">Look closer</button></div>
<p class="sub at"></p><div class="view"><img alt="The agent's web page, live" draggable="false"></div>
<form class="press" data-write="page:${seat}"><label>Type into this page<input name="line" autocomplete="off" autocapitalize="off" autocorrect="off" spellcheck="false" enterkeyhint="send"></label><button class="send">Send</button><label><input type="checkbox" class="hide"> Hide it</label>
<div class="keys"><button type="button" data-key="Enter">Enter</button><button type="button" data-key="Tab">Next field</button><button type="button" data-key="Backspace">Delete</button><button type="button" data-key="Escape">Esc</button></div>
<output role="status"></output><p class="sub">The agent sees what you type here, a password too. Click a field in the picture first.</p></form></div>`;

export async function open(part) {
  if (held.has(part)) return;
  held.add(part);
  if (!document.querySelector("link[data-agent-page]")) {
    const css = Object.assign(document.createElement("link"), {rel: "stylesheet", href: "/console_agent_page.css"});
    css.dataset.agentPage = "";
    document.head.append(css);
  }
  const say = part.querySelector("#page");
  say.insertAdjacentHTML("afterend", MARK(part.dataset.agent.replace(/[^\w.-]/g, "")));
  const find = s => part.querySelector(s);
  const again = find(".again"), seen = find(".seen"), shot = find("img"), view = find(".view"), which = find("select"), form = find("form"), field = form.elements.line, out = find("output");
  let stop = null, wanted = "", mark = null, picture = null, was, over = false;
  const head = () => ({"Content-Type": "application/json", "X-Fleet-Page": document.body.dataset.key || ""});
  const tell = why => { say.textContent = why; say.hidden = !why; };

  // What was seen as the finger went down, not what came while it was down (as under "Its window").
  const shown = () => mark && picture && {tab: mark.tab, url: mark.url, session: mark.session, n: picture.n, w: picture.w, h: picture.h};
  const note = () => was = shown();
  const answer = (words, bad) => { out.textContent = words; out.classList.toggle("bad", bad); };
  // Presses go one after another, in the order they were made.
  let line = Promise.resolve();
  const press = (more, then) => {
    const at = was || shown();
    was = undefined;
    if (!at) return;
    const body = JSON.stringify({seat: part.dataset.agent, ...at, ...more});
    line = line.then(async () => {
      const r = await fetch("/api/owner/agent/page/press", {method: "POST", headers: head(), body}).catch(() => null);
      const a = await r?.json().catch(() => null);
      if (!a) return answer("No answer from fleet, so it is not known whether it went in. Look at the page.", true);
      answer(r.ok ? "" : a.error, !r.ok);
      if (r.ok) then?.();
    });
  };
  const spot = e => {
    const r = shot.getBoundingClientRect();
    return {x: Math.max(0, Math.round((e.clientX - r.left) / r.width * picture.w)), y: Math.max(0, Math.round((e.clientY - r.top) / r.height * picture.h))};
  };

  function event(name, data) {
    if (name === "at") {
      mark = data;
      find(".at").textContent = data.url;
      which.hidden = data.sessions.length < 2;
      if (which.options.length !== data.sessions.length) which.replaceChildren(...data.sessions.map(n => new Option(n === "default" ? "Its page" : "Page " + n, n)));
      which.value = data.session;
    } else if (name === "frame") {
      picture = data;
      shot.src = "data:image/jpeg;base64," + data.data;
      seen.hidden = false;
      tell("");
    } else if (name === "over") {
      over = true;
      tell(data.why);
      seen.hidden = true;
      shot.removeAttribute("src");
      again.hidden = false;
    }
  }

  async function look() {
    stop?.abort();
    const own = stop = new AbortController();
    over = false;
    again.hidden = true;
    try {
      const r = await fetch("/api/owner/agent/page", {method: "POST", headers: head(), body: JSON.stringify({seat: part.dataset.agent, session: wanted}), signal: own.signal, cache: "no-store"});
      if (!(r.headers.get("content-type") || "").startsWith("text/event-stream")) {
        event("over", {why: (await r.json().catch(() => ({}))).error || "Sign in again to see it."});
        return;
      }
      const reader = r.body.pipeThrough(new TextDecoderStream()).getReader();
      let rest = "";
      for (;;) {
        const {value, done} = await reader.read();
        if (done) break;
        const events = (rest + value).split("\n\n");
        rest = events.pop();
        for (const one of events) {
          const found = /^event: (\w+)\ndata: (.*)$/s.exec(one);
          if (found) event(found[1], JSON.parse(found[2]));
        }
      }
    } catch {
      if (own.signal.aborted) return;
    }
    if (!over && own === stop) event("over", {why: "The line to fleet broke."});
  }
  const leave = () => { stop?.abort(); stop = null; mark = picture = was = null; shot.removeAttribute("src"); seen.hidden = true; };
  const attend = () => {
    if (!part.isConnected) { leave(); removeEventListener("visibilitychange", attend); clearInterval(watch); return; }
    if (!part.open || document.hidden) leave();
    else if (!stop && !over) { tell("Looking…"); look(); }
  };
  addEventListener("visibilitychange", attend);
  part.addEventListener("toggle", () => { over = false; attend(); });
  const watch = setInterval(attend, 1000);
  again.onclick = look;
  which.onchange = () => { wanted = which.value; look(); };
  find(".near").onclick = e => { e.target.textContent = view.classList.toggle("closer") ? "See it whole" : "Look closer"; };

  shot.addEventListener("pointerdown", note);
  shot.addEventListener("click", e => { if (picture) press({kind: "click", ...spot(e)}); });
  // A wheel, or a finger drawn over the picture, scrolls the agent's page; seen closer, a finger moves your own view.
  let by = null;
  const scroll = (at, dx, dy) => {
    if (!by) setTimeout(() => { press({kind: "scroll", x: by.x, y: by.y, dx: Math.round(by.dx), dy: Math.round(by.dy)}); by = null; }, 150);
    by = {...at, dx: (by?.dx || 0) + dx, dy: (by?.dy || 0) + dy};
  };
  shot.addEventListener("wheel", e => { if (picture && !view.classList.contains("closer")) { e.preventDefault(); scroll(spot(e), e.deltaX, e.deltaY); } }, {passive: false});
  let finger = null;
  shot.addEventListener("touchstart", e => { finger = e.touches[0]; }, {passive: true});
  shot.addEventListener("touchmove", e => {
    const now = e.touches[0];
    if (!picture || !finger || view.classList.contains("closer")) return;
    const scale = picture.w / shot.getBoundingClientRect().width;
    scroll(spot(now), (finger.clientX - now.clientX) * scale, (finger.clientY - now.clientY) * scale);
    finger = now;
  }, {passive: true});

  form.addEventListener("pointerdown", e => e.target.closest("button") && note());
  field.addEventListener("keydown", e => e.key === "Enter" && !e.repeat && note());
  // The second tap of a double tap is not a second press.
  form.addEventListener("click", e => {
    const key = e.target.closest("button[data-key]");
    if (e.detail > 1) e.preventDefault();
    else if (key) press({kind: "key", key: key.dataset.key});
  });
  form.addEventListener("submit", e => {
    e.preventDefault();
    const text = field.value;
    if (text) press({kind: "text", text, hidden: find(".hide").checked}, () => { if (field.value === text) field.value = ""; });
  });
  find(".hide").onchange = e => { field.type = e.target.checked ? "password" : "text"; };
  attend();
}
