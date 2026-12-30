// "This device" on the Settings page (crate::places): the lines only this browser can answer. The server draws each line; its
// words stand here. Messages are console_push.js's. Read again whenever the page is drawn again, so coming back is enough.
import{android,ask,dial,el,forget,held,link,make,runs,unsure}from"/console_call.js";
const D=document,at=id=>D.getElementById(id);
const say=(id,state,...body)=>{const d=at(id);d.querySelector("summary span").textContent=state;d.lastElementChild.replaceChildren(...body)};
const button=(word,act,c="")=>{const b=el("button",word,c);b.type="button";b.onclick=()=>act(b);return b};
const kept=(k,v)=>{try{if(v==null)return localStorage.getItem(k);localStorage.setItem(k,v)}catch{}};
const when=s=>new Date(s*1000).toLocaleString([],{dateStyle:"medium",timeStyle:"short"});
const long=s=>s<60?s+" s":Math.round(s/60)+" min";
const line=(...what)=>{const l=el("p");l.append(...what);return l};
// A word he has to put into another program, whole, with the button that copies it.
const copied=word=>{const c=el("code",word);return[c," ",button("Copy",b=>navigator.clipboard?.writeText(word).then(()=>{b.textContent="Copied"},()=>getSelection().selectAllChildren(c)))]};

let asked=0;
async function calls(action="call",by){
  if(!at("calls"))return;
  const n=++asked;if(by)by.disabled=true;
  let s,signer;
  try{[s,signer]=await Promise.all([ask(action),held()])}catch(e){
    if(n!==asked)return;
    if(by){by.disabled=false;by.parentNode.querySelector(".said")?.remove();by.after(el("p",e.message,"said bad"))}
    else say("calls","Not known",el("p",e.message),button("Look again",b=>calls("call",b)));
    return;
  }
  // A press asked after this one: its answer is the newer.
  if(n!==asked||!at("calls"))return;
  const device=(s.device||"").split(".")[0],app=s.app||{},off=()=>button("Turn calls off",b=>calls("call-off",b));
  // The way back stands where the work ends, and only for him who was sent here from the Voice page.
  const back=new URLSearchParams(location.search).get("back"),ends=location.hash==="#calls"&&/^\/chat\/[\w-]+$/.test(back)?[el("p"),link("Back to Voice",back,"button")]:[];
  if(s.state==="none")return say("calls","Not possible yet",el("p",(s.missing||"Calls cannot be taken here.")+" Fleet looks again when it starts."),...ends);
  // Our own build, where the hub holds it (s.app.own, its version); `has`: this browser has set it up, which only a page
  // on https can do, and a call came in since: until then the steps stay.
  const has=android()&&!!signer&&!unsure(s),offered=android()&&app.own&&!has,secure=!!globalThis.crypto?.subtle;
  const drop=b=>forget().then(()=>calls(),()=>{b.parentNode.querySelector(".said")?.remove();b.after(el("p","Nothing was reset. Try again.","said bad"))});
  const waits=()=>{
    if(secure)return[];
    const at=D.querySelector("details.sub a[href^='https:']");
    return[line("From this page each call needs one more tap in Fleet Call, and the app stays in front. For calls that bring you back here, open this page at its ",...at?[link("https address",at.href+"#calls"),"."]:["https address, once it has one: see About this connection, below."])];
  };
  const getOwn=c=>{const a=link("Get Fleet Call","/fleet-call/FleetCall.apk",c);a.download="FleetCall.apk";return a};
  const about=()=>["Version "+app.own+". ",Object.assign(link("Licence","/fleet-call/LICENSE.txt"),{target:"_blank",rel:"noopener"}),"."];
  const steps=el("ol"),step=(to,then,...what)=>{const l=el("li");l.append(...what,el("p",then));to.append(l)};
  // Our own app's first step, the same before and after calls are on.
  const ownStep=(...why)=>step(steps,"If the browser warns about the file, tap Download anyway. Then open it, tap Install and come back here; if Android asks, allow this browser to install apps.",getOwn("button"),...why,line(...about()));
  if(s.state==="on"){
    const test=dial(s,"Make a test call",offered&&secure&&!signer?"button":"button main",signer);
    const setUp=[];
    if(offered&&test){
      ownStep();
      if(secure){
        const to=extra=>"intent://setup?address="+encodeURIComponent(s.address)+extra+"#Intent;scheme=fleetcall;package=net.fleet.call;end";
        const a=link("Set up Fleet Call",to(""),signer?"button":"button main");
        // The press makes the key pair; the link that is followed carries its public half.
        a.onclick=async e=>{e.preventDefault();try{const own=await make();unsure(s,true);location.href=to("&key="+own)}catch{return a.after(el("p","This browser could not keep a key. Try again.","said bad"))}calls()};
        step(steps,"Fleet Call asks for what it needs, then \"Set up calls?\": tap Yes."+(signer?" These steps go once a call has come in.":""),a);
      }
      setUp.push(...secure?[el("p","With Fleet Call you are back on this page when a call connects.")]:[],steps,...waits());
    }
    return say("calls",s.down?"Down":"On, this phone",...s.down?[el("p","No call can come in now: the computer Fleet runs on is not on the tailnet.","said bad")]:[],...s.missing?[el("p",s.missing,"said bad")]:[],...setUp,...test?[test]:[],
      ...s.until?[el("p","On until "+when(s.until)+".")]:[],...s.last?[el("p","Last call: "+when(s.last.at)+", "+long(s.last.seconds)+".")]:[],
      ...android()?[...has?[]:[el("p",(offered&&secure?"If you use another calling app, it stays in front during a call.":"The app comes to the front with a call.")+" Go back once: the call goes on, and Fleet shows End call.")],el("p","For the loudspeaker: in the calling app, Settings, Audio Settings, switch on Speaker Phone. It may also take the sound out of earbuds.")]:[],
      ...android()&&signer?[button(has?"Set up again, or use another app":"Use another app",drop)]:[],
      line("For another calling app, the address: ",...copied(s.address)),off(),...ends);
  }
  const other=s.state==="other";
  if(!(other?runs(/Android|iPhone/):s.phone))return say("calls",other?"On, "+device:"Not set up",el("p",other?"To call from another phone, open this page there.":"Open this page on the phone that will call."),...other?[off()]:[]);
  const get=(word,href,c)=>Object.assign(link(word,href,c),{target:"_blank",rel:"noopener"});
  // No link can add the name; what the app then shows is read in its source, not seen (96.1.7).
  const fromStore=to=>{
    step(to,"When it opens it asks for microphone, nearby devices and notifications: say yes to each.",get("Get "+app.name,app.play,"button")," also on ",get("F-Droid",app.fdroid),", ",get("GitHub",app.github));
    step(to,"The app then shows a page for that name: go back from it.","In "+app.name+", tap the empty bar at the top, enter this name and tap the plus: ",...copied("me@fleet"));
  };
  const store=[];
  if(android()&&app.own){
    ownStep(el("p","Fleet's own calling app, made from baresip."+(secure?" You are back on this page when a call connects.":"")));
    steps.lastChild.append(...waits());
    const d=el("details"),theirs=el("ol");fromStore(theirs);d.append(el("summary","or use "+app.name+" from its store"),theirs);store.push(d);
  }else if(android())fromStore(steps);
  else step(steps,"None was tried on this kind of phone.","Get a calling app that speaks SIP.");
  step(steps,other?"Calls from "+device+" end.":offered&&secure?"Then one more step appears here.":"Then a Make a test call button appears here.",button("Use this phone for calls",b=>calls("call-on",b),"main"));
  say("calls",other?"On, "+device:"Not set up",steps,...store,...other?[off()]:[]);
}

// How loud and which microphone: console_voice.js reads both when a call in the page begins.
function loud(){
  if(!at("loud"))return;
  const now=+kept("fleet.voice.loud"),r=Object.assign(el("input"),{type:"range",min:10,max:200,step:10,value:now>=10&&now<=200?now:100}),l=el("label");
  r.setAttribute("aria-label","How loud");
  r.oninput=()=>{kept("fleet.voice.loud",r.value);at("loud").querySelector("summary span").textContent=r.value+"%"};
  l.append("Quiet",r,"Loud");say("loud",r.value+"%",el("p","The voice on the Voice page, when you talk in the page."),l);
}
async function mic(){
  if(!at("mic"))return;
  const p=navigator.mediaDevices?(await navigator.permissions?.query({name:"microphone"}).catch(()=>0))?.state:"none";
  if(!at("mic"))return;
  const ear=kept("fleet.voice.earmic")==="1",pick=(word,v)=>{const b=button(word,()=>{kept("fleet.voice.earmic",v);mic()});b.setAttribute("aria-pressed",ear===(v==="1"));return b};
  const wrong={none:["Needs HTTPS","The browser gives no microphone to a page without HTTPS: see About this connection, below."],
    denied:["Blocked","The browser blocks the microphone for fleet. Allow it in the browser's settings for this page."]}[p];
  if(wrong)return say("mic",wrong[0],el("p",wrong[1]));
  say("mic",android()?ear?"Earbuds":"Phone":p==="granted"?"Allowed":"Asks first",el("p",p==="granted"?"For talking in the page.":"For talking in the page. The browser asks when you first press Talk."),
    ...runs(/Android|iPhone/)?[el("p","In a call, Pocket makes the screen black and the call goes on. Switch the screen off and the phone shuts the microphone.")]:[],
    ...android()?[pick("The phone's own","0"),pick("The earbuds' own","1"),el("p","The phone's own: louder, clearer voice. The earbuds' own: hears you with the phone in a pocket, and sounds like a phone call.")]:[]);
}
function out(){
  const b=at("owner-sign-out");if(!b)return;
  b.onclick=async()=>{
    b.disabled=true;
    try{if((await fetch("/api/owner/signout",{method:"POST",headers:{"Content-Type":"application/json","X-Fleet-Page":D.body.dataset.key},body:"{}"})).ok)return location.reload()}catch{}
    b.textContent="Sign-out failed. Retry";b.disabled=false;
  };
}
// The line an address names stands open.
function open(){const d=at(location.hash.slice(1));if(d?.matches(".place")){d.open=true;d.scrollIntoView()}}
function draw(){out();loud();mic();calls()}
draw();open();addEventListener("hashchange",open);D.addEventListener("swapped",draw);
