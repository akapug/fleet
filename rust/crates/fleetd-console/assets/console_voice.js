(()=>{
const D=document,$=(s,d=D)=>d.querySelector(s),el=(t,c,w="")=>Object.assign(D.createElement(t),{className:c,textContent:w});
const on=D.addEventListener.bind(D),q=new URLSearchParams(location.search);
const rm=()=>$(".room[data-room]"),seatName=()=>$("form.post[data-write='dm']")?.dataset.seat||"";
// The page carries the voice knobs on the room section (chat.rs controls -> room_pane data-voice).
let cfg={};try{cfg=JSON.parse(rm()?.dataset.voice||"{}")}catch{}
const mockForce=q.get("voice_mock")==="1"||cfg.mock===true;
const useBrowser=cfg.browser_speech===true&&!mockForce;
const autoSend=cfg.auto_send!==false;
const useTts=cfg.tts==="kokoro";
const useStt=cfg.stt==="parakeet";
let sttDead=false;
const engine=()=>mockForce?"mock":useStt&&!sttDead?"stt":useBrowser&&browserOK()?"browser":"mock";
const browserOK=()=>!!(window.SpeechRecognition||window.webkitSpeechRecognition)&&!!window.speechSynthesis;
const SEND_RE=/(?:^|\s)(send message|send it|post it|submit|send|post|go)\b[\s.!?…,;:'"’]*$/i;
const SEND_STRIP=/(?:^|\s)(?:send message|send it|post it|submit|send|post|go)\b[\s.!?…,;:'"’]*$/i;
const STOP=["stop","quiet","silence","pause","halt","stop talking"];
const CANCEL=["nevermind","never mind","cancel","clear","scratch that","forget it","delete that"];
const REPEAT=["repeat","read again","say again","what","pardon","again","one more time"];
const st={state:"idle",transcript:"",draft:"",muted:false,level:0,open:false,awaiting:false,awaitKey:"",seen:new Set()};
let ov=null,E={},rec=null,pipe=null,speakingNow=false,speakGen=0,speakTimer=0,errT=0,pttT=0,pttHold=false,pttActive=false,suppressClick=false,meterOn=false;
const ICON={
mic:'<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 2a3 3 0 0 0-3 3v7a3 3 0 0 0 6 0V5a3 3 0 0 0-3-3z"/><path d="M19 10v2a7 7 0 0 1-14 0v-2"/><line x1="12" y1="19" x2="12" y2="22"/></svg>',
micoff:'<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="1" y1="1" x2="23" y2="23"/><path d="M9 9v3a3 3 0 0 0 5.12 2.12M15 9.34V5a3 3 0 0 0-5.94-.6"/><path d="M17 16.95A7 7 0 0 1 5 12v-2m14 0v2a7 7 0 0 1-.11 1.23"/><line x1="12" y1="19" x2="12" y2="22"/></svg>',
vol:'<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"/><path d="M15.54 8.46a5 5 0 0 1 0 7.07"/><path d="M19.07 4.93a10 10 0 0 1 0 14.14"/></svg>',
volx:'<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"/><line x1="23" y1="9" x2="17" y2="15"/><line x1="17" y1="9" x2="23" y2="15"/></svg>',
phone:'<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M22 16.92v3a2 2 0 0 1-2.18 2 19.79 19.79 0 0 1-8.63-3.07 19.5 19.5 0 0 1-6-6 19.79 19.79 0 0 1-3.07-8.67A2 2 0 0 1 4.11 2h3a2 2 0 0 1 2 1.72c.13.96.36 1.9.7 2.81a2 2 0 0 1-.45 2.11L8.09 9.91a16 16 0 0 0 6 6l1.27-1.27a2 2 0 0 1 2.11-.45c.91.34 1.85.57 2.81.7A2 2 0 0 1 22 16.92z"/></svg>',
phoneoff:'<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M10.68 13.31a16 16 0 0 0 3.41 2.6l1.27-1.27a2 2 0 0 1 2.11-.45 12.84 12.84 0 0 0 2.81.7 2 2 0 0 1 1.72 2v3a2 2 0 0 1-2.18 2 19.79 19.79 0 0 1-8.63-3.07 19.42 19.42 0 0 1-3.33-2.67m-2.67-3.34a19.79 19.79 0 0 1-3.07-8.63A2 2 0 0 1 4.11 2h3a2 2 0 0 1 2 1.72 12.84 12.84 0 0 0 .7 2.81 2 2 0 0 1-.45 2.11L8.09 9.91"/><line x1="23" y1="1" x2="1" y2="23"/></svg>',
send:'<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="22" y1="2" x2="11" y2="13"/><polygon points="22 2 15 22 11 13 2 9 22 2"/></svg>',
x:'<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>',
wave:'<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><path d="M2 12h2l2-7 3 14 3-10 2 5 2-2h6"/></svg>'};
const LABEL={idle:"Ready",listening:"Listening…",speaking:"Speaking…",processing:"Processing…",thinking:"Thinking…"};
function setState(s){st.state=s;if(!ov)return;ov.dataset.vstate=s;E.state.textContent=LABEL[s]||s;
 // Returning to listening must revive a recognition the engine dropped mid-call (mobile
 // audio-focus loss during TTS): api.start() is a guarded no-op while it still runs.
 if(s==="listening")rec?.start?.();paint()}
function paint(){if(!ov)return;const has=!!(st.transcript||st.draft);E.bubble.hidden=!has;if(has)E.bubble.textContent='"'+((st.draft?st.draft+" ":"")+st.transcript).trim()+'"';
 E.main.className="vbtn vmain "+(has?"send":st.state==="listening"?"listening":"idle");E.main.innerHTML=has?ICON.send:(st.state==="listening"?ICON.micoff:ICON.mic);
 E.mute.classList.toggle("off",st.muted);E.mute.innerHTML=st.muted?ICON.volx:ICON.vol;E.circle.style.setProperty("--vl",st.level.toFixed(3));
 E.circle.innerHTML=st.state==="speaking"?ICON.vol:(st.state==="listening"?ICON.mic:ICON.phone);
 E.help.textContent=st.state==="speaking"?"Speaking… start talking to interrupt":st.state==="thinking"?"Thinking… the seat replies in its own time (15–90s is normal)":st.state==="processing"?"Sending…":has?"Tap the green button to send":st.state==="listening"?(engine()==="mock"?"Listening… type an utterance below, or hold the mic":"Listening… tap when done"):"Tap the mic to start"}
function sayErr(m){E.err.textContent=m;E.err.hidden=false;clearTimeout(errT);errT=setTimeout(()=>E.err.hidden=true,4000)}
const ttsQ=[];
const sentences=t=>t.match(/[^.!?]+[.!?]+/g)||[t];
function enqueue(t){if(t&&t.trim()){ttsQ.push(t);pump()}}
function unshift(t){if(t&&t.trim()){ttsQ.unshift(t);pump()}}
function pump(){if(speakingNow||st.muted||!ttsQ.length)return;nextSpeak()}
function nextSpeak(){const t=ttsQ.shift();if(!t){drain();return}const ss=sentences(t);let i=0;const gen=++speakGen;speakingNow=true;setState("speaking");
 const step=()=>{if(gen!==speakGen)return;if(st.state!=="speaking"||st.muted){speakingNow=false;drain();return}if(i>=ss.length){speakingNow=false;drain();return pump()}
  const s=ss[i++].trim();if(!s)return step();showSpeak(s);speakOne(s,step,gen)};
 step()}
// One sentence's voice. useTts routes it through the console's /api/owner/voice/tts proxy to
// the owner's Kokoro upstream; ANY failure — unset upstream, an error answer, undecodable or
// empty audio — resolves false and the sentence takes speakLocal silently, so a TTS hiccup
// never goes quiet, never shows an error, and never stalls the queue. speakLocal is the
// slice-1 path verbatim: browser speechSynthesis only on the opted-in browser path, else the
// timed mock bubble.
let ttsCtx=null,ttsSrc=null,ttsAbort=null;
function speakOne(s,next,gen){
 const local=()=>{if(useBrowser&&window.speechSynthesis){const u=new SpeechSynthesisUtterance(s);u.rate=1.1;u.pitch=1;u.volume=1;
   const v=speechSynthesis.getVoices().find(v=>v.lang.startsWith("en")&&(v.name.includes("Google")||v.name.includes("Samantha")||v.name.includes("Natural")));if(v)u.voice=v;
   u.onend=()=>{if(gen!==speakGen)return;speakTimer=setTimeout(next,100)};u.onerror=()=>{if(gen!==speakGen)return;next()};speechSynthesis.speak(u)}
  else{speakTimer=setTimeout(next,Math.min(6000,Math.max(700,s.length*45)))}};
 if(!useTts)return local();
 ttsAbort?.abort();const ac=new AbortController();ttsAbort=ac;
 fetch("/api/owner/voice/tts",{method:"POST",signal:ac.signal,headers:{"Content-Type":"application/json","X-Fleet-Page":D.body.dataset.key||"",...win?.headers()},body:JSON.stringify({text:s})})
  .then(r=>{if(ttsAbort===ac)ttsAbort=null;return r.ok?r.arrayBuffer():Promise.reject(0)},e=>{if(ttsAbort===ac)ttsAbort=null;return Promise.reject(e)})
  .then(b=>(gen===speakGen&&st.state==="speaking"&&!st.muted&&b.byteLength)?playTts(b,gen):Promise.reject(0))
  .then(()=>true,()=>false)
  .then(ok=>{if(gen!==speakGen)return;if(st.state!=="speaking"||st.muted){speakingNow=false;drain();return}
   if(ok){speakTimer=setTimeout(next,100);return}local()})}
function ttsCtxGet(){ttsCtx??=new (window.AudioContext||window.webkitAudioContext)();if(ttsCtx.state==="suspended")ttsCtx.resume().catch(()=>{});return ttsCtx}
function playTts(buf,gen){return ttsCtxGet().decodeAudioData(buf).then(audio=>new Promise((res,rej)=>{
 if(gen!==speakGen||st.state!=="speaking"||st.muted)return rej(0);
 const src=ttsCtx.createBufferSource();src.buffer=audio;src.connect(ttsCtx.destination);ttsSrc=src;
 src.onended=()=>{if(ttsSrc===src)ttsSrc=null;res()};
 try{src.start()}catch(e){if(ttsSrc===src)ttsSrc=null;rej(e)}}))}
function drain(){E.reply.hidden=true;if(st.awaiting){setState("thinking");return}setState(rec?"listening":"idle")}
function showSpeak(s){E.reply.hidden=false;E.reply.textContent="";
 if(useBrowser||useTts)E.reply.append(el("span","","speaking: "),el("q","",s));
 else E.reply.append(el("span","","would speak: "),el("q","",s),el("small","","mock voice — set console.voice_browser_speech or console.voice_tts=kokoro for real speech"))}
// ContextOS interruptTTS: cancel, clear the queue, back to listening. The GPU path's in-flight
// fetch is aborted and its source stopped; speakGen makes whatever resolves late a no-op.
function haltSpeak(){speakGen++;clearTimeout(speakTimer);speakingNow=false;ttsQ.length=0;ttsAbort?.abort();ttsAbort=null;try{ttsSrc?.stop()}catch{}ttsSrc=null;if(useBrowser&&window.speechSynthesis)speechSynthesis.cancel()}
function interrupt(){haltSpeak();E.reply.hidden=true;setState(rec?"listening":"idle")}
// --- The utterance interface: start/stop/abort + onresult(transcript,isFinal) + onspeechstart/onend/onerror.
// MockRecognizer is the slice-1 default: scripted/synthetic text, no microphone, no cloud.
function startRecog(){if(rec||!ov||!st.open)return;const e=engine();rec=e==="stt"?sttRecog():e==="browser"?browserRecog():mockRecog();rec.onresult=onResult;rec.onspeechstart=onSpeechStart;
 // onerror's second arg marks a fatal engine error: surface it and drop the recognizer so
 // the UI idles cleanly and the next tap starts a fresh attempt (no restart loop, no wedge).
 rec.onerror=(m,fatal)=>{sayErr(m);if(fatal)killRecog()};rec.start();setState("listening")}
function killRecog(){if(rec){try{rec.abort?.()}catch{}rec=null}if(st.state==="listening")setState("idle")}
// ContextOS onspeechstart/onaudiostart: a voice starting while the seat "speaks" barges in;
// either way the owner is being heard, so the state goes listening.
function onSpeechStart(){if(speakingNow)interrupt();else setState("listening")}
function onResult(text,final){st.transcript=text;paint();if(final)onFinal(text)}
function mockRecog(){let live="";return{onresult:null,onspeechstart:null,onend:null,onerror:null,
 start(){},stop(){live=""},abort(){live=""},
 // The demo's voice: chips and the demo input call say(). A new utterance while the seat's
 // reply is "speaking" is the barge-in (recognition.onspeechstart's job on the browser path).
 say(t){if(!this.onresult)return;if(speakingNow)this.onspeechstart?.();this.onresult(t,false);live=t;setTimeout(()=>{if(live===t)this.onresult(t,true)},350)},
 finish(){if(live){const t=live;live="";this.onresult(t,true)}}}}
function browserRecog(){const SR=window.SpeechRecognition||window.webkitSpeechRecognition;const r=new SR();r.continuous=true;r.interimResults=true;r.lang="en-US";
 // api.running tracks the engine itself (the SR object exposes no such flag): start() is a
 // guarded no-op while it runs, so setState("listening") can revive a session the browser
 // dropped (e.g. audio-focus loss during TTS) without double-starting a live one.
 const api={onresult:null,onspeechstart:null,onend:null,onerror:null,live:false,running:false,
  start(){api.live=true;if(api.running)return;try{r.start();api.running=true}catch{}},
  stop(){api.live=false;api.running=false;try{r.stop()}catch{}},
  abort(){api.live=false;api.running=false;try{r.abort()}catch{}}};
 r.onresult=e=>{const res=e.results[e.resultIndex];if(res)api.onresult?.(res[0].transcript,res.isFinal)};
 r.onspeechstart=()=>api.onspeechstart?.();
 r.onaudiostart=()=>{if(speakingNow)interrupt()};
 // ContextOS onend: restart while the call still listens (api.live is the isListeningRef).
 r.onend=()=>{api.running=false;if(api.live)try{r.start();api.running=true}catch{}};
 r.onerror=e=>{
  // no-speech/aborted are transient: onend's live-restart recovers them silently.
  if(e.error==="no-speech"||e.error==="aborted")return;
  // Fatal (not-allowed, audio-capture, network…): stop the onend restart loop, surface the
  // error, and flag it fatal so startRecog drops the engine instead of wedging the call.
  api.live=false;api.running=false;api.onerror?.("voice error: "+e.error,true)};
 return api}
let sttChain=Promise.resolve(),sttPending=0,sttPtt=false,sttAbort=null,sttGen=0;
const STT_SEG_MAX_MS=30000,STT_MIN_SEG_MS=250,STT_MIN_BLOB=64;
function sttRecog(){
 const gen=++sttGen;
 const api={onresult:null,onspeechstart:null,onend:null,onerror:null,live:false,running:false};
 const pendDurs=[];
 const ensure=()=>{if(!pipe?.stream)return;pipe.onSegment=onSeg;if(!pipe.rec||pipe.rec.state!=="recording")pipeStartCapture()};
 const cut=()=>{pendDurs.push(api.live&&heard?Date.now()-segStart:0);heard=false;clearTimeout(segTimer);pipeStopCapture()};
 let heard=false,segStart=0,segTimer=0;
 const onSeg=b=>{const d=pendDurs.shift()||0;if(!api.live||d&&d<STT_MIN_SEG_MS||b.size<STT_MIN_BLOB)return;sttSend(b,api,gen)};
 const rotate=()=>{if(!api.live)return;pendDurs.push(STT_SEG_MAX_MS);segStart=Date.now();clearTimeout(segTimer);segTimer=setTimeout(rotate,STT_SEG_MAX_MS);pipeStopCapture();ensure()};
 api.voice=act=>{if(!api.live)return;
  if(act){api.onspeechstart?.();if(!heard){heard=true;segStart=Date.now();segTimer=setTimeout(rotate,STT_SEG_MAX_MS)}ensure()}
  else if(heard)cut()};
 api.start=()=>{api.live=true;api.running=true;
  pipeInit().then(()=>{if(pipe)pipe.onSegment=onSeg;if(api.live&&!pipe?.stream)sttFail(api,gen,"no microphone")}).catch(()=>sttFail(api,gen,"no microphone"))};
 api.stop=()=>{api.live=false;api.running=false;heard=false;clearTimeout(segTimer);cut()};
 api.abort=()=>{api.live=false;api.running=false;heard=false;clearTimeout(segTimer);cut();if(pipe&&pipe.onSegment===onSeg)pipe.onSegment=null;sttAbort?.abort();sttAbort=null};
 return api}
function sttSend(blob,api,gen){
 sttPending++;
 const work=()=>sttPost(blob).then(t=>{
  try{if(t&&api.live&&gen===sttGen)api.onresult?.(t,true)}finally{sttPending--;sttMaybeFlush()}},
  ()=>{sttPending--;sttMaybeFlush();sttFail(api,gen,"transcription offline")});
 sttChain=sttChain.then(work,work)}
function sttPost(blob){
 const ac=new AbortController();sttAbort=ac;
 return fetch("/api/owner/voice/stt",{method:"POST",signal:ac.signal,headers:{"Content-Type":blob.type||"audio/mp4","X-Fleet-Page":D.body.dataset.key||"",...win?.headers()},body:blob})
  .then(r=>{if(sttAbort===ac)sttAbort=null;return r.ok?r.json():Promise.reject(0)},e=>{if(sttAbort===ac)sttAbort=null;return Promise.reject(e)})
  .then(a=>typeof a?.transcript==="string"?a.transcript.trim():"",()=>{throw 0})}
// A dead proxy hands the call to the local engine once: say so, drop the STT recognizer, and
// start whatever engine() now names — browser speech when console.voice_browser_speech
// opted in, else the demo recognizer. Guarded on live+gen so an abort during close or an
// already-latched failure stays silent.
function sttFail(api,gen,why){
 if(!api.live||gen!==sttGen||sttDead)return;
 sttDead=true;
 const fb=engine()==="browser"?"browser speech":"the demo voice";
 sayErr("transcription offline — "+fb+" took over");
 killRecog();
 if(st.open)startRecog();
 if(E.demo)E.demo.hidden=engine()!=="mock"}
// A PTT release is the send: once the recorder's last segment has settled (sttPending back
// to zero) the accumulated draft+transcript goes to the DM write — the same flush the
// browser path's pttFinish does synchronously.
function sttMaybeFlush(){if(!sttPtt||sttPending!==0||!st.open)return;sttPtt=false;
 const m=((st.draft?st.draft+" ":"")+st.transcript).trim();if(!m)return;st.draft="";st.transcript="";paint();sendDM(m)}
function onFinal(text){const seg=text.toLowerCase().trim();const base=seg.replace(/[.!?…,;\s]+$/,"");st.draft=st.draft?st.draft+" "+text:text;
 if(CANCEL.some(c=>base===c)){st.draft="";st.transcript="";paint();return}
 if(SEND_RE.test(seg)){
  const msg=st.draft.replace(SEND_STRIP,"").replace(/[\s,;:]+$/,"").trim();
  st.draft="";st.transcript="";paint();if(msg)sendDM(msg);return}
 if(STOP.some(c=>base===c)){interrupt();st.draft="";st.transcript="";paint();return}
 if(REPEAT.some(c=>base===c)){const last=lastReply();if(last)unshift(last);st.draft="";st.transcript="";paint();return}
 if(autoSend&&(/[.!?]$/.test(seg)||seg.length>50||st.draft.length>50)){const msg=st.draft.trim();st.draft="";st.transcript="";paint();if(msg)sendDM(msg);return}
 st.transcript="";paint()}
// --- Send path: the room's own write, same headers console_chat.js uses (POST /api/owner/dm).
async function sendDM(text){const seat=seatName();if(!seat)return;if(!speakingNow)setState("processing");
 // A failed send must not eat the dictated draft: hand it back (ahead of anything
 // dictated while the POST was in flight) so the bubble offers it for retry.
 const fail=m=>{st.draft=st.draft?text+" "+st.draft:text;paint();sayErr(m);setState(speakingNow?"speaking":rec?"listening":"idle")};
 try{const r=await fetch("/api/owner/dm",{method:"POST",headers:{"Content-Type":"application/json","X-Fleet-Page":D.body.dataset.key||"",...win?.headers()},body:JSON.stringify({seat,text})});
  const a=await r.json().catch(()=>({error:"the console answered "+r.status}));
  if(!r.ok||a.error){fail(a.error||("the console answered "+r.status));return}
  // awaiting clears when a speakable seat article newer than the one standing at send time lands (scan).
  st.awaitKey=(()=>{const a=seatArts().filter(a=>speakable(replyText(a)));return a.length?keyOf(a[a.length-1]):""})();st.awaiting=true;
  if(!speakingNow)setState("thinking")}catch{fail("no answer from the console")}}
// --- Reply detection: the seat's own articles in #rows — direct children only (auto-folded
// rows live inside details.auto), never .mine, author cell equal to the seat. Keyed by
// data-id so a redraw never re-speaks; "thinking" clears when a fresh one lands.
function whoOf(a){return a.querySelector(".meta b")?.textContent.trim()||""}
function replyText(a){const t=a.querySelector(".txt");if(!t)return"";const c=t.cloneNode(true);c.querySelectorAll(".foreign-badge,.rx,.whole").forEach(n=>n.remove());return c.textContent.trim()}
function keyOf(a){return a.dataset.id||replyText(a)}
function seatArts(){const r=$("#rows");if(!r)return[];const seat=seatName();return[...r.children].filter(a=>a.tagName==="ARTICLE"&&!a.classList.contains("mine")&&whoOf(a)===seat&&a.querySelector(".txt"))}
// Slice-4: only conversational rows may be spoken or replayed. Bracketed status/hook/
// dispatch rows ("[task-released] …", "[from fleet] …"), emoji/symbol-led alerts
// ("📢 …", "⚠️ …"), and JSON payloads are console noise — they must never reach TTS,
// never clear "thinking", and never hijack "repeat".
function speakable(t){const s=(t||"").trim();if(!s||s.startsWith("["))return false;
 if(/^\p{Extended_Pictographic}/u.test(s))return false;
 if(s.startsWith("{")&&s.endsWith("}")){try{JSON.parse(s);return false}catch{}}
 return true}
function lastReply(){const arts=seatArts().filter(a=>speakable(replyText(a)));return arts.length?replyText(arts[arts.length-1]):""}
function scan(open){const arts=seatArts();if(!arts.length)return;
 if(open){const talk=arts.filter(a=>speakable(replyText(a)));const newest=talk[talk.length-1];
  if(newest&&keyOf(newest)!==st.awaitKey)st.awaiting=false;
  arts.forEach(a=>st.seen.add(keyOf(a)));
  if(newest){const t=replyText(newest);if(t)enqueue(t)}return}
 const fresh=arts.filter(a=>!st.seen.has(keyOf(a)));fresh.forEach(a=>st.seen.add(keyOf(a)));
 const said=fresh.filter(a=>speakable(replyText(a)));if(!said.length)return;st.awaiting=false;
 said.forEach(a=>{const t=replyText(a);if(t)enqueue(t)})}
// --- Audio: the ported energy VAD + AnalyserNode meter (audio-pipeline.ts): fftSize 256 meter,
// RMS threshold .01 with 300ms debounce, AudioWorklet preferred / ScriptProcessor fallback,
// getUserMedia echoCancellation+noiseSuppression+AGC 16kHz mono. No mic -> CSS state-pulse.
function meterTick(){if(!meterOn||!pipe?.analyser)return;const d=new Uint8Array(pipe.analyser.frequencyBinCount);pipe.analyser.getByteFrequencyData(d);st.level=d.reduce((a,b)=>a+b,0)/d.length/255;paint();requestAnimationFrame(meterTick)}
async function pipeInit(){pipe??={};if(pipe.stream)return;
 try{pipe.stream=await navigator.mediaDevices.getUserMedia({audio:{echoCancellation:true,noiseSuppression:true,autoGainControl:true,sampleRate:16000,channelCount:1}})}catch{ov?.classList.add("nometer");return}
 const AC=window.AudioContext||window.webkitAudioContext;if(!AC){pipe.stream.getTracks().forEach(t=>t.stop());pipe.stream=null;ov?.classList.add("nometer");return}
 pipe.ctx=new AC();if(pipe.ctx.state==="suspended")await pipe.ctx.resume().catch(()=>{});
 pipe.analyser=pipe.ctx.createAnalyser();pipe.analyser.fftSize=256;pipe.analyser.smoothingTimeConstant=0.8;
 pipe.src=pipe.ctx.createMediaStreamSource(pipe.stream);pipe.src.connect(pipe.analyser);ov?.classList.remove("nometer");
 pipe.onVoice=act=>{if(act&&(speakingNow||st.state==="speaking"))interrupt();rec?.voice?.(act)};
 if(window.AudioWorkletNode){try{await workletVAD();return}catch{}}
 scriptVAD()}
async function workletVAD(){const code='class V extends AudioWorkletProcessor{constructor(o){super();this.v=false;this.t=0;this.th=o.processorOptions&&o.processorOptions.threshold||.01;this.db=o.processorOptions&&o.processorOptions.debounceMs||300}process(i,o){const c=i[0]&&i[0][0];if(c&&c.length){let s=0;for(let j=0;j<c.length;j++)s+=c[j]*c[j];const a=Math.sqrt(s/c.length)>this.th;const n=Date.now();if(a!==this.v&&n-this.t>this.db){this.v=a;this.t=n;this.port.postMessage({type:"vad",active:a})}}const out=o[0]&&o[0][0];if(out)out.fill(0);return true}}registerProcessor("vad-processor",V)';
 const url=URL.createObjectURL(new Blob([code],{type:"application/javascript"}));
 try{await pipe.ctx.audioWorklet.addModule(url)}finally{URL.revokeObjectURL(url)}
 pipe.proc=new AudioWorkletNode(pipe.ctx,"vad-processor",{numberOfInputs:1,numberOfOutputs:1,processorOptions:{threshold:.01,debounceMs:300}});
 pipe.proc.port.onmessage=e=>{if(e.data.type==="vad")pipe.onVoice?.(e.data.active)};pipe.analyser.connect(pipe.proc);pipe.proc.connect(pipe.ctx.destination)}
function scriptVAD(){pipe.proc=pipe.ctx.createScriptProcessor(4096,1,1);pipe.vad=false;pipe.last=0;
 pipe.proc.onaudioprocess=e=>{const inp=e.inputBuffer.getChannelData(0);let s=0;for(let i=0;i<inp.length;i++)s+=inp[i]*inp[i];const act=Math.sqrt(s/inp.length)>.01;const now=Date.now();if(act!==pipe.vad&&now-pipe.last>300){pipe.vad=act;pipe.last=now;pipe.onVoice?.(act)}e.outputBuffer.getChannelData(0).fill(0)};
 pipe.analyser.connect(pipe.proc);pipe.proc.connect(pipe.ctx.destination)}
function pipeStartCapture(){try{if(pipe?.rec?.state==="recording")pipe.rec.stop()}catch{}
 const rec=(()=>{try{return new MediaRecorder(pipe.stream,{mimeType:"audio/mp4"})}catch{try{return new MediaRecorder(pipe.stream)}catch{return null}}})();
 pipe.rec=rec;
 if(rec){const chunks=[];const mime=rec.mimeType||"audio/mp4";
  rec.ondataavailable=e=>e.data.size&&chunks.push(e.data);
  rec.onstop=()=>{const b=new Blob(chunks,{type:mime});st.lastBlob=b;if(pipe.rec===rec)pipe.rec=null;pipe.onSegment?.(b);const f=pipe.stopBlob;pipe.stopBlob=null;f?.(b)};
  try{rec.start()}catch{pipe.rec=null}}}
// Resolves with the finished segment's blob (null when nothing was recording), after its
// onstop has run — so a caller that flushes on release sees the segment already queued.
// A second stop before the first's onstop lands resolves the first waiter with null rather
// than leaving it hanging; its segment still reaches pipe.onSegment either way.
function pipeStopCapture(){const r=pipe?.rec;if(!r||r.state!=="recording"){if(pipe)pipe.rec=null;return Promise.resolve(null)}
 return new Promise(res=>{const old=pipe.stopBlob;pipe.stopBlob=null;old?.(null);pipe.stopBlob=res;try{r.stop()}catch{pipe.stopBlob=null;res(null)}})}
function pipeDestroy(){meterOn=false;pipeStopCapture();pipe?.stream?.getTracks().forEach(t=>t.stop());try{pipe?.proc?.disconnect()}catch{}try{pipe?.analyser?.disconnect()}catch{}try{pipe?.src?.disconnect()}catch{}pipe?.ctx?.close().catch(()=>{});pipe=null;st.level=0;ov?.classList.add("nometer")}
// --- Overlay DOM.
const DEMO=["what are you working on","status update","read that again","say that once more","stop","send"];
function build(){ov=el("div","voverlay");ov.hidden=true;
 E.close=el("button","vclose");E.close.innerHTML=ICON.x;E.close.type="button";E.close.setAttribute("aria-label","End voice call");E.close.onclick=close;
 E.status=el("div","vstatus");E.dot=el("i","vdot");E.state=el("span","","Ready");E.status.append(E.dot,E.state);
 E.stage=el("div","vstage");E.circle=el("div","vcircle");E.circle.innerHTML=ICON.phone;
 E.bubble=el("div","vbubble");E.bubble.hidden=true;E.reply=el("div","vreply");E.reply.hidden=true;E.help=el("div","vhelp","");
 E.stage.append(E.circle,E.bubble,E.reply,E.help);
 E.err=el("div","verr");E.err.hidden=true;
 E.demo=el("div","vdemo");E.demo.hidden=true;E.chips=el("div","vchips");DEMO.forEach(t=>{const c=el("button","vchip",t);c.type="button";c.onclick=()=>rec?.say(t);E.chips.append(c)});
 E.din=el("div","vdemoin");const inp=el("input");inp.placeholder="Type what you'd say…";inp.setAttribute("aria-label","Type what you'd say");inp.maxLength=500;
 const sayb=el("button","","Say");sayb.type="button";sayb.onclick=()=>{const t=inp.value.trim();if(t){inp.value="";rec?.say(t)}};
 inp.onkeydown=e=>{if(e.key==="Enter")sayb.click()};E.din.append(inp,sayb);E.demo.append(E.chips,E.din);
 E.bar=el("div","vbar");
 E.mute=el("button","vbtn");E.mute.type="button";E.mute.title="Mute voice";E.mute.setAttribute("aria-label","Mute voice");E.mute.onclick=()=>{if(!st.muted){st.muted=true;haltSpeak();drain()}else{st.muted=false;paint();pump()}};
 E.main=el("button","vbtn vmain");E.main.type="button";E.main.title="Talk or send";E.main.setAttribute("aria-label","Talk or send");
 E.main.addEventListener("pointerdown",()=>{pttHold=true;pttActive=false;suppressClick=false;clearTimeout(pttT);pttT=setTimeout(()=>{pttHold=false;if(!st.open)return;pttActive=true;suppressClick=true;pttBegin()},300)});
 // pointerup keeps suppressClick armed for the trailing click it produces; pointerleave/
 // pointercancel produce no click, so the suppression is released with the capture instead
 // of swallowing the owner's next tap. pttActive separates hold ownership from click suppression
 // so pointerup followed by pointerleave never fires pttFinish() twice.
 const pttEnd=()=>{clearTimeout(pttT);if(pttHold){pttHold=false;return}if(pttActive){pttActive=false;pttFinish()}};
 const pttAbort=()=>{clearTimeout(pttT);if(pttHold){pttHold=false;return}suppressClick=false;if(pttActive){pttActive=false;pttFinish()}};
 E.main.addEventListener("pointerup",pttEnd);E.main.addEventListener("pointercancel",pttAbort);E.main.addEventListener("pointerleave",pttAbort);
 E.main.onclick=()=>{if(suppressClick){suppressClick=false;return}mainAction()};
 E.end=el("button","vbtn");E.end.type="button";E.end.innerHTML=ICON.phoneoff;E.end.title="End call";E.end.setAttribute("aria-label","End call");E.end.onclick=close;
 E.bar.append(E.mute,E.main,E.end);
 ov.append(E.close,E.status,E.stage,E.err,E.demo,E.bar);D.body.append(ov);
 ov.addEventListener("click",e=>{if(e.target===ov)close()})}
function pttBegin(){if(speakingNow||st.state==="speaking")interrupt();startRecog();pipeInit().then(()=>{if(pipe?.stream)pipeStartCapture()}).catch(()=>{});setState("listening")}
// Releasing a hold-to-talk talk button sends what was captured: the browser path hands
// the accumulated draft+transcript to the DM write directly (PTT release IS the send);
// the mock path replays the demo input through the scripted recognizer as before.
function pttFinish(){const e=engine();
 // The parakeet path: release arms the flush, stops the recorder, and sends the accumulated
 // draft once the last segment's transcription has settled (sttMaybeFlush waits on
 // sttPending). A PTT tail with no VAD edge still posts — pipe.onSegment was armed at start.
 if(e==="stt"){sttPtt=true;pipeStopCapture().then(()=>sttMaybeFlush());return}
 pipeStopCapture();
 // The mock path replays the demo input through the scripted recognizer; the browser path
 // hands the accumulated draft+transcript to the DM write directly (PTT release IS the send).
 if(e==="mock"){const inp=E.din?.querySelector("input");const t=inp?.value.trim();if(t){inp.value="";rec?.say(t)}return}
 const t=((st.draft?st.draft+" ":"")+st.transcript).trim();if(t){st.draft="";st.transcript="";paint();sendDM(t)}}
// A tap while the seat speaks is a barge-in (empty draft); with a draft it sends, as before.
function mainAction(){const t=((st.draft?st.draft+" ":"")+st.transcript).trim();if(t){st.draft="";st.transcript="";paint();sendDM(t);return}if(speakingNow||st.state==="speaking"){interrupt();startRecog();return}if(st.state==="listening")killRecog();else startRecog()}
function open(){if(!ov)build();E.bar.hidden=false;sttDead=false;if(useBrowser&&!browserOK()&&engine()!=="stt"){fallback();return}if(useTts)try{ttsCtxGet()}catch{}ov.hidden=false;st.open=true;E.demo.hidden=engine()!=="mock";startRecog();scan(true);pipeInit().then(()=>{if(pipe?.analyser){meterOn=true;meterTick()}}).catch(()=>ov.classList.add("nometer"));if(!speakingNow)setState(st.awaiting?"thinking":"listening")}
function fallback(){if(!ov)build();ov.hidden=false;st.open=true;
 E.stage.replaceChildren();const f=el("div","vfb");f.append(el("h2","","This browser can't do voice chat"),el("p","","It has no speech recognition or synthesis, and fleet never falls back to a cloud voice for a private DM. The demo path is synthetic: reload with ?voice_mock=1, or turn console.voice_browser_speech off. With console.voice_stt=parakeet the mic still records segments for the console's transcription proxy — nothing leaves the page except through it."));
 const acts=el("div","vfbacts");const go=el("button","go","Use demo mode");go.type="button";go.onclick=()=>{const u=new URL(location.href);u.searchParams.set("voice_mock","1");location.href=u.toString()};const end=el("button","end","End");end.type="button";end.onclick=close;acts.append(go,end);f.append(acts);E.stage.append(f);E.demo.hidden=true;E.bar.hidden=true;setState("idle")}
function close(){st.open=false;clearTimeout(pttT);pttHold=false;pttActive=false;suppressClick=false;sttPtt=false;haltSpeak();killRecog();pipeDestroy();if(E.reply)E.reply.hidden=true;if(ov)ov.hidden=true;st.state="idle";st.transcript="";st.draft="";paint()}
// --- Mount: the mic button in the composer, only where the page carries a writable DM lane.
function mount(){const f=$("form.post[data-write='dm'][data-seat]");const r=rm();if(!f||!r||!r.dataset.room?.startsWith("dm-")||!r.dataset.voice)return;if(f.querySelector(".vmic"))return;
 const b=el("button","vmic");b.type="button";b.title="Voice call";b.setAttribute("aria-label","Voice call");b.innerHTML=ICON.mic;b.onclick=()=>open();f.prepend(b)}
function boot(){if(!D.querySelector("link[href='/console_voice.css']")){const l=el("link");l.rel="stylesheet";l.href="/console_voice.css";D.head.append(l)}mount();on("swapped",()=>{mount();if(st.open)scan()});on("fleet:chat-drawn",()=>{if(st.open)scan()});on("keydown",e=>{if(e.key==="Escape"&&st.open)close()})}
if(rm()?.dataset.room?.startsWith("dm-")&&seatName())boot();
})();
