const doc=document,all=s=>doc.querySelectorAll(s);
let win;
const load=b=>import("/console_windows.js").then(m=>m.open(b)).catch(()=>{if(b)b.textContent="Retry"});
doc.addEventListener("click",({target:b})=>b.dataset?.win!=null&&load(b));
try{if(doc.getElementById("hub-window")&&sessionStorage["fleet.approved.window"])load()}catch{}
function settle(){
  for(const t of all("time[datetime]")){
    const d=new Date(t.dateTime);
    if(!isNaN(d)){t.textContent=d.toLocaleTimeString([],{hour:"numeric",minute:"2-digit",timeZoneName:"short"}).replace(/ (UTC|GMT).*/,"");t.title=d.toString()}
  }
}
function bottom(){
  const r=doc.getElementById("rows");
  if(!r)return;
  r.scrollTop=r.scrollHeight;
  if(getComputedStyle(r).overflowY==="visible")r.lastElementChild?.scrollIntoView();
}
const keyOf=f=>[f.form?.dataset.write,f.form?.dataset.seat,f.name].join("|");
const fields=()=>all("main textarea,main input[name],main select[name]");
async function refresh(){
  if(win)return win.refresh();
  try{
    const p=new DOMParser().parseFromString(await(await fetch(location.href)).text(),"text/html");
    if(!win)swap(p);
  }catch{}
}
function swap(p){
  const $=(s,d=doc)=>d.querySelector(s);
  const now=doc.body.dataset,next=p.body.dataset;
  if(next.key&&!now.key)return location.reload();
  const r=$("#rows"),list=$(".items"),y=scrollY,top=list?.scrollTop;
  const held=r&&r.scrollHeight-r.scrollTop-r.clientHeight<40?null:r?.scrollTop;
  const saved=new Map([...fields()]
    .filter(f=>f.value!==(f.options?(f.querySelector("[selected]")||f.options[0])?.value??"":f.defaultValue))
    .map(f=>[keyOf(f),f.value]));
  const folds=new Set([...all("main details[open]>summary")].map(x=>x.firstChild.textContent));
  $("main").innerHTML=$("main",p).innerHTML;
  for(const x of all("main details>summary"))if(folds.has(x.firstChild.textContent))x.parentNode.open=true;
  if($(".asof"))$(".asof").innerHTML=$(".asof",p).innerHTML;
  doc.title=p.title;
  $("link[rel=icon]").href=$("link[rel=icon]",p).href;
  const n=+next.mentions;
  if(n>+now.mentions&&window.Notification?.permission==="granted")new Notification("fleet",{body:n+" messages name you",tag:"fleet-mention"});
  now.mentions=n;
  for(const f of fields())if(saved.has(keyOf(f)))f.value=saved.get(keyOf(f));
  settle();
  const a=$("#rows");
  if(a)a.scrollTop=held??a.scrollHeight;
  if($(".items"))$(".items").scrollTop=top??0;
  scrollTo(0,y);
  doc.dispatchEvent(new Event("swapped"));
}
settle();bottom();
doc.addEventListener("visibilitychange",()=>{if(!doc.hidden)refresh()});
