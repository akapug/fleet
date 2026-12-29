// The Voice page's one button to talk, calls from the phone's own calling app behind it, and how the line stands. Asked for by
// console_voice.js on the voice's own lane. Asked again at each press and when the page comes back into view; while it is in
// view, also every 3 s as long as a call is up or one was just asked for, and on no other timer.
const D=document,el=(t,w="",c="")=>Object.assign(D.createElement(t),{textContent:w,className:c});
const when=s=>new Date(s*1000).toLocaleString([],{dateStyle:"medium",timeStyle:"short"});
const long=s=>s<60?s+" s":Math.round(s/60)+" min";
let asked=0,busy=false,up=0,ending=0,waitTo=0,timer,shown,drawn="",clock,ticker,lined;
async function ask(action,key=D.body.dataset.key){
  const r=await fetch("/api/window/"+action,{method:"POST",mode:"same-origin",redirect:"error",
    headers:{"Content-Type":"application/json","X-Fleet-Page":key||""},body:"{}"});
  if(!r.ok)throw Error(r.status===403&&action==="call-on"?"Press this on the phone that will call.":"That did not work. Reload the page and try again.");
  return r.json();
}
function box(){
  const form=D.querySelector("form.post[data-write='dm']");if(!form)return null;
  let b=D.getElementById("calls");if(!b){b=el("section","","vcalls");b.id="calls";b.setAttribute("aria-label","Calls from this phone");form.after(b)}
  return b;
}
const link=(word,href,c="")=>Object.assign(el("a",word,c),{href});
// The calling app's set-up, folded behind the phone way before calls are on, and inside "About calls" after.
function steps(){
  const get=Object.assign(link("Get the calling app baresip","https://github.com/juha-h/baresip-studio/releases"),{target:"_blank",rel:"noopener"}),one=el("li");one.append(get);
  const list=el("ol");list.append(one,el("li","Say yes to its three questions: microphone, nearby devices, notifications."),el("li","Tap the empty grey bar at the top, type me@fleet, tap the green plus."));
  return [el("p","First time on this phone:"),list,el("p","No account is made; it is only a name inside the app. From then on Call opens it by itself.")];
}
const fold=(word,c,...kids)=>{const d=el("details","",c);d.append(el("summary",word),...kids);return d};
// Talking in this page is the composer's microphone, which console_voice.css hides where this box stands.
function talk(word,c){const b=el("button",word,c);b.type="button";b.onclick=()=>D.querySelector(".vmic")?.click();return b}
function press(word,action){
  const b=el("button",word);b.type="button";
  b.onclick=async()=>{const was=[...b.childNodes];b.disabled=true;if(action==="call-end"){ending=up;b.textContent="Ending ..."}
    if(!await draw(action)){ending=0;b.disabled=false;b.replaceChildren(...was)}};
  return b;
}
// How long the call has run, in the one text node of its button.
const ran=from=>{const s=Math.max(0,Math.floor(Date.now()/1000-from));return Math.floor(s/60)+":"+String(s%60).padStart(2,"0")};
function tick(){if(clock)clock.data=" "+ran(up)}
// The next look at the line: only in view, with a call up or within a minute of Call. The clock runs while one is up.
function again(){
  clearTimeout(timer);if(!D.hidden&&(up||Date.now()<waitTo))timer=setTimeout(draw,3000);
  if(D.hidden||!up){clearInterval(ticker);ticker=0}else ticker||=setInterval(tick,1000);
}
// One main button to talk: End call while a call is up, else the phone call where one can be made from here, else the
// microphone in this page. The other way, where there is one, is a small line under it; the rest is folded away.
function paint(b,s){
  // The same answer redraws nothing, so what he has open stays open.
  const since=s.up_since||0,key=JSON.stringify([s,since===ending]);if(b===shown&&key===drawn)return;
  shown=b;drawn=key;
  b.replaceChildren();
  // The address becomes a link only when it holds nothing but an address, so it can carry nothing into the intent: form.
  const ok=/^sip:[\w.@:;=-]+$/.test(s.address),android=/Android/.test(navigator.userAgent),on=s.state==="on";
  const other=s.state==="other"&&el("p","Calls are on for another device of yours: "+s.device+".","vsmall");
  const way="or call from this phone's calling app";
  if(since){const end=press(since===ending?"Ending ...":"End call","call-end");end.className="button vnow vend";end.disabled=since===ending;clock=null;
    if(since!==ending){clock=D.createTextNode("");end.append(clock);tick()}
    b.append(end);if(other)b.append(other)}
  else if(on&&ok&&android&&!s.down){const now=link("Call","intent:"+s.address.slice(4)+"#Intent;scheme=sip;action=android.intent.action.CALL;end","button vnow");now.onclick=()=>{waitTo=Date.now()+60000;again()};b.append(now,talk("or talk in this page","vway"))}
  else{
    b.append(talk("Talk","button vnow"));
    if(other)b.append(other);
    if(s.state==="off"&&s.phone)b.append(fold(way,"vphone",press("Let this phone call me here","call-on"),...android?steps():[]));
    if(on&&s.down)b.append(el("p","The phone line is down: no call can come in now.","vsmall"));
    else if(on&&ok&&!android)b.append(link(way,s.address,"vway"));
  }
  if(!on)return;
  const a=el("code",s.address),line=el("p",android?"The address: ":"Type this into the calling app: ",android?"vsmall":"");line.append(a);
  const copy=el("button","Copy");copy.type="button";
  copy.onclick=()=>navigator.clipboard?.writeText(s.address).then(()=>{copy.textContent="Copied"},()=>getSelection().selectAllChildren(a));
  line.append(" ",copy);
  const about=fold("About calls","vabout",el("p","Calls from this phone: on until "+(s.until?when(s.until):"you sign out")+"."));
  if(s.down)about.append(el("p","No call can come in now: this machine is not on the tailnet."));
  about.append(el("p","The voice on this page hears the call. It ends with "+(since?"End call here, or the red button in the calling app.":"the red button.")),line);
  if(since)about.append(el("p","A call is up since "+when(since)+"."));
  else if(s.last)about.append(el("p","Last call: "+when(s.last.at)+", "+long(s.last.seconds)+"."));
  if(android)about.append(...steps());
  about.append(press("Off","call-off"));
  b.append(about);
}
// What the server said last, kept on this device, is drawn before it answers again; never a call that was up.
const KEEP="fleet.calls";
const keep=s=>{try{localStorage.setItem(KEEP,JSON.stringify(s.up_since?{...s,up_since:null}:s))}catch{}};
const kept=()=>{try{return JSON.parse(localStorage.getItem(KEEP))}catch{return null}};
export async function draw(action="call"){
  const b=box();if(!b||busy&&action==="call")return true;
  // A new box: what was last said, or after a second without any answer the page's own microphone. While a call is up
  // (the server drew its line at the top) neither, as both would offer a second talk.
  let slow;
  if(b!==shown&&!up&&!D.querySelector(".oncall")){const was=kept();if(was)paint(b,was);else slow=setTimeout(()=>{if(b!==shown)paint(b,{})},1000)}
  const n=++asked;busy=true;let s;
  try{s=await ask(action)}catch(e){clearTimeout(slow);if(n===asked){busy=false;if(b!==shown)paint(b,{});if(action!=="call")b.append(el("p",e.message));again()}return false}
  clearTimeout(slow);
  // A press asked after this one: its answer is the newer.
  if(n!==asked)return true;
  busy=false;up=s.up_since||0;if(up)waitTo=0;
  again();keep(s);paint(b,s);
  return true;
}
// The line at the top of any page while a call is up, drawn by the server (add_call_line): its time runs here, and every
// 3 s in view it asks whether the call is still up.
export function line(){
  clearInterval(lined);const p=D.querySelector(".oncall");if(!p)return;
  const end=p.querySelector("button"),key=p.dataset.key;let n=0;
  end.onclick=()=>{end.disabled=true;end.textContent="Ending ...";ask("call-end",key).catch(()=>{end.disabled=false;end.textContent="End call"})};
  const step=async()=>{
    if(!p.isConnected)return clearInterval(lined);
    if(D.hidden)return;
    p.querySelector("b").textContent=ran(p.dataset.since);
    if(++n%3)return;
    try{const s=await ask("call",key);if(s.up_since)p.dataset.since=s.up_since;else{p.remove();clearInterval(lined)}}catch{}
  };
  step();lined=setInterval(step,1000);
}
// Only where the box of the Voice page was asked for; a page with the line alone gets none.
D.addEventListener("visibilitychange",()=>{if(D.hidden){clearTimeout(timer);clearInterval(ticker);ticker=0}else if(asked){tick();draw()}});
