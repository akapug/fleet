// Find, on every page. Its results are the links of the Page registry, the choices of the Choices page, the agents of the
// Agents page and the questions of Guards, each read once.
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
  // An agent's whole name is that agent, whatever other links hold it; agents and questions are listed only once he types.
  best = links.find(a => a.dataset.agent === q.value.trim().toLowerCase()) || best;
  shown = [q, ...links.filter((a, i) => !(a.hidden = a !== best && (held.length ? !most || worth[i] < most / 2 : "typed" in a.dataset)))];
}

const part = (tag, text) => Object.assign(document.createElement(tag), {textContent: text});

// Read when Find opens, so no page carries the names; it lists what the Agents page gives this reader.
function agent(row) {
  const name = row.dataset.seat, link = part("a", name + " ");
  link.href = "/seats?seat=" + encodeURIComponent(name);
  link.dataset.agent = name.toLowerCase();
  link.dataset.typed = "";
  link.append(part("small", "Agent"));
  views.append(link);
  links.push(link);
}

function add(choice) {
  const said = [...choice.querySelectorAll("button")].map(b => b.textContent + " " + b.title);
  const link = part("a", choice.querySelector("h3").textContent + " ");
  link.href = "/choices#" + choice.id;
  // What it is set to now, as the page says it; a visitor's copy has no sentence.
  link.append(part("small", choice.querySelector("p:not(.sub)")?.textContent || "Choices"),
    Object.assign(part("i", [choice.parentNode.previousElementSibling.textContent, ...said].join(" ")), {hidden: true}));
  views.append(link);
  links.push(link);
}

// A question on Guards: listed only once he types, and its address opens the folds above it.
function ask(on) {
  const link = part("a", on.dataset.ask + " ");
  link.href = "/guards#" + on.id;
  link.dataset.typed = "";
  link.append(part("small", "Guards"), Object.assign(part("i", on.dataset.words), {hidden: true}));
  views.append(link);
  links.push(link);
}

const each = (address, rows, one) => fetch(address).then(async page => {
  new DOMParser().parseFromString(await page.text(), "text/html").querySelectorAll(rows).forEach(one);
}).catch(() => {});

const read = Promise.all([each("/choices", "[data-choice]", add), each("/seats?show=all", "details[data-seat]", agent), each("/guards", "[data-ask]", ask), each("/guards?part=rest", "[data-ask]", ask)]).then(find);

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
