const doc=document,all=(s,d=doc)=>[...d.querySelectorAll(s)];
const UNIT={s:1,sec:1,ms:.001,m:60,min:60,minute:60,h:3600,hour:3600,d:86400,day:86400,w:604800,week:604800,
  b:1,kb:1e3,mb:1e6,gb:1e9,tb:1e12,kib:1024,mib:1048576,gib:1073741824};
const NONE=/^(|-+|\u2014|\.+|none|unknown.*|not (read|known|checked|measured|in use).*|speed not read|room not read|no reading|never)$/i;
const sorts=new Map(),KEY="fleet.folds";
let folds={};
try{folds=JSON.parse(localStorage[KEY]||"{}")}catch{}

// A cell's text as a number: "38% of 200%" is 38, "3h29m" its seconds, "1.5 GB" its bytes. NaN when it is words.
function number(t){
  t=t.replace(/^(about|at least|over|under|\u2265|\u2264|~)\s*/i,"").replace(/(\d),(?=\d{3})/g,"$1");
  const span=t.match(/^(\d+(?:\.\d+)?\s*[a-z]+\s*)+(?=ago|old|$)/i);
  if(span){
    let sum=0;
    for(const [,n,u] of span[0].matchAll(/(\d+(?:\.\d+)?)\s*([a-z]+)/gi)){const k=u.toLowerCase(),x=UNIT[k]??UNIT[k.replace(/s$/,"")];if(!x)return NaN;sum+=n*x}
    return sum;
  }
  const m=t.match(/^[+-]?\d+(?:\.\d+)?(?=$|\s|%|\/)/);
  return m?+m[0]:NaN;
}
function value(cell){
  const t=cell?.querySelector("time[datetime]"),s=(cell?.textContent||"").trim();
  if(t)return {s,n:+new Date(t.dateTime)};
  return NONE.test(s)?null:{s,n:number(s)};
}
function read(e){
  const head=e.rows[0];
  if(!head||!head.cells.length||all("td",head).length)return;
  return {head,names:[...head.cells],box:e.closest(".scroll")||e,cells:r=>[...r.cells],
    rows:()=>[...e.rows].filter(r=>r!=head)};
}
function sort(t,i,down){
  const rows=t.rows(),groups=[];
  if(!rows.length)return;
  // A row of one wide cell belongs to the row above it.
  for(const r of rows)if(groups.length&&t.names.length>1&&t.cells(r).length==1)groups.at(-1).rows.push(r);else groups.push({rows:[r],v:value(t.cells(r)[i])});
  const said=groups.filter(g=>g.v),byNumber=said.every(g=>!isNaN(g.v.n));
  if(down==null)down=byNumber;
  const order=(a,b)=>byNumber?a.v.n-b.v.n:a.v.s.localeCompare(b.v.s,undefined,{numeric:true,sensitivity:"base"});
  said.sort((a,b)=>down?order(b,a):order(a,b));
  // What did not read is last both ways: no reading is not the smallest one.
  const mark=doc.createComment("");
  rows[0].before(mark);
  for(const g of [...said,...groups.filter(g=>!g.v)])for(const r of g.rows)mark.before(r);
  mark.remove();
  t.names.forEach((n,k)=>k==i?n.setAttribute("aria-sort",down?"descending":"ascending"):n.removeAttribute("aria-sort"));
  if(t.pick)t.pick.value=i;
  return down;
}
function fold(h,shut){
  const level=+h.tagName[1];
  for(let e=h.nextElementSibling;e&&!(/^H[1-6]$/.test(e.tagName)&&+e.tagName[1]<=level);e=e.nextElementSibling)e.classList.toggle("shut",shut);
  h.querySelector(".tf").setAttribute("aria-expanded",!shut);
}
function dress(){
  all("main table").forEach((e,at)=>{
    const t=read(e);
    if(!t||e.dataset.sorts)return;
    e.dataset.sorts=1;
    // Where a table is drawn as cards, each number says the name of its column, and a card shows its first two until it is
    // pressed; a table whose page names its columns itself is drawn as that page has it.
    if(!all("td[data-l]",e).length&&!e.matches(".act"))for(const r of t.rows()){
      const cells=t.cells(r);
      cells.forEach((c,i)=>{const n=t.names[i]?.textContent.trim();if(i&&n&&c.colSpan==1&&c.textContent.trim())c.dataset.l=n.replace(/\s*[\u25be\u25b4]$/,"")});
      if(cells.length<4)continue;
      const b=doc.createElement("button");
      b.type="button";b.className="tm";b.ariaLabel="The rest of this row";b.setAttribute("aria-expanded",false);
      cells[0].prepend(b);r.classList.add("brief");
      r.addEventListener("click",ev=>{if(!ev.target.closest("a,button:not(.tm),input,select,summary,label"))b.setAttribute("aria-expanded",!r.classList.toggle("brief"))});
    }
    const id=at+t.names.map(n=>n.textContent).join("|");
    const go=(i,down)=>sorts.set(id,[i,sort(t,i,down)]);
    const can=t.names.map((n,i)=>[n,i]).filter(([n])=>n.textContent.trim()&&!n.querySelector("a"));
    const far=t.names.map(n=>n.querySelector("a")).filter(Boolean);
    if(t.rows().length>1&&(can.length||far.length)){
      for(const [n,i] of can){
        const b=doc.createElement("button");
        b.type="button";b.className="ts";b.title="Sort by "+n.textContent.trim();
        b.append(...n.childNodes);n.append(b);
        b.onclick=()=>go(i,n.hasAttribute("aria-sort")?n.getAttribute("aria-sort")=="ascending":null);
      }
      const l=doc.createElement("label"),p=t.pick=doc.createElement("select");
      l.className="tpick";l.append("Sort by ",p);
      if(can.length)p.append(new Option("as listed",""));
      p.append(...can.map(([n,i])=>new Option(n.textContent.trim(),i)),...far.map(a=>new Option(a.textContent.trim(),a.href,false,!!a.closest("[aria-sort]"))));
      p.onchange=()=>p.value===""?location.reload():isNaN(p.value)?location.assign(p.value):go(+p.value,null);
      if(!t.head.getClientRects().length||t.head.getBoundingClientRect().height<2)t.box.before(l);
      const kept=sorts.get(id);
      if(kept)go(...kept);
    }
    // The heading right over the table, past a line of its own.
    let h=t.box.previousElementSibling;
    for(let n=0;h&&n<2&&/^(P|LABEL|FORM)$/.test(h.tagName);n++)h=h.previousElementSibling;
    if(!h||!/^H[23]$/.test(h.tagName)||h.querySelector(".tf"))return;
    const name=location.pathname+(new URLSearchParams(location.search).get("tab")||"")+"#"+(h.id||h.firstChild?.textContent.trim());
    const b=doc.createElement("button");
    b.type="button";b.className="tf";b.ariaLabel="Fold "+h.textContent.trim();
    h.prepend(b);fold(h,!!folds[name]);
    h.addEventListener("click",ev=>{
      if(ev.target.closest("a,button:not(.tf),input,select"))return;
      const shut=b.getAttribute("aria-expanded")=="true";
      fold(h,shut);
      if(shut)folds[name]=1;else delete folds[name];
      try{localStorage[KEY]=JSON.stringify(folds)}catch{}
    });
  });
  doc.documentElement.dataset.tables=1;
}
// refresh() is console.js's, which every page carries.
// A chart of bars (crate::look stacked_bars) is plain links: a bar, a name, a range (crate::activity_view). Here a press
// draws the answer in place, the bar under the pointer or the finger says what it holds over the chart, the arrow keys walk
// the bars, and the view he chose is kept in this browser: an address that names nothing brings it back.
const VIEW="fleet.view:"+location.pathname;
let box,drag,back;
const again=()=>refresh();
const bars=()=>all("main .hit a");
const hush=()=>{box?.remove();box=null};
function say(a){
  hush();
  if(!a)return;
  const r=a.getBoundingClientRect(),c=a.closest(".stack-chart").getBoundingClientRect();
  box=doc.createElement("div");box.className="readout";box.textContent=a.getAttribute("aria-label");
  doc.body.append(box);
  // Beside the bar for a pointer; over the chart for a finger, which hides what is under it.
  box.style.left=Math.max(8,Math.min(innerWidth-box.offsetWidth-8,drag?r.left-box.offsetWidth/2:r.right+box.offsetWidth+20>innerWidth?r.left-box.offsetWidth-10:r.right+10))+"px";
  box.style.top=Math.max(8,drag?c.top-box.offsetHeight-6:c.top+12)+"px";
}
function go(a){
  const u=new URL(a.href?.baseVal??a.href,location);
  back=a.closest(".hit")?0:a.firstChild.textContent+a.textContent.split(" ")[0];
  history.pushState(0,"",u);
  u.searchParams.delete("at");
  try{localStorage[VIEW]=u.search}catch{}
  hush();again();
}
function chart(){
  const list=bars(),on=list.findIndex(a=>a.querySelector(".on"));
  list.forEach((a,i)=>{
    const t=a.querySelector("title");
    if(t){a.setAttribute("aria-label",t.textContent);t.remove()}
    a.setAttribute("tabindex",i==(on<0?list.length-1:on)?0:-1);
  });
  if(back==null)return;
  // The press took the focus's own element away: the same one of the new page has it.
  (back?all("main .sheet a").find(a=>!a.closest(".hit")&&a.firstChild.textContent+a.textContent.split(" ")[0]==back)||all("main .view a")[0]:list[on])?.focus({preventScroll:true});
  back=null;hush();
}
if(all("main .view").length){
  const at=(e,p=doc.elementFromPoint(e.clientX,e.clientY))=>p?.closest?.(".hit a");
  doc.addEventListener("click",e=>{
    const a=e.target.closest?.("main .sheet a");
    if(!a||e.button||e.metaKey||e.ctrlKey||e.shiftKey||new URL(a.href?.baseVal??a.href,location).pathname!=location.pathname)return;
    e.preventDefault();go(a);
  });
  doc.addEventListener("pointermove",e=>{if(e.pointerType!="touch")say(at(e,e.target));else if(drag){const a=at(e);if(a&&a!=drag.a){drag={a,moved:1};say(a)}}});
  doc.addEventListener("pointerdown",e=>{if(e.pointerType=="touch"){const a=at(e,e.target);drag=a&&{a};if(a){e.target.releasePointerCapture?.(e.pointerId);say(a)}else hush()}});
  doc.addEventListener("pointerup",()=>{const d=drag;drag=0;if(d){hush();if(d.moved)go(d.a)}});
  doc.addEventListener("pointercancel",()=>{drag=0;hush()});
  doc.addEventListener("focusin",e=>{const a=e.target.closest?.(".hit a");if(a?.matches(":focus-visible"))say(a);else hush()});
  doc.addEventListener("keydown",e=>{
    const list=bars(),i=list.indexOf(doc.activeElement),step={ArrowLeft:-1,ArrowRight:1}[e.key];
    if(e.key=="Escape")hush();
    if(i<0||!step)return;
    e.preventDefault();list[i+step]?.focus();
  });
  addEventListener("popstate",again);
  chart();
  doc.addEventListener("swapped",chart);
  let kept;
  try{kept=localStorage[VIEW]}catch{}
  if(kept&&!location.search){history.replaceState(0,"",kept+location.hash);again()}
}
// The Agents table: its list and order stand in the address and are kept here, so an address that names nothing brings them back.
if(doc.querySelector(".ag-bar")){
  const keep=()=>{const u=new URLSearchParams(location.search),k=new URLSearchParams;
    for(const n of ["show","sort","turn"])if(u.get(n))k.set(n,u.get(n));
    if(u.get("show"))try{localStorage[VIEW]="?"+k}catch{}};
  doc.addEventListener("change",e=>{const s=e.target.closest(".ag-find select");if(!s)return;if(s.name=="sort")s.form.elements.turn?.remove();s.form.requestSubmit()});
  let kept;
  try{kept=localStorage[VIEW]}catch{}
  if(kept&&!location.search){history.replaceState(0,"",kept+location.hash);again()}else keep();
}
const css=doc.createElement("style");
css.textContent=`main .ts{all:unset;cursor:pointer;font:inherit;color:inherit}main .ts:hover{color:var(--accent)}
main :is(.ts,.tf):focus-visible{outline:2px solid var(--accent);outline-offset:2px}
[aria-sort=descending] :is(.ts,a)::after{content:" \\25be"}[aria-sort=ascending] :is(.ts,a)::after{content:" \\25b4"}
main .tf{all:unset;cursor:pointer;padding-right:7px;font-size:.75em}:is(.tf,.tm)::before{content:"\\25b8"}:is(.tf,.tm)[aria-expanded=true]::before{content:"\\25be"}main .tm{display:none}
@media (max-width:760px){main .scroll>table.cols td[data-l]{display:inline-block;width:auto;padding:0 14px 2px 0}main .scroll>table.cols td[data-l]:has(>details:only-child){display:block}main td p.sub{margin:0}
main .tm{all:unset;cursor:pointer;float:right;padding:2px 6px 6px 14px;color:var(--mut)}main .tm:focus-visible{outline:2px solid var(--accent)}tr.brief>td:nth-child(n+3){display:none!important}}
:is(h2,h3):has(>.tf){cursor:pointer}.shut{display:none!important}.tpick{display:block;margin:6px 0;color:var(--mut)}`;
doc.head.append(css);
// Asked for while the page is still being read, the file can reach a table whose rows are not whole yet; wait for the
// read to end, and dress again on every swap as before.
if(doc.readyState=="loading")doc.addEventListener("DOMContentLoaded",dress,{once:true});else dress();
doc.addEventListener("swapped",dress);
