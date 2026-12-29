const doc=document,all=s=>doc.querySelectorAll(s);
let win;
const load=()=>import("/console_windows.js").then(m=>m.open()).catch(()=>{});
try{all("#hub-window")[0]&&{...localStorage,...sessionStorage}["fleet.approved.window"]&&load()}catch{}
function settle(){
  const n="numeric",w=Date();
  for(const t of all("time[datetime]")){
    const d=new Date(t.dateTime);
    // A time of another day keeps its date, one of another year its year too.
    if(+d)t.title=d,t.textContent=d.toLocaleString([],{...!w.startsWith(d.toDateString())&&{month:"short",day:n},...!w.includes(d.getFullYear())&&{year:n},hour:n,minute:n});
  }
}
function bottom(){
  const r=all("#rows")[0];
  if(!r)return;
  r.scrollTop=r.scrollHeight;
  if(getComputedStyle(r).overflowY=="visible")r.lastElementChild?.scrollIntoView();
}
// What he typed is found again by its card and its field, never by the field's name alone.
const cid=x=>x.closest("[data-id]")?.dataset.id,
  K=f=>""+[cid(f),f.form?.dataset.write,f.form?.dataset.seat,f.name],
  F=()=>all("main :is(textarea,input[name],select[name])");
async function refresh(){
  if(win)return win.refresh();
  try{
    const p=new DOMParser().parseFromString(await(await fetch(location)).text(),"text/html");
    win||window.off?.(p)||swap(p);
  }catch{window.off?.()}
}
function swap(p){
  const $=(s,d=doc)=>d.querySelector(s),
    now=doc.body.dataset,next=p.body.dataset;
  if(next.key&&!now.key)return location.reload();
  const r=$("#rows"),y=scrollY,top=$(".items")?.scrollTop,
    held=r&&r.scrollHeight-r.scrollTop-r.clientHeight<40?null:r?.scrollTop,
    sv=new Map([...F()]
    .filter(f=>f.value!==(f.options?(f.querySelector("[selected]")||f.options[0])?.value??"":f.defaultValue))
    .map(f=>[K(f),f.value])),
    // A fold is found again by its words, and by its card where every card has one. A count in the words changes with
    // the press, so digits are left out. Only a details has a summary, so [open] names it.
    H=x=>cid(x)+x.firstChild.textContent.replace(/\d/g,""),
    o=new Set([...all("main [open]>summary")].map(H));
  for(const s of ["main",".asof"])if($(s))$(s).innerHTML=$(s,p).innerHTML;
  for(const x of all("main summary"))if(o.has(H(x)))x.parentNode.open=1;
  doc.title=p.title;
  const i="link[rel=icon]";$(i).href=$(i,p).href;
  const n=+next.mentions;
  if(n>+now.mentions&&window.Notification?.permission=="granted")new Notification("fleet",{body:n+" messages name you",tag:"fleet-mention"});
  now.mentions=n;
  for(const f of F())if(sv.has(K(f)))f.value=sv.get(K(f));
  settle();
  const a=$("#rows");
  if(a)a.scrollTop=held??a.scrollHeight;
  ($(".items")||{}).scrollTop=top??0;
  scrollTo(0,y);
  doc.dispatchEvent(new Event("swapped"));
}
settle();bottom();
doc.onvisibilitychange=()=>doc.hidden||refresh();
