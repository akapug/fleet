// The Voice page's one button to talk, calls from the phone's own calling app behind it, and Call in an agent's own chat. Asked for by console_voice.js on the
// voice's own lane. Asked again at each press and when the page comes back into view; while it is in view, also every 3 s as
// long as a call is up or one was just asked for, and on no other timer. Calls are set up in Settings (console_places.js).
const D=document;
export const runs=os=>os.test(navigator.userAgent),android=()=>runs(/Android/);
export const el=(t,w="",c="")=>Object.assign(D.createElement(t),{textContent:w,className:c});
export const link=(word,href,c="")=>Object.assign(el("a",word,c),{href});
// The key pair this browser set our own calling app up with (console_places.js): the app dials by itself, and comes back,
// only for a call signed by it. The private half cannot be read out and stays in this browser; https pages alone can make one.
const idb=(mode,act)=>new Promise((done,fail)=>{
  const o=indexedDB.open("fleet-call",1);o.onupgradeneeded=()=>o.result.createObjectStore("k");o.onerror=()=>fail(o.error);
  o.onsuccess=()=>{try{const t=o.result.transaction("k",mode),r=act(t.objectStore("k"));t.oncomplete=()=>{o.result.close();done(r.result)};t.onabort=()=>{o.result.close();fail(t.error)}}catch(e){o.result.close();fail(e)}};
});
export const held=async()=>{try{return await idb("readonly",s=>s.get("private"))||null}catch{return null}};
export const forget=()=>idb("readwrite",s=>s.clear());
const b64=b=>btoa(String.fromCharCode(...new Uint8Array(b))).replace(/\+/g,"-").replace(/\//g,"_").replace(/=+$/,"");
// -> the public half for the set-up link, once both are kept. Pressed again it is the same pair, which changes nothing in an
// app that is set up already.
export async function make(){
  const had=await idb("readonly",s=>s.get("public"));if(had&&await held())return had;
  const pair=await crypto.subtle.generateKey({name:"ECDSA",namedCurve:"P-256"},false,["sign"]),own=b64(await crypto.subtle.exportKey("spki",pair.publicKey));
  await idb("readwrite",s=>{s.put(own,"public");return s.put(pair.privateKey,"private")});
  return own;
}
// Whether the set-up is asked for and no call has come in since: nothing tells this page that the app took it. `s` is what the
// server says, `now` true at the press.
export const unsure=(s,now)=>{try{const k="fleet.calls.asked",l=localStorage,last=s.last?.at||0;
  if(now)l[k]=last;else if(s.up_since||last>+l[k])l.removeItem(k);return k in l}catch{return false}};
// One call's proof, "T.SIGNATURE": for this address, good once.
export const proof=async(k,address,t=Date.now())=>t+"."+b64(await crypto.subtle.sign({name:"ECDSA",hash:"SHA-256"},k,new TextEncoder().encode("fleet-call|"+address+"|"+t)));
// The address becomes a link only when it holds nothing but an address, so it can carry nothing into the intent: form.
// `whom`: the agent the call is for, told to the console beside it, so that the link says nothing of it; else the voice.
export function dial(s,word,c,k,whom=""){
  if(!(s.state==="on"&&!s.down&&/^sip:[\w.@:;=-]+$/.test(s.address)))return null;
  const to=android()?"intent:"+s.address.slice(4)+"#Intent;scheme=sip;action=android.intent.action.CALL;"+(k?"package=net.fleet.call;":""):"";
  const a=link(word,to?to+"end":s.address,c);
  // The console hears whom the call is for before the call can come in; a line that hangs holds the call up for a second.
  // The press signs with the key as it is then (another tab may have set up anew or reset), then follows the link itself.
  // The link alone carries no proof: our app then waits for a tap. After a reset the link names no app.
  a.addEventListener("click",async e=>{
    e.preventDefault();
    const told=Promise.race([ask("call-for",D.body.dataset.key,{seat:whom}).catch(e=>e.no),new Promise(late=>setTimeout(late,1000))]);
    let go=a.href;
    if(k&&to){
      const now=await held();let signed="";
      try{if(now)signed="S.net.fleet.call.proof="+await proof(now,s.address)+";"}catch{}
      go=(now?to:to.replace("package=net.fleet.call;",""))+signed+"end";
    }
    // Dialled all the same, his words for that agent would go to the voice.
    if(await told===true&&whom)return a.textContent="No call can go to "+whom+" now.";
    location.href=go;
  });
  return a;
}
let to="",signer=null,asked=0,busy=false,up=0,ending=0,waitTo=0,timer,shown,drawn="",clock,ticker,lined;
export async function ask(action,key=D.body.dataset.key,say={}){
  let r;
  try{
    r=await fetch("/api/window/"+action,{method:"POST",mode:"same-origin",redirect:"error",keepalive:true,
      headers:{"Content-Type":"application/json","X-Fleet-Page":key||""},body:JSON.stringify(say)});
  }catch{
    throw Error("No answer from fleet. Check your connection, then try again.");
  }
  if(!r.ok)throw Object.assign(Error(r.status===403&&action==="call-on"?"Press this on the phone that will call.":"That did not work. Reload the page and try again."),{no:r.status===403});
  return r.json().catch(()=>{throw Error("No answer from fleet. Check your connection, then try again.")});
}
function box(){
  const form=D.querySelector("form.post[data-write='dm']");if(!form)return null;
  let b=D.getElementById("calls");if(!b){b=el("section","",to?"vto":"vcalls");b.id="calls";b.setAttribute("aria-label","Calls from this phone");form.after(b)}
  return b;
}
// Talking in this page is the composer's microphone, which console_voice.css hides where this box stands.
function talk(word,c){const b=el("button",word,c);b.type="button";b.onclick=()=>D.querySelector(".vmic")?.click();return b}
// How long the call has run, in the one text node of its button.
const ran=from=>{const s=Math.max(0,Math.floor(Date.now()/1000-from));return Math.floor(s/60)+":"+String(s%60).padStart(2,"0")};
function tick(){if(clock)clock.data=" "+ran(up)}
// The next look at the line: only in view, with a call up or within a minute of Call. The clock runs while one is up.
function again(){
  clearTimeout(timer);if(!D.hidden&&(up||Date.now()<waitTo))timer=setTimeout(draw,3000);
  if(D.hidden||!up){clearInterval(ticker);ticker=0}else ticker||=setInterval(tick,1000);
}
// One main button to talk: End call while a call is up, else the phone call where one can be made from here, else the
// microphone in this page. Under it one small line: the other way to talk, or the way to where calls are set up.
function paint(b,s){
  // The same answer redraws nothing.
  const since=s.up_since||0,open=!!signer&&unsure(s),key=JSON.stringify([s,since===ending,!!signer,open,to]);if(b===shown&&key===drawn)return;
  shown=b;drawn=key;clock=null;
  const settings=word=>link(word,"/settings?back="+location.pathname+"#calls","vway");
  if(since){
    if(to&&D.querySelector(".oncall"))return b.replaceChildren();
    const end=el("button",since===ending?"Ending ...":"End call",to?"vway":"vnow vend");end.type="button";end.disabled=since===ending;
    end.onclick=async()=>{const was=[...end.childNodes];end.disabled=true;ending=up;end.textContent="Ending ...";
      if(!await draw("call-end")){ending=0;end.disabled=false;end.replaceChildren(...was)}};
    if(since!==ending){clock=D.createTextNode("");end.append(clock);tick()}
    return b.replaceChildren(end);
  }
  if(to){
    const call=dial(s,"Call "+to,"vway",signer,to);if(!call)return b.replaceChildren();
    call.onclick=()=>{waitTo=Date.now()+60000;again()};return b.replaceChildren(call);
  }
  const main=android(),call=dial(s,main?"Call":"or call from this phone's calling app",main?"vnow":"vway",signer);
  if(call&&main){call.onclick=()=>{waitTo=Date.now()+60000;again()};return b.replaceChildren(call,talk("or talk in this page","vway"),...open?[settings("No call yet? See the set-up")]:[])}
  b.replaceChildren(talk("Talk","vnow"));
  if(call)b.append(call);
  else if(s.down)b.append(settings("No call can come in now. See why"));
  else if(s.missing||s.phone||s.state==="other"&&runs(/Android|iPhone/))b.append(settings("Set up calls"));
}
// What the server said last, kept on this device, is drawn before it answers again; never a call that was up.
const KEEP="fleet.calls";
const keep=s=>{try{localStorage.setItem(KEEP,JSON.stringify(s.up_since?{...s,up_since:null}:s))}catch{}};
const kept=()=>{try{return JSON.parse(localStorage.getItem(KEEP))}catch{return null}};
// In an agent's own chat (`whom`) the box is one line, Call and its name, and stands only where a call can be made.
export async function draw(action="call",whom=to){
  to=whom;
  const b=box();if(!b||busy&&action==="call")return true;
  // Read at each look: a set-up or a reset made in another tab shows by itself.
  signer=await held();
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
