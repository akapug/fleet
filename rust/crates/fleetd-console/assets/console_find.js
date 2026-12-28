// Find, on every page. Its results are the links of the Page registry and the choices of the Choices page, read from it once.
// Words are taken in any order, and one that few links hold counts for more, so a whole sentence finds its switch too.
// Enter opens the link that holds them best; an address, or one word that several links hold, goes to the Map.
const d = document.querySelector("#palette"), q = d.querySelector("input"), views = d.querySelector(".palette-views");
const links = [...views.querySelectorAll("a")];
let shown = [q, ...links], best;

function find() {
  const held = q.value.toLowerCase().split(/[\s,.?!]+/).filter(Boolean).map(w => links.map(a => a.text.toLowerCase().includes(w)));
  const worth = links.map((_, i) => held.reduce((n, h) => n + (h[i] && 1 / h.filter(Boolean).length), 0));
  const most = Math.max(...worth), top = links.filter((_, i) => worth[i] === most);
  best = most && (held.length > 1 || top.length < 2) && top[0];
  shown = [q, ...links.filter((a, i) => !(a.hidden = held.length > 0 && (!most || worth[i] < most / 2)))];
}

function add(choice) {
  const part = (tag, text) => Object.assign(document.createElement(tag), {textContent: text});
  const said = [...choice.querySelectorAll("button")].map(b => b.textContent + " " + b.title);
  const link = part("a", choice.querySelector("h3").textContent + " ");
  link.href = "/choices#" + choice.id;
  // What it is set to now, as the page says it; a visitor's copy has no sentence.
  link.append(part("small", choice.querySelector("p:not(.sub)")?.textContent || "Choices"),
    Object.assign(part("i", [choice.parentNode.previousElementSibling.textContent, ...said].join(" ")), {hidden: true}));
  views.append(link);
  links.push(link);
}

const read = fetch("/choices").then(async page => {
  new DOMParser().parseFromString(await page.text(), "text/html").querySelectorAll("[data-choice]").forEach(add);
}).catch(() => {}).then(find);

q.oninput = find;
// Enter pressed before the choices are here waits for them, or it would open a page that holds only one of his words.
export async function go() {
  await read;
  if (best) best.click(); else q.form.submit();
}
// A link to a place on this same page loads nothing, so the dialog has to go by itself.
views.addEventListener("click", e => e.target.closest("a") && d.close());
document.addEventListener("keydown", e => {
  if (!d.open || !/^Arrow(Down|Up)$/.test(e.key)) return;
  e.preventDefault();
  shown[(shown.indexOf(document.activeElement) + (e.key === "ArrowDown" ? 1 : shown.length - 1)) % shown.length].focus();
});
