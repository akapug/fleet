// What the boxes he answers an agent in share, on Chat and on an agent's own page. Served as a module and loaded
// by his first mark, his first step into the box (both change the selection: BOX_PRESS in http.rs) or a press on
// Picture, so neither page pays for it; an agent's lane on Chat, its own page and its opened row on Home ask for
// it as they are drawn (the taps below). Two things only a pane did: 442 of 1,759 messages quoted a line of the
// agent's own words, and 118 showed a picture.
const box = () => document.querySelector("form[data-write] textarea");
const say = (text, bad) => {
  const s = document.querySelector("#said");
  if (s) { s.textContent = text; s.classList.toggle("bad", !!bad); }
};

// His pictures for an agent wait under the name of their lane, wherever he writes to it, and so do the words he types in its
// row on Home, which a closed row takes off the page: Chat (console_chat.js) finds them there and he can go on.
const lane = () => document.querySelector("form[data-seat]");
const at = () => { const name = lane()?.dataset.lane; return name ? "/chat/" + name : location.pathname; };
const kept = to => { if (lane()?.closest(".saying")) try { if (to) box().value ||= localStorage["fleet.draft." + at()] || ""; else localStorage["fleet.draft." + at()] = box().value; } catch {} };
document.addEventListener("input", ev => { if (ev.target === box()) kept(); });

// Quote: mark any words of a message and press Quote under them. They go into the box as "> ..." lines, below what he has
// written so far; a second quote goes below the first.
let button, text = "", row, leaving;
function put() {
  const b = box();
  if (!b || !text) return;
  // A room's message is also what he replies to (console_chat.js), which puts its writer's name in the box first.
  document.dispatchEvent(new CustomEvent("fleet:quote", {detail: row}));
  const before = b.value.replace(/\n*$/, "\n");
  b.value = (b.value ? before : "") + lines(text) + "\n";
  kept();
  text = "";
  button.hidden = true;
  b.focus();
  b.setSelectionRange(b.value.length, b.value.length);
  b.scrollTop = b.scrollHeight;
  b.scrollIntoView({block: "nearest"});
}
function mark() {
  const marked = getSelection(), range = marked.rangeCount && !marked.isCollapsed && marked.getRangeAt(0);
  const words = node => (node.nodeType === 1 ? node : node.parentElement)?.closest(".txt,.words");
  const from = range && box() && (words(range.startContainer) || words(range.endContainer));
  clearTimeout(leaving);
  if (!from) {
    // A tap on the button drops the mark before the press arrives, so the button outlives it by a moment.
    if (button) leaving = setTimeout(() => { button.hidden = true; text = ""; }, 300);
    return;
  }
  // Only the words of the one message: a mark that began or ended outside it is cut at its edge.
  const cut = range.cloneRange();
  if (!from.contains(range.startContainer)) cut.setStart(from, 0);
  if (!from.contains(range.endContainer)) cut.setEnd(from, from.childNodes.length);
  text = cut.toString().trim();
  row = from.closest("article[data-id]");
  if (!button) {
    button = Object.assign(document.createElement("button"), {type: "button", className: "button", textContent: "Quote", onclick: put});
    button.onpointerdown = ev => ev.preventDefault();
    button.id = "quote";
    button.style.cssText = "position:fixed;z-index:9;font:inherit;background:var(--elev);cursor:pointer";
    document.body.append(button);
    addEventListener("scroll", mark, {capture: true, passive: true});
  }
  button.hidden = !text;
  const at = [...cut.getClientRects()].pop();
  if (!at) return;
  const keep = (want, most) => Math.max(8, Math.min(want, most - 8)) + "px";
  button.style.left = keep(at.right - button.offsetWidth, innerWidth - button.offsetWidth);
  button.style.top = keep(at.bottom + 8, innerHeight - button.offsetHeight);
}

// A picture: each is kept as a file and waits as a small picture above the box, where he can take it out. Its address, which
// the agent opens, goes behind his words as they are sent; what the console refuses comes back as he had it.
const ADDRESS = /\s*\[image ([^\]]*\/chat-images\/[0-9a-f]{64}\.(?:png|jpg|webp))\]/g;
const place = () => "fleet.pics." + at();
let waiting = {};
const held = () => { try { return JSON.parse(localStorage[place()] || "[]"); } catch { return waiting[place()] || []; } };
function hold(paths) {
  waiting[place()] = paths;
  try { if (paths.length) localStorage[place()] = JSON.stringify(paths); else delete localStorage[place()]; } catch {}
  strip();
}
function strip() {
  document.querySelector(".pics")?.remove();
  const paths = box() ? held() : [];
  if (!paths.length) return;
  const row = document.createElement("div");
  row.className = "pics";
  row.append(...paths.map((path, at) => {
    const one = document.createElement("span"), off = document.createElement("button");
    one.append(Object.assign(document.createElement("button"), {type: "button", className: "pic", textContent: "Picture"}), off);
    one.firstChild.dataset.pic = path.split("/").pop();
    Object.assign(off, {type: "button", className: "button", textContent: "✕", title: "Take this picture out", onclick: () => { hold(held().filter((_, i) => i !== at)); box().focus(); }});
    return one;
  }));
  box().form.before(row);
  paint();
}
function lift() {
  kept(true);
  const b = box(), found = b ? [...b.value.matchAll(ADDRESS)].map(m => m[1]) : [];
  if (found.length) { b.value = b.value.replace(ADDRESS, ""); hold([...held(), ...found]); }
  else strip();
}
function fold() {
  const b = box(), paths = held();
  if (!paths.length) return;
  b.value = [b.value.trim(), ...paths.map(path => "[image " + path + "]")].filter(Boolean).join(" ");
  hold([]);
}
// Both before the page's own script reads the box.
document.addEventListener("submit", ev => { if (box() && ev.target === box().form) fold(); }, true);
document.addEventListener("click", ev => { if (box() && ev.target.closest?.("[data-act=dm]")?.form === box().form) fold(); }, true);
document.addEventListener("fleet:back", lift);

// The pictures of the rows and of the box. Fetched, since an approved window shows what it is by a header.
const got = new Map();
function paint() {
  for (const b of document.querySelectorAll("[data-pic]:not([data-on])")) {
    const name = b.dataset.pic;
    b.dataset.on = "";
    if (!got.has(name)) got.set(name, fetch("/chat-image/" + name, {headers: win?.headers()}).then(r => r.ok ? r.blob() : Promise.reject(r.status)).then(URL.createObjectURL));
    got.get(name).then(src => b.append(Object.assign(new Image(), {src, alt: ""})), () => { got.delete(name); b.disabled = true; });
  }
}
document.addEventListener("click", ev => ev.target.closest?.(".pic")?.classList.toggle("open"));
document.addEventListener("fleet:chat-drawn", paint);
document.addEventListener("swapped", lift);

const MOST_BYTES = 4e6, LONGEST_SIDE = 2048;
// A camera's photo is larger than console.chat_image_max_bytes, and some phones keep a kind no agent opens: such a one is
// drawn again as a JPEG. One that cannot be drawn goes as it is, and the console says what is wrong with it.
async function fit(file) {
  if (file.size <= MOST_BYTES && /^image\/(png|jpeg|webp)$/.test(file.type)) return file;
  try {
    const image = await createImageBitmap(file), by = Math.min(1, LONGEST_SIDE / Math.max(image.width, image.height));
    const canvas = document.createElement("canvas"), pen = canvas.getContext("2d");
    canvas.width = Math.round(image.width * by);
    canvas.height = Math.round(image.height * by);
    pen.fillStyle = "#fff";
    pen.fillRect(0, 0, canvas.width, canvas.height);
    pen.drawImage(image, 0, 0, canvas.width, canvas.height);
    return await new Promise(done => canvas.toBlob(made => done(made || file), "image/jpeg", .85));
  } catch { return file; }
}
let adding = 0;
async function pictures(files) {
  adding++;
  try { await add(files); } finally { adding--; }
}
async function add(files) {
  for (const file of files) {
    say("Adding the picture…");
    let got;
    try {
      const body = await fit(file);
      const resp = await fetch("/api/owner/chat/image", {method: "POST", headers: {"Content-Type": body.type, "X-Fleet-Page": document.body.dataset.key, ...win?.headers()}, body});
      got = await resp.json().catch(() => ({error: "the answer was cut off. Add it again."}));
    } catch { got = {error: "no answer from fleet. Add it again when you are connected."}; }
    if (got.error) return say("Picture not added: " + got.error, true);
    hold([...held(), got.path]);
    say(got.said);
  }
  box()?.focus();
}
// The picker is kept here and not in the page, because coming back from the camera draws the page again.
let picker;
export function pick() {
  picker = Object.assign(document.createElement("input"), {type: "file", multiple: true, accept: "image/png,image/jpeg,image/webp"});
  picker.onchange = () => { pictures([...picker.files]); picker = null; };
  picker.oncancel = () => { picker = null; };
  picker.click();
}
// A page of a newer release (console_renew.js) waits for the picture he is choosing or sending.
document.addEventListener("fleet:renew", ev => { if (picker || adding) ev.preventDefault(); });

// In an agent's lane any sentence it said can be answered: a tap on it, or on words he marked, puts them above the box, as
// Reply on its newest answer does with that answer's first line. Sending writes them as "> ..." above his words. A drag or a
// double tap marks words, and is left alone. A tap while the box holds words goes below them, so that he answers point by
// point in one message, each line over its own answer. On the agent's own page and on Home every tap goes into the box, also
// the first: its Send takes what the box shows. On Home a tap takes the whole paragraph.
const SAID = "#rows .turn:not(.asked) .txt,.pane .words:not(.none),.saying .words p", KEPT = "fleet.quote." + location.pathname;
function quote(words) {
  const form = lane();
  if (!form) return;
  form.querySelector(".quoted")?.remove();
  if (words) form.dataset.quote = words; else delete form.dataset.quote;
  try { localStorage[KEPT] = words; } catch {}
  if (!words) return;
  const bar = document.createElement("p"), said = document.createElement("span"), off = document.createElement("button");
  bar.className = "quoted";
  said.textContent = words;
  Object.assign(off, {type: "button", textContent: "✕", title: "Cancel (Esc)", onclick: () => { quote(""); box().focus(); }});
  bar.append(said, off);
  // Over the foot of the rows: a tap on a line moves nothing.
  form.append(bar);
}
function sentence(element, x, y) {
  const caret = document.caretPositionFromPoint?.(x, y), range = caret ? null : document.caretRangeFromPoint(x, y);
  const node = caret ? caret.offsetNode : range?.startContainer, offset = caret ? caret.offset : range?.startOffset;
  if (!element.contains(node)) return "";
  const before = document.createRange();
  before.setStart(element, 0);
  before.setEnd(node, offset);
  const all = element.textContent, at = before.toString().length, from = all.slice(0, at).lastIndexOf("\n") + 1;
  const line = all.slice(from).split("\n")[0];
  let begin = 0, end = line.length;
  for (const stop of line.matchAll(/[.!?…]["')\]]*\s+/g)) {
    const next = stop.index + stop[0].length;
    if (next <= at - from) begin = next; else { end = next; break; }
  }
  return line.slice(begin, end).trim();
}
const lines = words => words.split("\n").map(l => ("> " + l).trimEnd()).join("\n");
function below(words) {
  const b = box(), held = lane().dataset.quote, own = b.value.trim();
  const before = "\n" + (held ? lines(held) + "\n" + own : own), last = "\n" + lines(words);
  // A second tap on it takes it out again.
  b.value = (before.endsWith(last) ? before.slice(0, -last.length).trimEnd() : before + "\n" + last + "\n").trimStart();
  quote("");
  kept();
  b.setSelectionRange(b.value.length, b.value.length);
  b.scrollTop = b.scrollHeight;
}
// The agent's lane is not drawn again under his finger: a line made anew between press and release gives no click. The room's
// script draws what waited when the selection changes, so the release says that it did. The browser's menu keeps the release.
for (const kind of ["pointerdown", "pointerup", "pointercancel", "contextmenu"]) document.addEventListener(kind, () => {
  window.finger = kind === "pointerdown";
  if (!window.finger) document.dispatchEvent(new Event("selectionchange"));
}, true);
let marked = "", typing = false;
document.addEventListener("pointerdown", ev => {
  const element = ev.target.closest?.(SAID), held = getSelection();
  typing = document.activeElement === box();
  marked = element && !held.isCollapsed && element.contains(held.anchorNode) && element.contains(held.focusNode) ? held.toString().trim() : "";
}, true);
document.addEventListener("click", ev => {
  const form = lane(), reply = ev.target.closest?.(".exchanges .reply, .answer .reply"), element = ev.target.closest?.("a,button,summary") ? null : ev.target.closest?.(SAID);
  if (!form) return;
  const now = getSelection().toString().trim();
  const words = reply ? reply.closest("article").querySelector(".txt").textContent.trim().split("\n")[0].slice(0, 200)
    : element && (!now || now === marked) && (marked || (element.closest(".saying") ? element.textContent.trim() : sentence(element, ev.clientX, ev.clientY)));
  if (!words) return;
  if (!reply && form.dataset.quote === words) return quote("");
  if (box().value.trim() || element?.closest(".pane,.saying")) below(words); else quote(words);
  // On a phone a stray tap while he reads brings no keyboard up, and one while he writes leaves it up.
  if (reply || typing || !matchMedia("(pointer:coarse)").matches) box().focus({preventScroll: true});
  // The finger that then opens the box lands on the quote: he writes below it all the same.
  else box().addEventListener("click", ev => ev.target.setSelectionRange(ev.target.value.length, ev.target.value.length), {once: true});
});
document.addEventListener("keydown", ev => {
  if (ev.target !== box()) return;
  if (ev.key === "Escape") quote("");
  // On Home as in Chat: Enter sends, Shift+Enter starts a new line.
  if (ev.key === "Enter" && !ev.shiftKey && !ev.isComposing && box().closest(".saying")) { ev.preventDefault(); box().form.querySelector("[data-act=dm]").click(); }
});
// Before console_chat.js reads the box; what the console refuses comes back into it with the quote.
document.addEventListener("submit", ev => {
  const form = ev.target, field = form.elements?.text, words = form.dataset.quote;
  if (!words || !field.value.trim()) return;
  field.value = lines(words) + "\n" + field.value.trim();
  quote("");
}, true);
try { quote(localStorage[KEPT] || ""); } catch {}

lift();
paint();
document.onselectionchange = mark;
document.addEventListener("paste", ev => {
  const files = [...ev.clipboardData.files].filter(f => f.type.startsWith("image/"));
  if (!files.length || ev.target !== box()) return;
  ev.preventDefault();
  pictures(files);
});
mark();

const seenRows=new Set();
let watch;
const signs=()=>{
  const room=document.querySelector(".room[data-dm]"),scroller=document.querySelector("#rows");
  if(!document.body.dataset.key||!room?.dataset.room||!scroller||!IntersectionObserver)return;
  // One watcher for the page, not one per draw: the live draw adds rows to a page that is already open.
  if(!watch)watch=new IntersectionObserver(es=>{
    for(const e of es){
      const a=e.target,id=a.dataset.id&&!seenRows.has(a.dataset.id)?a.dataset.id:null;
      clearTimeout(a.seen);a.seen=0;
      if(!id||!e.isIntersecting||document.hidden)continue;
      a.seen=setTimeout(()=>{a.seen=0;seenRows.add(id);watch.unobserve(a);fetch("/api/owner/chat/signs",{method:"POST",headers:{"Content-Type":"application/json","X-Fleet-Page":document.body.dataset.key,...win?.headers()},body:JSON.stringify({room:document.querySelector(".room[data-dm]")?.dataset.room||"",rows:[id]})}).catch(()=>{});},1000);
    }
  },{root:scroller});
  scroller.querySelectorAll("article[data-id]").forEach(a=>a.dataset.id&&!seenRows.has(a.dataset.id)&&watch.observe(a));
};
// The live draw (console_chat.js) adds rows to a page that is already open, a swapped event replaces them all, and a tab opened in the
// background starts when he comes to it. Every one of them arms the watch again; the ids already signed stay signed.
document.addEventListener("swapped",()=>setTimeout(signs,2500));
document.addEventListener("fleet:chat-drawn",()=>setTimeout(signs,0));
document.addEventListener("visibilitychange",()=>{if(!document.hidden)setTimeout(signs,0);});
setTimeout(signs,2500);
