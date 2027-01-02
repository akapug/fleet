(()=>{
const D=document,$=(s,d=D)=>d.querySelector(s),all=(s,d=D)=>[...d.querySelectorAll(s)],el=(t,c,w="")=>Object.assign(D.createElement(t),{className:c,textContent:w});
const on=D.addEventListener.bind(D),cap={capture:1,passive:1},ds=e=>e?.dataset,cl=(e,s)=>e?.closest?.(s),topOf=e=>e.getBoundingClientRect().top,no=e=>e.preventDefault(),R="#rows",A="article[data-id]",RA=R+" "+A;
const pn=d=>$("[data-live]",d),rm=()=>$(".room[data-room]"),tx=()=>$("form.post textarea"),ro=id=>$(R+' [data-id="'+CSS.escape(id)+'"]');
const kp=(k,v)=>{try{return v===undefined?localStorage[k]:(localStorage[k]=v);}catch{}};
const L=location,lp=L.pathname,last="fleet.chat.room";
if(pn())kp(last,decodeURIComponent(lp.slice(6)));
else if($(".room>.notice.warn"))kp(last,"");
else if(!L.search&&$(".raildrag")?.offsetWidth){
  // His last room may be on another tab, so it is opened by its name; a room that is gone is forgotten above.
  const n=kp(last)||ds($(".items")).first;
  if(n&&!$(".notice.warn"))L.replace("/chat/"+encodeURIComponent(n));
}
if(L.hash=="#start")$("#start").open=1;
const show=a=>{while(a=cl(a.parentNode,"details"))a.open=1};
// A row stood on: opened out of any fold, centred and flashed — the one reveal a quote's tap and a named address share.
const reveal=a=>{show(a);a.scrollIntoView({block:"center"});const c=a.classList;c.add("flash");setTimeout(()=>c.remove("flash"),1500)};
const hit=()=>{const to=L.hash.slice(1)&&ro(L.hash.slice(1));if(!to)return false;reveal(to);return true};
addEventListener("hashchange",hit);
// The rows open at their newest; a message the address names stands where it is named (console_shared.js does the same for a shared room).
const bottom=()=>{const r=$(R);if(!r)return;r.scrollTop=r.scrollHeight;if(getComputedStyle(r).overflowY=="visible")r.lastElementChild?.scrollIntoView()};
hit()||(bottom(),$("#new:not(.room:has(.exchanges) *)")?.scrollIntoView());
const low=r=>r.scrollHeight-r.scrollTop-r.clientHeight<40;
let end,early,top=0;
// While he answers a sentence of it, the rows stand still: his next tap finds the words where he sees them,
// and Latest shows when there is more below.
const free=()=>!ds($("form[data-seat]"))?.quote&&!/^> /m.test(tx()?.value),follow=()=>end&&free();
const sized=new ResizeObserver(()=>{lt();if(follow())bottom();});
const lt=()=>{const r=$(R),b=$(".jump");if(b){b.hidden=end=low(r)||follow()&&r.scrollTop>=top;if(end)b.textContent="Latest";}top=r?.scrollTop;};
// Down because he asked: what grows before the browser says it scrolled does not leave him above the end.
const down=()=>{end=1;bottom();};
on("scroll",lt,cap);
on("click",async ev=>{
  const t=ev.target,row=cl(t,"article");
  if(t.matches(".jump"))down();
  // The older rows come above what he reads, which stays where it is (draw).
  else if(t.matches("[data-earlier]")){no(ev);history.replaceState(null,"",t.href);t.textContent="Loading…";early=t;pull();}
  else if(t.matches(".whole")){
    no(ev);
    if("cut" in ds(t)&&!await full([row]))return L.assign(t.href);
    flip(row,!row.matches(".open"));
  }else if(cl(t,".quote,[data-to],.meta>button")){
    // A count of replies goes on to the next one with each press; the reply's quote leads back.
    const id=ds(cl(t,"[data-to]"))?.to||ds(row)?.reply,r=all(R+' [data-reply="'+ds(row)?.id+'"]'),to=t.type?r[((t.n=-~t.n)-1)%r.length]:id&&ro(id);
    if(!row)no(ev);
    if(to)reveal(to);
  }
});
const like=(o,a,...ks)=>ks.forEach(k=>{if(k in ds(a))ds(o)[k]=ds(a)[k];else delete ds(o)[k];});
const flip=(a,o)=>{const c=a.classList;c.toggle("open",o);c.toggle("shut",!o);$(".whole",a).textContent=o?"Show less":"Show more";};
// The whole text of messages the page carries only the start of; false when one could not be had.
const full=async rows=>{
  const pg=await load("?full=1&last="+all(R+" article").length*2),by=new Map(pg?all(RA,pg).map(a=>[ds(a).id,a]):[]);
  return rows.map(a=>{const r=by.get(ds(a).id);if(r){$(".txt",a).replaceChildren(...$(".txt",r).childNodes);delete ds($(".whole",a)).cut;}return r;}).every(Boolean);
};
// A window with room for the third column shows long messages whole; one he shortened himself stays short.
const wide=async()=>{
  if(innerWidth<1500)return;
  const w=all(R+" .long:not(.open,.shut)"),c=w.filter(a=>$("[data-cut]",a));
  if(c.length)await full(c);
  w.forEach(a=>$("[data-cut]",a)||flip(a,1));
  if(follow())bottom();
};
const rl=()=>{
  const h=$("#chatrail"),g=$(".chat"),k="arc.rail.chat";
  if(!h)return;
  const put=n=>{kp(k,n);g.style.setProperty("--railw",n?Math.max(180,Math.min(g.clientWidth>>1,n))+"px":"");};
  put(+kp(k)||0);
  h.ondblclick=()=>put(0);
  h.onpointerdown=e=>{
    h.setPointerCapture(e.pointerId);
    const a=g.firstElementChild.clientWidth-e.clientX;
    h.onpointermove=v=>put(a+v.clientX);
    h.onpointerup=()=>h.onpointermove=null;
  };
};
// While a voice call is open the reads of its room and the stream name it (console_voice.js, nameCall).
const nm=(u,c=ds(D.body).callId)=>u&&c?u+(/\?/.test(u)?"&":"?")+"call="+c:u;
const wd=e=>e?.textContent;
const load=async url=>{try{return new DOMParser().parseFromString(await(await fetch(url,{headers:win?.headers()})).text(),"text/html");}catch{}};
const fl=new Set(),B="article:is([data-id],[data-t])",idOf=e=>ds(e)?.t||ds(e)?.id,fold=d=>ds(d).t||idOf($(B,d));
// The agent's newest words on the page.
const newest=()=>idOf(all(".exchanges>[data-t^=said]").pop());
let held;
// Words he marked in the agent's own turns, which a draw makes anew, or his finger on the page (console_hold.js): it waits
// until he lets go. Marks in a row are kept (draw).
const marks=()=>{const s=getSelection();return window.finger||!s.isCollapsed&&[s.anchorNode,s.focusNode].some(n=>cl(n?.nodeType==1?n:n?.parentNode,R+" .turn"));};
on("selectionchange",()=>{if(held&&!marks()){held=0;pull();}});
async function draw(){
  const was=win,page=early,arr=[...fl].filter(a=>a.done),pg=await load(nm(L.href.split("#")[0])),now=pn(),next=pg&&pn(pg),r=$(R);
  if(was!=win)return draw();
  // A press during load queued its own draw, even on a retry at the same URL.
  if(page!=early)return;
  if(!now||off(pg)||!next){if(early)early.textContent="Earlier messages";early=0;return;}
  if(marks()){held=1;return;}
  if(!$("form.post",next)!==!tx()||!fl.size&&renew(pg))return L.reload();
  arr.forEach(a=>fl.delete(a));
  lt();
  const stay=!early&&follow()&&!$(".reacts:hover"),edge=topOf(r),views=all(B,r).filter(a=>!cl(a,"details:not([open])")&&a.getBoundingClientRect().bottom>edge&&topOf(a)<edge+r.clientHeight),seen=new Map(views.map(a=>[idOf(a),[a,topOf(a)]]));
  const said=newest(),folds=new Map(all("details",r).map(d=>[fold(d),d.open])),long=new Set(all("[data-t].open",r).map(idOf));
  // Moving a row drops the words he has marked in it, and with them the Quote button.
  const m=getSelection(),sel=!m.isCollapsed&&[m.anchorNode,m.anchorOffset,m.focusNode,m.focusOffset];
  const old=new Map(all(A,r).map(a=>[ds(a).id,a])),news=$("#new"),after=ds(news?.nextElementSibling)?.id;
  r.replaceChildren(...$(R,pg).children,...fl);
  for(const a of all(A,r)){
    const o=old.get(ds(a).id);
    if(o)like(o,a,"tone","same");
    if(o&&$(".rx",o)?.innerHTML===$(".rx",a)?.innerHTML&&[".meta>button",o.matches(".open")?"b":".txt"].every(s=>wd($(s,o))===wd($(s,a))))a.replaceWith(o);
  }
  for(const d of all("details",r))d.open=folds.get(fold(d))??d.open;
  for(const a of all("[data-t].long",r))if(long.has(idOf(a)))flip(a,1);
  if(after&&!$("#new"))ro(after)?.before(news);
  $("h2",now).replaceWith($("h2",next));
  $(".items").replaceChildren(...$(".items",pg).childNodes);
  // Drawn anew only when who is quiet changed, so that a press's answer stays while others talk.
  const q=$(".mute"),n=$(".mute",pg);if(q&&n&&ds(q).q!=ds(n).q){q.replaceChildren(...n.childNodes);ds(q).q=ds(n).q;}
  const side=$(".side",pg);if(side){$(".side")?.remove();$(".chat").append(side);}
  like(now,next,"gen","unread","live");
  const i="link[rel=icon]";D.title=pg.title;$(i).href=$(i,pg).href;
  settle();
  if(sel&&sel[0].isConnected&&sel[2].isConnected)m.setBaseAndExtent(...sel);
  const kept=stay?[]:all(B,r).filter(a=>seen.has(idOf(a))),same=kept[0];
  if(stay)bottom();
  else{
    end=0;
    // What he reads stays as he reads it, also once it is an earlier remark: open, and whole.
    for(const a of kept){
      const [o]=seen.get(idOf(a)),words=$(".txt",o);
      show(a);
      if(!a.matches(".turn"))continue;
      const t=$(".txt",a);
      if(wd(words)?.startsWith(wd(t)))t.replaceWith(words);
      if(a.matches(".long")&&!o.matches(".long:not(.open)"))flip(a,1);
    }
    if(same)r.scrollTop+=topOf(same)-seen.get(idOf(same))[1];
  }
  lt();wide();
  if(!end&&said&&newest()!=said)$(".jump").textContent="New answer";
  early=0;boxed();
  // A room that was not there yet when the page opened is there now.
  es?.readyState>1&&ls();
  D.dispatchEvent(new CustomEvent("fleet:chat-drawn",{detail:pg}));
}
let line=Promise.resolve(),qd;
// A draw that failed stops none after it.
const go=()=>(qd=0,draw()),pull=()=>qd||=line=line.then(go,go);
let es;
const ls=()=>{
  es?.close();
  const u=nm(ds(pn()||D.body).live);
  // In a call with an agent the answer is spoken with the screen dark too (console_voice.js).
  if(!u||D.hidden&&!ds(D.body).call)return;
  es=win?win.follow(u):new EventSource(u);
  const ev=(k,f)=>es.addEventListener(k,f);
  ev("hello",e=>{if(e.data!==ds(pn())?.gen)pull();});
  ev("change",()=>{if([...fl].every(a=>a.done))pull();});
  ev("gone",()=>es.close());
};
on("visibilitychange",ls);on("fleet:call",ls);
if(pn())refresh=pull;
const voice=()=>$(".room[data-voice]")&&import("/console_voice.js");
// Taps on an agent's words, and pictures: in the rows, or waiting in the box.
const boxed=()=>{if($("form[data-seat],[data-pic]")||kp("fleet.pics."+lp)||/\[image /.test(tx()?.value))import("/console_box.js");};
const rd=()=>{const r=$(R);lt();if(r)sized.observe(r);rl();ls();wr();voice();wide();boxed();};
on("swapped",rd);
const MINE="form.post,"+["create-dm","create-room","create-meld"].map(a=>"[data-"+a+"]").join(",");
let wrOn;
const wr=()=>{
if(!ds(D.body).key||wrOn)return;
wrOn=1;
// His words stand before the module comes, and stand as he types: a restored draft is read back FIRST, so the save
// below writes the words and not an empty box over them. The module saves them when it has them, and this saves them
// when it never does, so a reload (or a Send with no half to catch it) brings them back.
if(tx())tx().value||=kp("fleet.draft."+lp)||"";
// Once the module is there it saves: words sent and not answered yet stand beside the box in the draft, never under it.
const keepNow=()=>tx()&&(window.fleetChatWrite?.keep?.(),window.fleetChatWrite?.keep||kp("fleet.draft."+lp,tx().value));
on("input",keepNow);
window.fleetChatWrite={D,$,all,el,on,cap,ds,cl,no,R,A,RA,pn,rm,tx,kp,L,lp,wd,fl,down,pull};
// One that does not arrive leaves his presses held and says so: Send with no half to send it would reload the page.
import("/console_write.js").catch(()=>{const s=$("#said");if(s)s.textContent="The writing half did not arrive. Reload the page.";});
};
// A press on one of his forms before the module has it: Enter would drop a line into his words and Send would submit
// the page anew, which reloads it and takes them. Held till the module has the form, and only where it was asked for:
// where nobody can write there is none coming, and his press is as it was. WHICH form is kept, so the module makes
// that press good and no other (console_write.js); an empty box is his and is not held.
const mine=ev=>{const f=cl(ev.target,MINE);return f&&!window.fleetChatWrite?.done&&f===tx()?.form&&!tx().value.trim()?null:f;};
on("submit",ev=>{if(!wrOn)return;const f=mine(ev);if(f){no(ev);window.fleetChatWrite.held=f;}});
on("keydown",ev=>{
if(ev.key!="Enter"||ev.shiftKey||ev.isComposing||ev.target!=tx())return;
if(!wrOn||window.fleetChatWrite?.done)return;
no(ev);window.fleetChatWrite.held=tx().form;
});
rd();
})();
