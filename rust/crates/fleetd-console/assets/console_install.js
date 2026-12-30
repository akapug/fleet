const HOME_STEPS = "Share (it may be in the menu by the address bar), then Add to Home Screen (press View More if you do not see it)";
(() => {
if (navigator.standalone || matchMedia("(display-mode: standalone)").matches || !matchMedia("(max-width:760px)").matches) return;
const KEY = "fleet.install", ua = navigator.userAgent, chat = () => document.querySelector("main[data-page=chat]");
// Read each time: another page of this console may have been told no since. What cannot be read cannot be kept: no card.
const over = () => { try { return !!localStorage.getItem(KEY); } catch { return true; } };
let card;
const away = () => card?.remove();
const done = () => { try { localStorage.setItem(KEY, "1"); } catch {} away(); };
const button = (text, press) => {
  const b = Object.assign(document.createElement("button"), { type: "button", className: "button", textContent: text, onclick: press });
  b.style.cssText = "font:inherit;background:none;cursor:pointer;margin:8px 8px 0 0";
  return b;
};
const link = (text, href) => {
  const a = Object.assign(document.createElement("a"), { className: "button", href, textContent: text, rel: "noreferrer" });
  a.style.cssText = "margin:8px 8px 0 0";
  return a;
};
const show = (text, ...presses) => {
  if (over() || chat()) return;
  away();
  card = Object.assign(document.createElement("section"), { id: "install", className: "notice" });
  card.append(Object.assign(document.createElement("b"), { textContent: "fleet on your home screen" }), document.createElement("br"),
    text, document.createElement("br"), ...presses, button("No thanks", done));
  document.querySelector("main")?.before(card);
};
addEventListener("pageshow", () => { if (over()) away(); });
addEventListener("storage", () => { if (over()) away(); });
addEventListener("appinstalled", done);
addEventListener("beforeinstallprompt", (e) => {
  if (chat()) return;
  // Also after a no: the browser's own bar would ask him again.
  e.preventDefault();
  show("It opens full screen from its own icon.", button("Add to home screen", async () => {
    // Either answer to the browser's question ends the card.
    try { await e.prompt(); await e.userChoice; done(); } catch { away(); }
  }));
});
if (/iPhone|iPod|iPad/.test(ua) || (/Macintosh/.test(ua) && navigator.maxTouchPoints > 1)) {
  const elsewhere = !/Safari\//.test(ua) || /CriOS|FxiOS|EdgiOS|OPiOS|GSA|FBAN|FBAV|Instagram/.test(ua);
  show((elsewhere ? "Open this page in Safari. Then press " : "Press ") + HOME_STEPS + ".");
} else if (!window.isSecureContext) {
  const secure = document.body.dataset.secure;
  if (secure) show("This address is not secure, so your browser cannot add fleet from it.", link("Open the secure page", secure + location.pathname + location.search));
}
})();
