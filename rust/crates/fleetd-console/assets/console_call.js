// Calls to the voice from the phone's own calling app: the press on the Voice page, and how the line stands. Asked for by
// console_voice.js on the voice's own lane. Asked again at each press and when the page comes back into view, never on a timer.
const D=document,el=(t,w="",c="")=>Object.assign(D.createElement(t),{textContent:w,className:c});
const when=s=>new Date(s*1000).toLocaleString([],{dateStyle:"medium",timeStyle:"short"});
const long=s=>s<60?s+" s":Math.round(s/60)+" min";
let busy=false;
async function ask(action){
  const r=await fetch("/api/window/"+action,{method:"POST",mode:"same-origin",redirect:"error",
    headers:{"Content-Type":"application/json","X-Fleet-Page":D.body.dataset.key||""},body:"{}"});
  if(!r.ok)throw Error(r.status===403&&action==="call-on"?"Press this on the phone that will call.":"That did not work. Reload the page and try again.");
  return r.json();
}
function box(){
  const form=D.querySelector("form.post[data-write='dm']");if(!form)return null;
  let b=D.getElementById("calls");if(!b){b=el("section","","vcalls");b.id="calls";b.setAttribute("aria-label","Calls from this phone");form.after(b)}
  return b;
}
function press(word,action){const b=el("button",word);b.type="button";b.onclick=()=>draw(action);return b}
export async function draw(action="call"){
  const b=box();if(!b||busy)return;
  busy=true;let s;
  try{s=await ask(action)}catch(e){if(action!=="call"){b.append(el("p",e.message))}return}finally{busy=false}
  b.replaceChildren();
  if(s.state==="off"&&s.phone)b.append(press("Let this phone call me here","call-on"));
  if(s.state==="other")b.append(el("p","Calls are on for another device of yours: "+s.device+"."));
  if(s.state!=="on")return;
  b.append(el("p","Calls from this phone: on until "+(s.until?when(s.until):"you sign out")+"."));
  if(s.down)b.append(el("p","No call can come in now: this machine is not on the tailnet."));
  const a=el("code",s.address),line=el("p","Type this into the calling app: ");line.append(a);
  const copy=el("button","Copy");copy.type="button";
  copy.onclick=()=>navigator.clipboard?.writeText(s.address).then(()=>{copy.textContent="Copied"},()=>getSelection().selectAllChildren(a));
  line.append(" ",copy);b.append(line);
  if(s.up_since)b.append(el("p","A call is up since "+when(s.up_since)+"."));
  else if(s.last)b.append(el("p","Last call: "+when(s.last.at)+", "+long(s.last.seconds)+"."));
  b.append(press("Off","call-off"));
}
D.addEventListener("visibilitychange",()=>{if(!D.hidden)draw()});
