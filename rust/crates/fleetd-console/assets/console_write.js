const {D,$,all,el,on,cap,ds,cl,no,R,A,RA,pn,rm,tx,kp,L,lp,wd,fl,down,pull}=window.fleetChatWrite;
const key=ds(D.body).key;
// Only a restored draft (undefined) can inherit its saved reply target. Cancel sets rp to null.
let rp,ak="",ac=[],aci=0,told,ans;
// Unanswered words keep their key for one hour. The next press after that gets its own key.
const dk="fleet.draft."+lp,uk="fleet.once."+lp,LOST="no answer from the console";
if(tx())tx().value||=kp(dk)||"";
const keep=()=>tx()&&kp(dk,[...[...fl].filter(a=>!a.done).map(a=>ds(a).words),tx().value].filter(Boolean).join("\n"));
for(const k of["visibilitychange","pagehide"])addEventListener(k,keep,true);
const send=async(path,body)=>{
try{
  const r=await fetch("/api/owner/"+path,{method:"POST",headers:{"Content-Type":"application/json","X-Fleet-Page":key,...win?.headers()},body:JSON.stringify(body)});
  const a=await r.json();
  told=a.note?a.said+" "+a.note:a.said;ans=a;return a.code=="unknown"?LOST:a.error||"";
}catch{return LOST;}
};
const say=(why,fine)=>{const s=$("#said");if(s){s.textContent=why||fine||"";s.className=why?"said bad":"said";}};
const sr=row=>{
const t=tx(),seed=rp?"@"+rp.who+" ":"";
if(seed&&t.value.startsWith(seed))t.value=t.value.slice(seed.length);
rp=row&&{id:ds(row).id,who:wd($(".meta b",row)),text:wd($(".txt",row))};
const n=ds(pn());
// Not a name he may not call: the answer to an agent he cannot ask stands under its message and wakes it not.
if(rp&&!t.value.includes("@"+rp.who)&&(!n.only||n.names.split(" ").includes(rp.who)))t.value="@"+rp.who+" "+t.value;
$(".replying")?.remove();
if(!rp)return;
const p=el("p","replying","Replying to "+rp.who+": "+rp.text.slice(0,80)+" "),x=el("button","","✕");
x.title="Cancel (Esc)";x.onclick=()=>{sr(null);t.focus();};
p.append(x);t.form.before(p);
};
// The one react bar: the room's reactions and Reply, moved to whichever message is pointed at or tapped.
const bar=el("span","reacts"),rx=async(row,e)=>{const w=await send("react",{room:ds(rm()).room,id:ds(row).id,emoji:e});say(w);if(!w)pull();};
const sb=row=>{
const r=ds(rm());
if(!row||!r||bar.parentNode==row.firstChild)return;
const xs=(r.reacts+(r.dm?"":" Reply")).split(" ").filter(e=>e);
if(!xs.length)return;
bar.replaceChildren(...xs.map(e=>Object.assign(el("button","react",e),{title:e=="Reply"?e+" to this message":"React "+e})));
row.firstChild.append(bar);
};
// Never by a finger: the bar would come under it, and the tap would press a reaction.
on("pointerover",ev=>ev.pointerType=="mouse"&&sb(cl(ev.target,RA)));
on("click",ev=>{
const t=ev.target,p=cl(t,".rx-pill");
if(p){const r=cl(p,A);if(r&&rm())rx(r,ds(p).emoji);return;}
if(!cl(t,"button")&&cl(t,".meta"))sb(cl(t,RA));
});
// Taking a message back is the row's own press, sent as his: the room's rules say whether it is his to take back.
on("click",async ev=>{
const b=cl(ev.target,"[data-take-back]");
if(!b||!ev.isTrusted)return;
no(ev);
const row=cl(b,A),r=rm();
if(!row||!r)return;
const w=await send("chat/take-back",{room:ds(r).room,id:ds(row).id});
say(w);if(!w)pull();
});
bar.onclick=ev=>{
const e=wd(cl(ev.target,"button")),row=cl(bar,"article");
if(e=="Reply"){sr(row);tx().focus();}
else if(e)rx(row,e);
};
const tok=t=>{
const s=t.selectionStart,m=/(^|\s)@([\w.-]*)$/.exec(t.value.slice(0,s));
return m&&{frag:m[2].toLowerCase(),start:s-m[2].length,end:s};
};
function drawAc(t){
const k=t&&tok(t);
ac=k?ds(pn()).names.split(" ").filter(n=>n&&n.toLowerCase().startsWith(k.frag)).slice(0,8):[];
$(".ac")?.remove();
if(!ac.length)return;
aci=Math.min(aci,ac.length-1);
const box=el("div","ac");
box.append(...ac.map((n,i)=>Object.assign(el("div",i==aci?"on":"","@"+n),{onpointerdown:e=>{no(e);pk(t,i);}})));
t.form.before(box);
}
const pk=(t,i)=>{const k=tok(t);if(k)t.setRangeText(ac[i]+" ",k.start,k.end,"end");drawAc();};
on("input",ev=>{if(ev.target==tx()){aci=0;drawAc(tx());}});
// Words he quotes from a room's message (console_box.js) also reply to it.
on("fleet:quote",ev=>{if(ev.detail&&rm()&&!ds(rm()).dm)sr(ev.detail);});
on("keydown",ev=>{
const t=tx(),k=ev.key,n=ac.length;
if(ev.target!=t)return;
const step={ArrowDown:1,ArrowUp:n-1}[k];
if(n&&step){aci=(aci+step)%n;drawAc(t);}
else if(n&&(k=="Enter"||k=="Tab"))pk(t,aci);
else if(k=="Escape"){if(n)drawAc();else sr(null);}
else if(k=="Enter"&&!ev.shiftKey&&!ev.isComposing)t.form.requestSubmit();
else return;
no(ev);
});
on("submit",async ev=>{
const f=ev.target,m=ds(f),p=m.createRoom||m.createMeld||m.createDm;
if(p){
  no(ev);
  const x=new FormData(f),e=await send(p,p[0]=="m"?{seats:x.getAll("seat"),topic:x.get("topic")}:Object.fromEntries(x));
  if(e)return $(".said",f).textContent=e;
  if(ans.note)sessionStorage.said=told;
  location="/chat/"+ans.room;
  return
}
const t=tx(),words=t?.value.trim(),was=rp;
if(t?.form!=f)return;
no(ev);
if(!words)return;
const a=el("article","mine pending");
a.append(el("div","meta","sending…"),el("div","txt",words.replace(/\[image [^\]]*\/chat-images\/[^\]]*\]/g,"[picture]")));ds(a).words=words;fl.add(a);$(R).append(a);down();
let u;
try{u=JSON.parse(kp(uk))}catch{}
const same=u?.[0]===words&&(was===undefined||was?.id==u[1]),once=sendKey(same?u[2]:null),to=same?u[1]:was?.id;
const mine=JSON.stringify([words,to,once]),{seat}=m;
kp(uk,mine);t.value="";keep();sr(rp=null);drawAc();say("");
const why=await send(seat?"dm":to?"reply":"chat",{room:ds(rm())?.room,seat,to,text:words,once});
if(!why){if(kp(uk)==mine)kp(uk,"");a.done=1;keep();if(win||ans?.context||ans?.note)say("",told);return pull();}
fl.delete(a);a.remove();t.value=words+(t.value&&"\n"+t.value);rp=was;keep();D.dispatchEvent(new Event("fleet:back"));
say(why==LOST?"No answer. Check the room before sending again.":"Not sent: "+why);pull();
});
const seen=async ev=>{
const d=ds(rm()),at=d?.unread&&d.room+"@"+d.unread;
if(win||!at||!ev.isTrusted||D.hidden||!D.hasFocus()||at===ak)return;
ak=at;
if(await send("chat/read",{room:d.room,rows:+d.unread}))ak="";
else{delete d.unread;all(".room h2 .pill, [data-read]").forEach(e=>e.remove());}
};
for(const k of["click","keydown","wheel","touchmove"])on(k,seen,cap);
// task/357: one press for the tab he has open — the whole tab as seen up to the drawing of this page, then the list
// draws again so the counts are gone without a reload. A word that comes after the drawing stays new.
on("click",async ev=>{
const b=cl(ev.target,"[data-markall]");
if(!b||!ev.isTrusted)return;
no(ev);
const why=await send("chat/read",{tab:ds(b).tab,drawn:+ds(b).drawn});
if(why)return say("Not marked as seen: "+why);
b.remove();
$(R)?await pull():L.reload();
});
// What the page before this one was told of the message that opened this room.
if(sessionStorage.said){say("",sessionStorage.said);delete sessionStorage.said;}
// The form is the module's now: the page's guard lets a press go to the send above, never to a reload. A press the guard
// held while the module was on its way is made good here, once — the guard kept WHICH form he pressed, so this is that
// form and no other, and the room's box sends what he had in it.
window.fleetChatWrite.keep=keep;window.fleetChatWrite.done=1;
if(window.fleetChatWrite.held){const f=window.fleetChatWrite.held;window.fleetChatWrite.held=null;f.requestSubmit();}
