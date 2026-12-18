(()=>{
const $=(s,d=document)=>d.querySelector(s),all=(s,d=document)=>[...d.querySelectorAll(s)],el=(t,c,w="")=>Object.assign(document.createElement(t),{className:c,textContent:w});
const on=document.addEventListener.bind(document),cap={capture:true,passive:true};
const pane=()=>$("[data-live]"),room=()=>$(".room[data-room]"),text=()=>$("form.post textarea"),rowOf=id=>$('#rows [data-id="'+CSS.escape(id)+'"]');
// Storage a browser refuses is storage that remembers nothing, never a script that stops.
const kept=(k,v)=>{try{return v===undefined?localStorage[k]:(localStorage[k]=v);}catch{}};
// Without a room a wide window opens the one last read, else the one that spoke last; a narrow one shows the list.
if(pane()&&!location.pathname.startsWith("/chat/dm-"))kept("fleet.chat.room",decodeURIComponent(location.pathname.slice(6)));
else if(!pane()&&!location.search&&$(".raildrag")?.offsetWidth){
  const l=all(".items a"),at=n=>n&&l.find(a=>decodeURIComponent(a.pathname)==="/chat/"+n),go=at(kept("fleet.chat.room"))||at($(".items").dataset.first);
  if(go&&!$(".notice.warn"))location.replace(go.href);
}
$("#new")?.scrollIntoView();
const low=r=>r.scrollHeight-r.scrollTop-r.clientHeight<40;
// A reader at the newest message stays at it when the room's height changes: a phone's keyboard, the approval line above.
// Only scrolling up leaves the end: a room that just got lower still stands where it stood.
let end,top=0;
const sized=new ResizeObserver(()=>{latest();if(end)bottom();});
function latest(){
  const r=$("#rows"),b=$(".jump");
  if(b)b.hidden=end=low(r)||end&&r.scrollTop>=top;
  top=r?.scrollTop;
}
on("scroll",latest,cap);
// settle() writes the hour; a row of another day says its day too.
function days(){
  for(const t of all("#rows time")){
    const d=new Date(t.dateTime);
    if(d.toDateString()!==new Date().toDateString())t.textContent=d.toLocaleDateString([],{month:"short",day:"numeric"})+", "+t.textContent;
  }
}
on("click",async ev=>{
  const t=ev.target,row=t.closest("article");
  if(t.matches(".jump"))bottom();
  else if(t.matches(".whole")){
    ev.preventDefault();
    if("cut" in t.dataset){
      const page=await load("?full=1&last="+all("#rows article").length*2),r=page&&all("#rows article",page).find(a=>a.dataset.id===row.dataset.id);
      if(!r||!row.dataset.id)return location.assign(t.href);
      $(".txt",row).textContent=$(".txt",r).textContent;delete t.dataset.cut;
    }
    t.textContent=row.classList.toggle("open")?"Show less":"Show more";
  }else if(t.closest(".quote")){
    const to=row.dataset.reply&&rowOf(row.dataset.reply);
    if(to){to.scrollIntoView({block:"center"});to.classList.add("flash");setTimeout(()=>to.classList.remove("flash"),1500);}
  }
});
// The browser asks for leave only on a gesture, and only where the address allows notifications.
function offer(){
  if(window.Notification?.permission!=="default"||$(".notify"))return;
  const n=el("button","notify","Notify me when I am named");n.type="button";
  n.onclick=()=>Notification.requestPermission().then(()=>n.remove());
  $(".here")?.append(n);
}
// Drag the room list. Its width is remembered (arc.rail.chat); a double-click clears it. The phone hides the handle in CSS.
function rail(){
  const h=$("#chatrail"),g=$(".chat"),k="arc.rail.chat";
  if(!h)return;
  const put=n=>{kept(k,n);g.style.setProperty("--railw",n?Math.max(180,Math.min(g.clientWidth>>1,n))+"px":"");};
  put(+kept(k)||0);
  h.ondblclick=()=>put(0);
  h.onpointerdown=e=>{
    h.setPointerCapture(e.pointerId);
    const a=g.firstElementChild.clientWidth-e.clientX;
    h.onpointermove=v=>put(a+v.clientX);
    h.onpointerup=()=>h.onpointermove=null;
  };
}
const load=async url=>{try{return new DOMParser().parseFromString(await(await fetch(url,{headers:win?.headers()})).text(),"text/html");}catch{}};
const flying=new Set();
// The room as it is now. Messages on their way stay under the last row; a reader who scrolled up keeps their place.
async function draw(){
  const was=win,arrived=[...flying].filter(a=>a.done),page=await load(location.href),now=pane(),next=page&&$("[data-live]",page),r=$("#rows");
  if(was!==win)return draw();
  if(!now||!next)return;
  if(!$("form.post",next)!==!text())return location.reload();
  arrived.forEach(a=>flying.delete(a));
  // A pointer already on Reply is about to press it: the room does not move under it, and Latest shows instead.
  latest();
  const stay=end&&!$(".reacts:hover"),edge=r.getBoundingClientRect().top,mark=all("article[data-id]",r).find(a=>a.getBoundingClientRect().bottom>edge),y=mark?.getBoundingClientRect().top;
  const old=new Map(all("article[data-id]",r).map(a=>[a.dataset.id,a])),news=$("#new"),after=news?.nextElementSibling?.dataset.id;
  r.replaceChildren(...$("#rows",page).children,...flying);
  // A message that did not change stays the element it was: opened stays open, and Reply stays under the mouse.
  for(const a of all("article[data-id]",r)){
    const o=old.get(a.dataset.id);
    if(o&&[".meta small",".rx",o.matches(".open")?"b":".txt"].every(s=>$(s,o)?.textContent===$(s,a)?.textContent))a.replaceWith(o);
  }
  if(after&&!$("#new"))rowOf(after)?.before(news);
  $("h2",now).replaceWith($("h2",next));
  $(".items").replaceChildren(...$(".items",page).childNodes);
  for(const k of["gen","unread"])if(next.dataset[k])now.dataset[k]=next.dataset[k];else delete now.dataset[k];
  document.title=page.title;$("link[rel=icon]").href=$("link[rel=icon]",page).href;
  settle();days();
  const same=mark&&rowOf(mark.dataset.id);
  if(stay)bottom();
  else{end=false;if(same)r.scrollTop+=same.getBoundingClientRect().top-y;}
  latest();
}
let line=Promise.resolve(),queued;
const pull=()=>queued||=line=line.then(()=>{queued=0;return draw();});
let es;
function listen(){
  es?.close();
  if(!pane()||document.hidden)return;
  es=new EventSource(pane().dataset.live);
  es.addEventListener("hello",e=>{if(e.data!==pane()?.dataset.gen)pull();});
  // A message being sent redraws the room when it is answered; redrawn before that, it would stand there twice.
  es.addEventListener("change",()=>{if(![...flying].some(a=>!a.done))pull();});
  es.addEventListener("gone",()=>es.close());
}
on("visibilitychange",listen);
// Coming back to the tab redraws the room as a moved room does, not the whole page: the box keeps its words and cursor.
if(pane())refresh=pull;
const ready=()=>{
  const r=$("#rows");
  latest();
  if(r)sized.observe(r);
  rail();offer();days();listen();writes();
};
on("swapped",ready);
let writing;
function writes(){
const key=document.body.dataset.key;
if(!key||writing)return;
writing=1;
let reply=null,acked="",ac=[],aci=0,told;
// -> "" when the console took it, else why not; told is what it said of a message it took.
async function send(path,body){
  try{
    const r=await fetch("/api/owner/"+path,{method:"POST",headers:{"Content-Type":"application/json","X-Fleet-Page":key,...win?.headers()},body:JSON.stringify(body)});
    const a=await r.json().catch(()=>({error:"the console answered "+r.status}));
    told=a.said;
    return a.error||"";
  }catch{return "no answer from the console";}
}
function say(why,fine){const s=$("#said");if(s){s.textContent=why||fine||"";s.className=why?"said bad":"said";}}
// The line above the box: whom and what it answers, and a way out (Esc too).
function setReply(row){
  const t=text(),seed=reply?"@"+reply.who+" ":"";
  if(seed&&t.value.startsWith(seed))t.value=t.value.slice(seed.length);
  reply=row&&{id:row.dataset.id,who:$(".meta b",row).textContent,text:$(".txt",row).textContent};
  if(reply&&!t.value.includes("@"+reply.who))t.value="@"+reply.who+" "+t.value;
  $(".replying")?.remove();
  if(!reply)return;
  const p=el("p","replying","Replying to "+reply.who+": "+reply.text.slice(0,80)+" "),x=el("button","","✕");
  x.type="button";x.title="Cancel (Esc)";x.onclick=()=>{setReply(null);t.focus();};
  p.append(x);t.form.before(p);
}
// The one react bar: the room's reactions and Reply, moved to whichever message is pointed at or tapped.
const bar=el("span","reacts");
on("pointerover",ev=>{
  const row=ev.target.closest?.("#rows article[data-id]");
  if(!row||!room()||bar.parentNode===row.firstChild)return;
  bar.replaceChildren(...(room().dataset.reacts+" Reply").trim().split(" ").map(e=>Object.assign(el("button","react",e),{type:"button",title:e==="Reply"?e+" to this message":"React "+e})));
  row.firstChild.append(bar);
});
bar.addEventListener("click",async ev=>{
  const e=ev.target.closest("button")?.textContent,row=bar.closest("article");
  if(e==="Reply"){setReply(row);text().focus();}
  else if(e){const why=await send("react",{room:room().dataset.room,id:row.dataset.id,emoji:e});say(why);if(!why)pull();}
});
// @ completion from the names on the page: exact tokens only, up to eight, arrows and Enter or Tab to pick.
function token(t){
  const m=/(^|\s)@([\w.-]*)$/.exec(t.value.slice(0,t.selectionStart));
  return m&&{frag:m[2].toLowerCase(),start:t.selectionStart-m[2].length,end:t.selectionStart};
}
function drawAc(t){
  const k=t&&token(t);
  ac=k?pane().dataset.names.split(" ").filter(n=>n&&n.toLowerCase().startsWith(k.frag)).slice(0,8):[];
  $(".ac")?.remove();
  if(!ac.length)return;
  aci=Math.min(aci,ac.length-1);
  const box=el("div","ac");
  box.append(...ac.map((n,i)=>Object.assign(el("div",i===aci?"on":"","@"+n),{onpointerdown:e=>{e.preventDefault();pick(t,i);}})));
  t.form.before(box);
}
function pick(t,i){
  const k=token(t);
  if(k)t.setRangeText(ac[i]+" ",k.start,k.end,"end");
  drawAc();
}
on("input",ev=>{if(ev.target===text()){aci=0;drawAc(text());}});
on("keydown",ev=>{
  const t=text(),k=ev.key,n=ac.length;
  if(ev.target!==t)return;
  const step={ArrowDown:1,ArrowUp:n-1}[k];
  if(n&&step){aci=(aci+step)% n;drawAc(t);}
  else if(n&&(k==="Enter"||k==="Tab"))pick(t,aci);
  else if(k==="Escape"){if(n)drawAc();else setReply(null);}
  else if(k==="Enter"&&!ev.shiftKey&&!ev.isComposing)t.form.requestSubmit();
  else return;
  ev.preventDefault();
});
on("submit",async ev=>{
  const f=ev.target,t=text(),words=t?.value.trim(),was=reply;
  if(t?.form!==f)return;
  ev.preventDefault();
  if(!words)return;
  const a=el("article","mine pending");
  a.append(el("div","meta","sending…"),el("div","txt",words));flying.add(a);$("#rows").append(a);bottom();
  t.value="";setReply(reply=null);drawAc();say("");
  const r=room()?.dataset.room,why=await(f.dataset.seat?send("dm",{seat:f.dataset.seat,text:words}):was?send("reply",{room:r,to:was.id,text:words}):send("chat",{room:r,text:words}));
  if(!why){
    // An approved window's plain question goes to the room's lead: say to whom, or that nobody was rung.
    if(win)say("",told);
    a.done=1;return pull();
  }
  flying.delete(a);a.remove();
  t.value=words+(t.value&&"\n"+t.value);reply=was;
  say("Not sent: "+why+". Your words are back in the box.");
  pull();
});
// The read mark moves only on the reader's own gesture, in a visible, focused room with rows past it: a load or a redraw
// never spends their unread. "Mark read" is that gesture with a name.
async function seen(ev){
  const r=room(),at=r?.dataset.unread&&r.dataset.room+"@"+r.dataset.unread;
  if(win||!at||!ev.isTrusted||document.hidden||!document.hasFocus()||at===acked)return;
  acked=at;
  if(await send("chat/read",{room:r.dataset.room}))acked="";
  else{delete r.dataset.unread;all(".room h2 .pill, [data-read]").forEach(e=>e.remove());}
}
for(const k of["pointerdown","keydown","wheel","touchmove"])on(k,seen,cap);
}
ready();
})();
