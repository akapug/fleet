// The console's own voice page without a browser: its script (console_voice.js, asked of the console, so always its own version) runs here on the
// few things of a browser that it uses. The turn taking is that script's; nothing of it is written here a second time. Started by call.py, which
// is the microphone and the loudspeaker. Messages both ways: kind (1 letter), length (4 bytes), body.
// In: K the call (JSON) | O the line stands, begin | P 20 ms of his sound | G sound of his was lost | T the longest time is over | H hang up.
// Out: R ready | P her sound, as much as there is | X stop what is left of it | E the page ended its call | L a line of numbers for the log.
//
// Two rooms. Outside, this program: the pipes, the key and the way to the console. Inside, browser() and the console's script: a context of its own
// with nothing of Node in it. Only text and numbers go in, so no object from outside is there to climb out by; call.py starts Node without files,
// programs, threads, addons and environment, and with its own Object, String and the like frozen (one object that got in would else be the key).
import vm from "node:vm";
const post=(kind,body="")=>{const b=Buffer.from(body),h=Buffer.alloc(5);h.write(kind);h.writeUInt32BE(b.length,1);process.stdout.write(Buffer.concat([h,b]))};
process.on("SIGTERM",()=>{}); // call.py hangs up first, and tells
process.stdout.on("error",()=>process.exit(0));
// The kind and the place of a fault, never its text, which may hold his words.
const fault=e=>post("L",JSON.stringify({fault:String(e?.name||typeof e).slice(0,40),at:/(?:[\w.]+):\d+:\d+/.exec(e?.stack||"")?.[0]||""}));
process.on("uncaughtException",fault);process.on("unhandledRejection",fault);

const inside=vm.createContext(vm.constants.DONT_CONTEXTIFY,{codeGeneration:{strings:false,wasm:false}});
let base,key,tell;
const timers=new Map,asked=new Map;
// What crosses. In, by tell(): kind and answer as text, the request's or timer's number, the status. Out: text, numbers, bytes; all read here.
// Back from host.*: the time, a number; else nothing, no promise (ask) and no error (browser() drops it there: a full stack throws before a try here).
// Node answers import() with an error of its own, so the word goes from the scripts, and text cannot become a program inside.
const host={
 post:(kind,body)=>{post(String(kind),typeof body==="string"?body:new Uint8Array(body))},
 now:()=>performance.now(),
 exit(code){process.exit(+code)},
 later(id,ms){timers.set(id,setTimeout(()=>{timers.delete(id);tell("time",id)},+ms))},
 never(id){clearTimeout(timers.get(id));timers.delete(id)},
 run(text,name){try{vm.runInContext(String(text).replace(/\bimport\b/g,"import_"),inside,{filename:String(name)})}catch(e){fault(e)}},
 stop(id){asked.get(id)?.abort()},
 ask(...what){ask(...what)}};
async function ask(id,path,method,heads,body){
 const no=new AbortController,bare=o=>Object.assign(Object.create(null),o);asked.set(id,no);
 try{const u=new URL(String(path),base);if(u.origin!==base)throw new TypeError("not the console");
  const headers=bare(JSON.parse(heads));for(const k in headers)if(/^(origin|sec-fetch-site|x-fleet-window)$/i.test(k))delete headers[k];
  const r=await fetch(u,bare({method:String(method),body:body==null?undefined:typeof body==="string"?body:new Uint8Array(body),signal:no.signal,redirect:"error",headers:bare({...headers,Origin:base,"Sec-Fetch-Site":"same-origin","X-Fleet-Window":key})}));
  tell("head",id,r.status);
  for await(const b of r.body||[])tell("piece",id,Buffer.from(b).toString("latin1"));
  tell("end",id)}
 catch{tell("end",id,"failed")}finally{asked.delete(id)}}

const line=+/:(\d+):\d+\)?$/m.exec(new Error().stack)[1];
function browser(host,told){
host=Object.fromEntries(Object.entries(host).map(([k,f])=>[k,(a,b,c,d,e)=>{try{return f(a,b,c,d,e)}catch{}}]));
// --- What a context lacks of a browser: timers, events, requests.
const RATE=48000,FRAME=960,sleep=ms=>new Promise(r=>setTimeout(r,ms));
const post=(kind,body="")=>host.post(kind,body),say=o=>post("L",JSON.stringify(o));
const fault=e=>say({fault:String(e?.name||typeof e).slice(0,40),at:/(?:[\w.]+):\d+:\d+/.exec(e?.stack||"")?.[0]||""});
let count=0;const times=new Map,asks=new Map,performance={now:()=>host.now()};
const setTimeout=(f,ms=0)=>{ms=+ms;times.set(++count,f);host.later(count,ms);return count},clearTimeout=id=>{if(times.delete(id))host.never(id)};
class Event{defaultPrevented=false;constructor(type){this.type=type}preventDefault(){this.defaultPrevented=true}}
class Ears{ears={};
 addEventListener(k,f){(this.ears[k]??=[]).push(f)} removeEventListener(k,f){this.ears[k]=(this.ears[k]||[]).filter(x=>x!==f)}
 dispatchEvent(e){for(const f of this.ears[e.type]||[])f(e);return !e.defaultPrevented}}
class AbortController{signal={aborted:false,ends:[]};abort(){if(!this.signal.aborted){this.signal.aborted=true;for(const f of this.signal.ends)f()}}}
const bytes=s=>{const b=new Uint8Array(s.length);for(let i=0;i<b.length;i++)b[i]=s.charCodeAt(i);return b};
class Blob{constructor(parts,o){this.bytes=new Uint8Array(parts[0].buffer||parts[0]);this.size=this.bytes.length;this.type=o?.type||""}}
class Answer{left=[];over="";wake=null;
 constructor(id,status){this.id=id;this.status=status;this.ok=status>=200&&status<300}
 async *pieces(){for(;;){while(this.left.length)yield this.left.shift();if(this.over==="failed")throw new TypeError("failed");if(this.over)return;await new Promise(r=>{this.wake=r})}}
 async whole(){const all=[];for await(const p of this.pieces())all.push(p);return all.join("")}
 async arrayBuffer(){return bytes(await this.whole()).buffer}
 async text(){return decodeURIComponent(escape(await this.whole()))}
 async json(){return JSON.parse(await this.text())}}
const fetch=(url,{method="GET",headers={},body,signal}={})=>new Promise((yes,no)=>{const id=++count,stop=()=>host.stop(id);
 if(signal?.aborted)return no(new TypeError("stopped"));signal?.ends.push(stop);asks.set(id,{yes,no});
 host.ask(id,String(url),method,JSON.stringify(headers),body instanceof Blob?body.bytes:body)});

// --- The document: elements, the reader of HTML, and selectors as the script and the lane use them.
const camel=k=>k.slice(5).replace(/-(\w)/g,(_,c)=>c.toUpperCase());
class El extends Ears{
 constructor(tag){super();Object.assign(this,{tagName:tag.toUpperCase(),childNodes:[],parentNode:null,dataset:{},attrs:{},hidden:false,value:""});const p={};this.style={setProperty:(k,v)=>{p[k]=v},getPropertyValue:k=>p[k]||""}}
 get className(){return this.attrs.class||""} set className(v){this.attrs.class=String(v)}
 get classes(){return this.className.split(/\s+/).filter(Boolean)}
 get classList(){const e=this,put=(c,on)=>{e.className=[...e.classes.filter(x=>x!==c),...(on?[c]:[])].join(" ");return on};
  return{contains:c=>e.classes.includes(c),add:(...c)=>c.forEach(x=>put(x,true)),remove:(...c)=>c.forEach(x=>put(x,false)),toggle:(c,on)=>put(c,on??!e.classes.includes(c))}}
 get id(){return this.attrs.id||""}
 get children(){return this.childNodes.filter(n=>n instanceof El)}
 get textContent(){return this.childNodes.map(n=>typeof n==="string"?n:n.textContent).join("")} set textContent(v){this.childNodes=v===""||v==null?[]:[String(v)]}
 get innerHTML(){return this.html||""} set innerHTML(v){this.html=v;this.childNodes=[]} // the script writes only its pictures so
 setAttribute(k,v){this.attrs[k]=String(v);if(k.startsWith("data-"))this.dataset[camel(k)]=String(v)}
 getAttribute(k){return this.attrs[k]??(k.startsWith("data-")?this.dataset[camel(k)]:this[k])??null}
 take(ns){return ns.map(n=>{if(!(n instanceof El))return String(n);n.remove();n.parentNode=this;return n})}
 append(...ns){this.childNodes.push(...this.take(ns))} prepend(...ns){this.childNodes.unshift(...this.take(ns))}
 replaceChildren(...ns){this.childNodes=[];this.append(...ns)}
 remove(){const p=this.parentNode;if(p)p.childNodes=p.childNodes.filter(n=>n!==this);this.parentNode=null}
 cloneNode(){const c=new El(this.tagName);Object.assign(c,{attrs:{...this.attrs},dataset:{...this.dataset}});c.append(...this.childNodes.map(n=>n instanceof El?n.cloneNode():n));return c}
 is(sel){return sel.split(",").some(s=>{const[last,...up]=s.trim().split(/\s+/).reverse();if(!this.one(last))return false;let e=this;return up.every(u=>{do e=e.parentNode;while(e&&!e.one(u));return e})})}
 one(s){return(s.match(/^[a-z][\w-]*|#[\w-]+|\.[\w-]+|\[[^\]]+\]/gi)||[]).every(p=>{if(p[0]==="#")return this.id===p.slice(1);if(p[0]===".")return this.classes.includes(p.slice(1));
  if(p[0]!=="[")return this.tagName===p.toUpperCase();const[,k,,v]=/^\[([\w-]+)(=['"]?([^'"\]]*)['"]?)?\]$/.exec(p)||[];return v===undefined?this.getAttribute(k)!==null:this.getAttribute(k)===v})}
 matches(s){return this.is(s)} closest(s){let e=this;while(e&&!e.is(s))e=e.parentNode;return e}
 querySelectorAll(s){const out=[];const walk=e=>{for(const c of e.children){if(c.is(s))out.push(c);walk(c)}};walk(this);return out} querySelector(s){return this.querySelectorAll(s)[0]||null}
 click(){this.dispatchEvent(new Event("click"));this.onclick?.(new Event("click"))} focus(){} blur(){}
}
const NAMED={amp:"&",lt:"<",gt:">",quot:'"',apos:"'",nbsp:"\u00a0",hellip:"\u2026",mdash:"\u2014",ndash:"\u2013",middot:"\u00b7"};
const plain=t=>t.replace(/&(?:#x([\da-f]+)|#(\d+)|(\w+));/gi,(all,x,d,n)=>x?String.fromCodePoint(parseInt(x,16)):d?String.fromCodePoint(+d):NAMED[n]??all);
const VOID=new Set("area base br col embed hr img input link meta source track wbr".split(" ")),TAG=/<!--[^]*?-->|<![^>]*>|<\/([a-z][\w-]*)\s*>|<([a-z][\w-]*)((?:\s+[^\s=>\/]+(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+))?)*)\s*(\/?)>/gi;
function parse(html){
 const root=new El("html");let at=root,last=0,m;const text=t=>{if(t)at.childNodes.push(plain(t))};
 TAG.lastIndex=0;
 while((m=TAG.exec(html))){text(html.slice(last,m.index));last=TAG.lastIndex;
  if(m[1]){let e=at;while(e&&e.tagName!==m[1].toUpperCase())e=e.parentNode;if(e?.parentNode)at=e.parentNode;continue}
  if(!m[2])continue;
  if(m[2].toLowerCase()==="html")continue;
  const e=new El(m[2]);for(const[,k,a,b,c]of m[3].matchAll(/([^\s=\/]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+)))?/g))e.setAttribute(k.toLowerCase(),plain(a??b??c??""));
  at.append(e);
  if(/^(script|style)$/i.test(m[2])){const end=html.toLowerCase().indexOf("</"+m[2].toLowerCase(),last);if(end<0)break;last=end;TAG.lastIndex=end}
  if(!VOID.has(m[2].toLowerCase())&&!m[4])at=e}
 text(html.slice(last));return root}

// --- The sound: what the script hangs between a sentence and the loudspeaker is worked out at once and handed over whole; call.py plays it.
const frames=x=>{const p=new Int16Array(Math.ceil(x.length/FRAME)*FRAME);for(let i=0;i<x.length;i++)p[i]=Math.max(-32768,Math.min(32767,x[i]*32767));return new Uint8Array(p.buffer)};
function resample(x,rate){if(rate===RATE)return x;
 const n=Math.floor(x.length*RATE/rate),out=new Float32Array(n),cut=Math.min(1,RATE/rate)*.95,W=16,taps=new Map();
 for(let i=0;i<n;i++){const t=i*rate/RATE,k=Math.floor(t),f=t-k,key=Math.round(f*4800);let h=taps.get(key);
  if(!h){h=[];for(let j=1-W;j<=W;j++){const d=j-f,s=d*cut*Math.PI;h.push((Math.abs(s)<1e-9?1:Math.sin(s)/s)*cut*(Math.abs(d)<W?.5+.5*Math.cos(Math.PI*d/W):0))}taps.set(key,h)}
  let v=0;for(let j=0;j<2*W;j++)v+=(x[k+1-W+j]||0)*h[j];out[i]=v}
 return out}
function wav(buf){const d=new DataView(buf),id=i=>String.fromCharCode(...new Uint8Array(buf,i,4));if(buf.byteLength<44||id(0)!=="RIFF")throw new Error("no wav");
 let rate=0,ch=1,at=12;while(at+8<=buf.byteLength){const size=d.getUint32(at+4,true);if(id(at)==="fmt "){if(d.getUint16(at+8,true)!==1||d.getUint16(at+22,true)!==16)throw new Error("no 16 bit");ch=d.getUint16(at+10,true);rate=d.getUint32(at+12,true)}
  else if(id(at)==="data"){const n=Math.floor(Math.min(size,buf.byteLength-at-8)/2/ch),x=new Float32Array(n);for(let i=0;i<n;i++)x[i]=d.getInt16(at+8+2*ch*i,true)/32768;if(!rate)break;return resample(x,rate)} // a stream's length is not known in its head
  at+=8+size+size%2}
 throw new Error("no sound")}
class Node{to=[];connect(n){this.to.push(n);return n}disconnect(){this.to=[]}}
const value=v=>({value:v});
const through=(x,n)=>{for(n=n.to[0];n;n=n.to[0]){if(n.gain)x=x.map(v=>v*n.gain.value);if(n.limit)x=n.limit(x)}return x};
class Limiter extends Node{threshold=value(-24);knee=value(30);ratio=value(12);attack=value(.003);release=value(.25);
 // As a browser's: above the threshold less by the ratio, and all of it louder by its make-up gain.
 limit(x){const top=10**(this.threshold.value/20),r=1-1/this.ratio.value,up=Math.exp(-1/RATE/this.attack.value),down=Math.exp(-1/RATE/this.release.value),make=10**(-this.threshold.value*r*.6/20);let e=0;
  return x.map(v=>{const a=Math.abs(v),k=a>e?up:down;e=a+k*(e-a);return v*make*(e>top?(top/e)**r:1)})}}
let lastLoud=0,playing=null;
class Source extends Node{
 start(){const x=through(this.buffer.getChannelData(0),this);post("P",frames(x));playing=this;say({her_sound_ms:Math.round(this.buffer.duration*1000),after_his_ms:lastLoud?Date.now()-lastLoud:null});
  this.t=setTimeout(()=>this.done(),this.buffer.duration*1000)}
 stop(){if(this.t){post("X");this.done()}}
 done(){clearTimeout(this.t);this.t=0;if(playing===this)playing=null;setTimeout(()=>this.onended?.(),0)}}
class Tone extends Node{frequency=value(440);start(t){this.at=t}
 stop(t){const n=Math.round((t-this.at)*RATE),x=new Float32Array(n+FRAME).map((_,i)=>i<n?Math.sin(2*Math.PI*this.frequency.value*i/RATE):0);post("P",frames(through(x,this)))}}
let ears=null;
class AudioContext{state="running";sampleRate=RATE;outputLatency=0;destination=null;began=performance.now();
 get currentTime(){return(performance.now()-this.began)/1000}
 async resume(){} async close(){this.state="closed"}
 async decodeAudioData(b){const x=wav(b);return{duration:x.length/RATE,length:x.length,sampleRate:RATE,numberOfChannels:1,getChannelData:()=>x}}
 createGain(){return Object.assign(new Node,{gain:value(1)})} createDynamicsCompressor(){return new Limiter} createBufferSource(){return new Source} createOscillator(){return new Tone}
 createMediaStreamSource(){return new Node} createAnalyser(){return Object.assign(new Node,{frequencyBinCount:128,getByteFrequencyData:a=>a.fill(0)})}
 createScriptProcessor(){const n=ears=new Node;n.disconnect=()=>{if(ears===n)ears=null};return n}}
// The page gets his sound in pieces of 40 ms, as its own worklet makes them.
let piece=[];
function hear(b){piece.push(b);if(piece.length<2)return;const p=piece.join(""),x=new Float32Array(p.length/2);piece=[];let top=0;for(let i=0;i<x.length;i++){x[i]=((p.charCodeAt(2*i)|p.charCodeAt(2*i+1)<<8)<<16>>16)/32768;top=Math.max(top,Math.abs(x[i]))}
 if(top>.03)lastLoud=Date.now();const quiet=new Float32Array(x.length);ears?.onaudioprocess?.({inputBuffer:{getChannelData:()=>x},outputBuffer:{getChannelData:()=>quiet}})}
const track=()=>({kind:"audio",readyState:"live",muted:false,getSettings:()=>({sampleRate:RATE,channelCount:1}),stop(){this.readyState="ended"}});

// --- The call.
let D,open=false,hung=false,busy=0;
// Every request of the page goes to the console it was given; the program outside puts this call's key on it.
async function ask(url,init={}){busy++;try{const r=await fetch(url,init);if(!r.ok)say({refused:r.status,path:String(url).split("?")[0]});return r}finally{busy--}}
const over=()=>{const o=D?.querySelector(".voverlay");return open&&(!o||o.hidden)};
const hang=async ms=>{ms||=5000;if(hung)return;hung=true;try{const o=D?.querySelector(".voverlay");if(o&&!o.hidden)D.querySelector(".vclose").click()}catch(e){fault(e)}
 for(let still=0,t=Date.now();still<3&&Date.now()-t<ms;await sleep(100))still=busy?0:still+1;host.exit(0)}; // his last words are on their way
// The reads and the stream name the open call, as the page of a browser does (console_chat.js).
const named=u=>{const c=D?.body.dataset.callId;return c?u+(u.includes("?")?"&":"?")+"call="+c:u};
const lane=async()=>{const r=await ask(named(told.lane));const p=r.ok?parse(await r.text()):null;
 // Drawn without the box to write in: the line is off, or this is not the voice front's lane.
 if(!p?.querySelector("form.post[data-write='dm'][data-seat]"))throw Object.assign(new Error,{name:"LaneClosed"});return p};
let drawing=null;
function pull(){return drawing??=(async()=>{try{const p=await lane(),live=p.querySelector("[data-live]"),now=D.querySelector("[data-live]");
  D.querySelector("#rows")?.replaceChildren(...(p.querySelector("#rows")?.childNodes||[]));if(live&&now)Object.assign(now.dataset,live.dataset);D.dispatchEvent(new Event("fleet:chat-drawn"))}finally{drawing=null}})()}
async function follow(){let line;D.addEventListener("fleet:call",()=>line?.abort());
 for(let bad=0;!hung;await sleep(500)){line=new AbortController;const{signal}=line;try{const r=await ask(named(D.querySelector("[data-live]")?.dataset.live||told.lane+"?stream=1"),{signal,headers:{Accept:"text/event-stream"}});
  if(!r.ok)throw 0;let left="";for await(const b of r.pieces()){left+=b;let i;while((i=left.indexOf("\n\n"))>=0){const e=left.slice(0,i);left=left.slice(i+2);const k=/^event: (\w+)/m.exec(e)?.[1],d=/^data: (.*)$/m.exec(e)?.[1];bad=0;
   if(k==="change"||k==="hello"&&d!==D.querySelector("[data-live]")?.dataset.gen)await pull()}}}
  catch(e){if(signal.aborted)continue;if(e?.name==="LaneClosed"||++bad>40){post("E");return}}}}
async function start(){
 const page=await lane(),script=async p=>{const r=await ask(p);if(!r.ok)throw new Error;return[await r.text(),p.slice(1)]};
 const scripts=await Promise.all(["/console_voice_silero.js","/console_voice.js"].map(script));
 const body=page.querySelector("body")||page;body.dataset.key=told.page_token;
 D=Object.assign(new Ears,{body,head:page.querySelector("head")||page,documentElement:page,hidden:false,visibilityState:"visible",createElement:t=>new El(t),querySelector:s=>page.querySelector(s),querySelectorAll:s=>page.querySelectorAll(s)});
 // What stands in the lane when the call begins counts as heard, except what the console says the last call never told;
 // that, and what comes after, is spoken.
 const seat=page.querySelector("form.post[data-seat]").dataset.seat;
 const no=new AbortController,cut=setTimeout(()=>no.abort(),2000);
 const last=await ask("/api/owner/voice/call",{method:"POST",headers:{"Content-Type":"application/json","X-Fleet-Page":told.page_token},body:JSON.stringify({seat,event:"kept"}),signal:no.signal}).catch(()=>null); // without a timely answer the call goes on, and tells nothing old
 clearTimeout(cut);
 const untold=new Set((await last?.json().catch(()=>null))?.rows||[]);
 const kept=new Map([["fleet.voice.heard."+seat,page.querySelectorAll("#rows article").map(a=>a.dataset.id).filter(id=>!untold.has(id)).join(" ")]]),win=new Ears;
 const put=o=>{for(const[k,v]of Object.entries(o))Object.defineProperty(globalThis,k,{value:v,configurable:true,writable:true})};
 // The voice page also asks for the calls' panel by import(), which run() renames: nothing draws it here. Any other import still fails.
 put({window:globalThis,document:D,import_:p=>p==="/console_call.js"?new Promise(()=>{}):Promise.reject(new TypeError("no import")),win:{headers:()=>({})},fetch:ask,refresh:pull,AudioContext,Event,Blob,AbortController,URL:{createObjectURL:()=>"",revokeObjectURL(){}},performance,setTimeout,clearTimeout,
  requestAnimationFrame:f=>setTimeout(f,250),cancelAnimationFrame:clearTimeout,addEventListener:win.addEventListener.bind(win),removeEventListener:win.removeEventListener.bind(win),
  localStorage:{getItem:k=>kept.get(k)??null,setItem:(k,v)=>void kept.set(k,String(v)),removeItem:k=>void kept.delete(k)},
  navigator:{userAgent:"fleet phone call",mediaDevices:{enumerateDevices:async()=>[],getUserMedia:async()=>{const t=track();return{getTracks:()=>[t],getAudioTracks:()=>[t]}}}}});
 for(const s of scripts)host.run(...s);
 if(!D.querySelector(".vmic"))throw Object.assign(new Error,{name:"NoVoiceButton"});
 post("R");follow()}
function begin(){if(open||hung)return;D.querySelector(".vmic").click();open=true;let was="";
 (function look(){const now=D.querySelector(".voverlay")?.dataset.vstate;if(now!==was)say({state:was=now});if(!over()||hung)setTimeout(look,50);else if(!last)post("E")})()}
let last=false;
// The page has no words for this end, so they are asked of the same voice.
async function timeUp(){last=true;D.querySelector(".vclose").click();await sleep(300);
 try{const c=new AudioContext,r=await ask("/api/owner/voice/tts",{method:"POST",headers:{"Content-Type":"application/json","X-Fleet-Page":told.page_token},body:JSON.stringify({text:"That is as long as one call can be. I hang up now. Call again whenever you like."})});
  if(r.ok){const s=c.createBufferSource(),g=c.createGain();s.buffer=await c.decodeAudioData(await r.arrayBuffer());s.connect(g);s.onended=()=>setTimeout(()=>post("E"),300);s.start();return}}catch(e){fault(e)}
 post("E")}
return(kind,id,body)=>{try{
 if(kind==="time"){const f=times.get(id);times.delete(id);f?.()}
 else if(kind==="head"){const a=asks.get(id);a.answer=new Answer(id,body);a.yes(a.answer)}
 else if(kind==="piece"||kind==="end"){const a=asks.get(id),r=a.answer;if(kind==="end")asks.delete(id);if(!r)return a.no(new TypeError("failed"));if(kind==="end")r.over=body||"whole";else r.left.push(body);r.wake?.()}
 else if(kind==="P")hear(body);else if(kind==="O")begin();else if(kind==="G")D.dispatchEvent(Object.assign(new Event("fleet:hole"),JSON.parse(body)));else if(kind==="H")hang(id);else if(kind==="T")timeUp();
 else if(kind==="K")start().catch(e=>{fault(e);setTimeout(()=>host.exit(1),50)})}catch(e){fault(e)}}
}
function begun({base:b,key:k,lane,page_token}){
 if(!/^http:\/\/127\.0\.0\.1:\d{1,5}$/.test(b)||new URL(b).origin!==b)throw new TypeError("not the console");
 base=b;key=String(k);
 tell=vm.runInContext("(told=>host=>("+browser+")(host,JSON.parse(told)))",inside,{filename:"page.mjs",lineOffset:line})(JSON.stringify({lane,page_token}))(host);
 tell("K")}
let got=Buffer.alloc(0);
process.stdin.on("data",b=>{got=Buffer.concat([got,b]);while(got.length>=5){const n=got.readUInt32BE(1);if(got.length<5+n)break;const k=String.fromCharCode(got[0]),body=got.subarray(5,5+n);got=got.subarray(5+n);
 try{if(k==="K")begun(JSON.parse(body));else tell?.(k,0,k==="P"?body.toString("latin1"):k==="G"?String(body):undefined)}catch(e){fault(e);if(k==="K")setTimeout(()=>process.exit(1),50)}}});
process.stdin.on("end",()=>tell?tell("H",1000):process.exit(0));
