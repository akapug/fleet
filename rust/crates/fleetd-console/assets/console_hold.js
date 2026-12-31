const got={};
let miss="";
function get(u){return got[u]||=import(u+miss).catch(e=>{delete got[u];miss+=miss?"1":"?";throw e})}
// A form's press (crate::press): the answer and the send are console_press.js's.
async function press(e,f,u){
  e.preventDefault();
  if(f.dataset.busy)return;
  const by=e.submitter,word=by?.textContent,all=[...f.querySelectorAll("button:enabled")];
  f.dataset.busy=1;
  for(const b of all)b.disabled=true;
  if(by)by.textContent=by.dataset.busy||"Saving…";
  const m=await get(u).catch(()=>0);
  delete f.dataset.busy;
  for(const b of all)b.disabled=false;
  if(by)by.textContent=word;
  if(m)m.send(f,by);else f.querySelector("output").textContent="No answer from fleet. Try again.";
}
// A button that opens something: a row's act, a message's Send, Picture.
async function hold(b,u,then="open"){
  if(b.disabled)return;
  const word=b.textContent;
  b.disabled=true;
  if(b.dataset.act=="dm")b.textContent="Sending…";
  const m=await get(u).catch(()=>0);
  b.disabled=false;
  b.textContent=word;
  document.querySelector("#said.held")?.remove();
  if(m)m[then](b);
  else b.after(Object.assign(document.createElement("p"),{id:"said",className:"press-said held bad",textContent:"No answer from fleet. Try again."}));
}
addEventListener("offline",()=>off());
addEventListener("online",()=>refresh());
// A button that asks for, or reads, an approval of this window.
addEventListener("click",({target:b})=>b.dataset?.win!=null&&hold(b,"/console_windows.js"));
addEventListener("load",()=>{
  const has=s=>document.querySelector(s),want=[];
  if(has("[data-act]"))want.push("/console_seats.js");
  if(has("[data-act],form[data-press]"))want.push("/console_press.js");
  if(has("[data-picture],form[data-seat]"))want.push("/console_box.js");
  for(const u of want)get(u).catch(()=>{});
});
// No room is drawn again under his finger or his mouse button: a line made anew between press and release gives no click. The
// room's script (console_chat.js) draws what waited when the selection changes, so the release says that it did. The browser's
// menu keeps the release.
for(const kind of["pointerdown","pointerup","pointercancel","contextmenu"])document.addEventListener(kind,()=>{
  window.finger=kind==="pointerdown";
  if(!window.finger)document.dispatchEvent(new Event("selectionchange"));
},true);
// The one line at the top of a page that says what is wrong with it: signed out, or no signal.
function tell(text,link,href="/on-you#sign-in"){
  let p=document.querySelector("#lost");
  if(!p){p=document.createElement("p");p.id="lost";p.className="notice warn";p.setAttribute("role","status");document.querySelector("main").before(p)}
  p.replaceChildren(text);
  if(link)p.append(" ",Object.assign(document.createElement("a"),{href,textContent:link}));
}
// Whoever has no menu is not the owner: his way in is his own, and the first page says where he stands.
const out=more=>{
  const [said,...way]=document.querySelector("#menu")?["You are signed out."+more,"Sign in again."]:["You are not let in here now."+more,"See why.","/"];
  tell(said,...way);
  return said;
};
// A press refused because he is signed out says so in plain words, wherever its answer goes, and at the top with the way
// in. The two refusals are the server's own (http.rs); they are only worded here.
const net=window.fetch;
window.fetch=async(...a)=>{
  const r=await net(...a);
  if(r.status!=403||!/session cookie|enrolled owner device/.test((await r.clone().json().catch(()=>0))?.error))return r;
  return Response.json({error:out(" Nothing was sent.")},{status:403});
};
// Asked before a page read again is drawn over this one (console.js refresh, console_chat.js draw): true keeps this one.
// A signed-out page is not drawn over a signed-in one, nor any page over a half-filled form a press made.
let at=new Date;
function off(p){
  if(!p?.querySelector("main")){tell("No signal. This page is from "+at.toLocaleTimeString([],{hour:"numeric",minute:"2-digit"})+".");return true}
  if(document.body.dataset.key&&!p.body.dataset.key){if(!document.querySelector("#lost")?.textContent.startsWith("You are"))out("");return true}
  document.querySelector("#lost")?.remove();
  if([...document.querySelectorAll("form.ask input")].some(f=>f.value.trim()))return true;
  keepCards();
  at=new Date;
  return false;
}
// A card he typed in stays when the new page no longer has it: greyed, with his words and what was said of it.
function keepCards(){
  const cards=()=>[...document.querySelectorAll("main .card[data-id]")];
  const mine=cards().filter(c=>[...c.querySelectorAll("textarea,input[name]")].some(f=>f.value.trim()&&f.value!==f.defaultValue))
    .map(c=>[c,c.previousElementSibling?.dataset.id]);
  if(mine.length)document.addEventListener("swapped",()=>{
    for(const[c,before]of mine){
      const now=cards();
      if(now.some(n=>n.dataset.id===c.dataset.id))continue;
      const at=now.find(n=>n.dataset.id===before);
      if(at)at.after(c);else document.querySelector("main").prepend(c);
      if(c.dataset.gone)continue;
      c.dataset.gone=1;
      c.style.filter="grayscale(1) opacity(.65)";
      for(const b of c.querySelectorAll("button"))b.disabled=true;
      for(const f of c.querySelectorAll("textarea,input[name]"))f.readOnly=true;
      c.prepend(Object.assign(document.createElement("p"),{className:"notice",textContent:"This no longer waits for you. Your words are kept here."}));
    }
  },{once:true});
}
// Back to a page he had scrolled up in (a chat room) finds him where he read, not at its newest row. A page opened
// any other way is left as it is drawn.
const PLACE="fleet.place."+location.pathname+location.search;
addEventListener("pagehide",()=>{
  const r=document.querySelector("#rows");
  if(!r)return;
  const up=r.scrollHeight-r.scrollTop-r.clientHeight>40||r.lastElementChild?.getBoundingClientRect().bottom>innerHeight+40;
  try{sessionStorage.setItem(PLACE,JSON.stringify(up?[r.scrollTop,scrollY]:0))}catch{}
});
addEventListener("pageshow",()=>{
  const r=document.querySelector("#rows");
  if(!r||performance.getEntriesByType("navigation")[0]?.type!="back_forward")return;
  let to;
  try{to=JSON.parse(sessionStorage.getItem(PLACE))}catch{}
  if(to){r.scrollTop=to[0];scrollTo(0,to[1])}
});
// The header's menus and a mood's words close on Escape and on a press outside them; the Menu button is not outside. A row's fold stays.
const kbOpen=()=>document.querySelectorAll("header details[open],details.mf[open]");
addEventListener("keydown",e=>{
  if(e.key==="Escape")for(const d of kbOpen()){const had=d.contains(document.activeElement);d.open=false;if(had)d.firstElementChild.focus()}
});
addEventListener("pointerdown",({target:t})=>{
  if(!t.closest("#menu,#menu+label"))for(const d of kbOpen())if(!d.contains(t))d.open=false;
});
// The keyboard keeps its place when what had it leaves the page (a redraw, a form that closes): the same control, else its
// row or card, else the next one. A field he is in is never left, nothing scrolls, and a press elsewhere forgets the place.
const KB="[data-seat]:is(.pane,details),.card[data-id],[data-pane]";
const kbBoxes=()=>[...document.querySelectorAll("main :is("+KB+")")];
const kbKey=b=>b.dataset.seat||b.dataset.id||b.dataset.pane;
const kbSign=c=>[c.tagName,c.name,c.getAttribute("href"),c.form?.dataset.write,c.dataset.act||c.dataset.decide,c.dataset.choice,c.textContent.replace(/\d/g,"")].join("|");
let kbHad;
addEventListener("pointerdown",()=>kbHad=0);
addEventListener("focusin",({target:c})=>{
  if(!c.closest("main"))return kbHad=0;
  const all=kbBoxes(),at=all.indexOf(c.closest(KB));
  kbHad={c,me:kbSign(c),ids:at<0?[]:[...all.slice(at),...all.slice(0,at).reverse()].map(kbKey)};
});
new MutationObserver(()=>{
  if(!kbHad||kbHad.c.isConnected||document.activeElement!==document.body)return;
  const all=kbBoxes(),{me,ids}=kbHad,mine=all.find(b=>kbKey(b)===ids[0]);
  const same=[...(mine||(ids.length?null:document.querySelector("main")))?.querySelectorAll("summary,button,a[href],input,select,textarea")||[]].find(c=>kbSign(c)===me&&c.checkVisibility());
  let to=same;
  if(!to){
    const box=mine||ids.map(i=>all.find(b=>kbKey(b)===i)).find(b=>b);
    if(!box)return;
    to=box.localName==="details"?box.firstElementChild:box;
    if(to===box)box.tabIndex=-1;
  }
  to.focus({preventScroll:true});
  try{to.setSelectionRange(1e9,1e9)}catch{}
}).observe(document,{childList:true,subtree:true});
