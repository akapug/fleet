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
// A table, or the Agents lists drawn as rows of one grid.
function read(e){
  if(e.tagName=="TABLE"){
    const head=e.rows[0];
    if(!head||!head.cells.length||all("td",head).length)return;
    return {head,names:[...head.cells],box:e.closest(".scroll")||e,cells:r=>[...r.cells],
      rows:()=>[...e.rows].filter(r=>r!=head)};
  }
  return {head:e,names:[...e.children],box:e,cells:r=>[...(r.matches("details")?r.firstElementChild:r).children],
    rows:()=>{const out=[];for(let r=e.nextElementSibling;r;r=r.nextElementSibling)if(r.matches(".nr,details[data-seat]"))out.push(r);return out}};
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
  all("main table,main .nowh,main .agh").forEach((e,at)=>{
    const t=read(e);
    if(!t||e.dataset.sorts)return;
    e.dataset.sorts=1;
    // Where a table is drawn as cards, each number says the name of its column, and a card shows its first two until it is
    // pressed; a table whose page names its columns itself is drawn as that page has it.
    if(e.tagName=="TABLE"&&!all("td[data-l]",e).length&&!e.matches(".act"))for(const r of t.rows()){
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
      p.append(new Option("as listed",""),...can.map(([n,i])=>new Option(n.textContent.trim(),i)),...far.map(a=>new Option(a.textContent.trim(),a.href)));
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
const css=doc.createElement("style");
css.textContent=`main .ts{all:unset;cursor:pointer;font:inherit;color:inherit}main .ts:hover{color:var(--accent)}
main :is(.ts,.tf):focus-visible{outline:2px solid var(--accent);outline-offset:2px}
[aria-sort=descending] .ts::after{content:" \\25be"}[aria-sort=ascending] .ts::after{content:" \\25b4"}
main .tf{all:unset;cursor:pointer;padding-right:7px;font-size:.75em}:is(.tf,.tm)::before{content:"\\25b8"}:is(.tf,.tm)[aria-expanded=true]::before{content:"\\25be"}main .tm{display:none}
@media (max-width:760px){main .scroll>table.cols td[data-l]{display:inline-block;width:auto;padding:0 14px 2px 0}main .scroll>table.cols td[data-l]:has(>details:only-child){display:block}main td p.sub{margin:0}
main .tm{all:unset;cursor:pointer;float:right;padding:2px 6px 6px 14px;color:var(--mut)}main .tm:focus-visible{outline:2px solid var(--accent)}tr.brief>td:nth-child(n+3){display:none!important}}
:is(h2,h3):has(>.tf){cursor:pointer}.shut{display:none!important}.tpick{display:block;margin:6px 0;color:var(--mut)}`;
doc.head.append(css);
// Asked for while the page is still being read, the file can reach a table whose rows are not whole yet; wait for the
// read to end, and dress again on every swap as before.
if(doc.readyState=="loading")doc.addEventListener("DOMContentLoaded",dress,{once:true});else dress();
doc.addEventListener("swapped",dress);
