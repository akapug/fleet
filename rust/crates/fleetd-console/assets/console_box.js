// What the boxes he answers an agent in share, on Chat and on an agent's own page. Served as a module and loaded
// by his first mark, his first step into the box (both change the selection: BOX_PRESS in http.rs) or a press on
// Picture, so neither page pays for it. Two things only a pane did: 442 of 1,759 messages quoted a line of the
// agent's own words, and 118 showed a picture.
const box = () => document.querySelector("form[data-write] textarea");
const say = (text, bad) => {
  const s = document.querySelector("#said");
  if (s) { s.textContent = text; s.classList.toggle("bad", !!bad); }
};

// Quote: mark any words of a message and press Quote under them. They go into the box as "> ..." lines, below what he has
// written so far; a second quote goes below the first.
let button, text = "", row, leaving;
function put() {
  const b = box();
  if (!b || !text) return;
  // A room's message is also what he replies to (console_chat.js), which puts its writer's name in the box first.
  document.dispatchEvent(new CustomEvent("fleet:quote", {detail: row}));
  const before = b.value.replace(/\n*$/, "\n");
  b.value = (b.value ? before : "") + text.split("\n").map(l => ("> " + l).trimEnd()).join("\n") + "\n";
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

// A picture: each is kept as a file and its address goes where the cursor is, so he sees it and can take it out.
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
      got = await resp.json().catch(() => ({error: "the console answered " + resp.status}));
    } catch { got = {error: "no answer from the console"}; }
    if (got.error) return say("Picture not added: " + got.error, true);
    const b = box();
    b?.setRangeText("[image " + got.path + "] ", b.selectionStart, b.selectionEnd, "end");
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

document.onselectionchange = mark;
document.addEventListener("paste", ev => {
  const files = [...ev.clipboardData.files].filter(f => f.type.startsWith("image/"));
  if (!files.length || ev.target !== box()) return;
  ev.preventDefault();
  pictures(files);
});
mark();
