(()=>{
const D=document,$=(s,d=D)=>d.querySelector(s),el=(t,c,w="")=>Object.assign(D.createElement(t),{className:c,textContent:w});
const on=D.addEventListener.bind(D);
const rm=()=>$(".room[data-room]"),seatName=()=>$("form.post[data-write='dm']")?.dataset.seat||"";
const roomNames=()=>{const d=rm()?.dataset||{},seen=new Set(),out=[];
 for(const n of [seatName(),d.project||""]){
  const c=n.replace(/[^\x21-\x7e]/g,"").trim();if(c&&!seen.has(c.toLowerCase())){seen.add(c.toLowerCase());out.push(c)}}
 return out.slice(0,32).join(",")};
// The page carries the voice knobs on the room section (chat.rs controls -> room_pane data-voice).
let cfg={};try{cfg=JSON.parse(rm()?.dataset.voice||"{}")}catch{}
const rules=voiceRules({...cfg,her:"genies?"}),{forEar,pieces,noise,unsure,opusAsk,soundOf,heardOf,backTo}=rules;
const{AHEAD_MS,STT_REDEEM_MS,STT_MAX_REDEEM_MS,STT_WHOLE_MS,STT_SAID_MS,STT_EOT_WAIT_MS,STT_EOT_SEND_MS,STT_TURN_MAX_MS}=rules.numbers;
const mockForce=cfg.mock===true;
const useBrowser=cfg.browser_speech===true&&!mockForce;
const autoSend=cfg.auto_send!==false;
const useTts=cfg.tts==="kokoro";
const useStt=cfg.stt==="parakeet";
const useEot=cfg.eot===true;
const OFFLINE="transcription offline";
let sttDead="";
const engine=()=>cfg.stt==="none"?"none":mockForce?"mock":useStt&&!sttDead?"stt":useBrowser&&browserOK()?"browser":"none";
// Words can be typed on these two; only "mock" (tests) has the demo chips.
const typed=()=>engine()==="mock"||engine()==="none";
const offWhy=()=>cfg.stt==="none"?"Voice is turned off. Type instead.":useStt&&sttDead?sttDead===OFFLINE?"Voice is not reachable now. Type instead.":sttDead+": type your words.":useBrowser?"This browser cannot hear you. Type instead.":"Voice is not set up yet. Type instead.";
const browserOK=()=>!!(window.SpeechRecognition||window.webkitSpeechRecognition)&&!!window.speechSynthesis;
const st={state:"idle",transcript:"",draft:"",muted:false,level:0,open:false,awaiting:false,awaitKey:null,seen:new Set(),sounds:[]};
// The recordings the console keeps of the pieces whose words stand in the draft, a list for each piece. They go with the words, and
// words that were not said to the voice take their sound along. A piece without words, and one that failed, is in none.
const takeSounds=()=>st.sounds.splice(0).flat();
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
const LABEL={idle:"Ready",listening:"Listening…",speaking:"Speaking…",processing:"Got it.",thinking:"Thinking…"};
const WEAK_MS=3000;let gotAt=0,gotT=0;
// It is not said to listen before sound comes in: his first words went into nothing.
const opening=()=>engine()==="stt"&&!pipe?.on&&!pipe?.denied,OPENING="Opening the microphone…";
function stateLine(){if(!ov)return;const s=st.state,hears=s==="listening",got=s==="processing"||hears&&!micGone&&sttPending>0&&!rec?.busy?.();
 if(!got){gotAt=0;clearTimeout(gotT)}else if(!gotAt){gotAt=Date.now();gotT=setTimeout(stateLine,WEAK_MS)}
 E.state.textContent=got?Date.now()-gotAt<WEAK_MS?LABEL.processing:"Sending, weak line.":hears&&micGone?"Not listening":hears&&engine()==="none"?"Ready":hears&&opening()?OPENING:LABEL[s]||s}
function setState(s){st.state=s;if(!ov)return;ov.dataset.vstate=s;stateLine();
 // Returning to listening must revive a recognition the engine dropped mid-call (mobile
 // audio-focus loss during TTS): api.start() is a guarded no-op while it still runs.
 if(s==="listening"&&!hushed&&!micGone)rec?.start?.();paint()}
// A button filled again under a finger gets no click.
const put=(e,h)=>{if(e.i!==h)e.innerHTML=e.i=h};
function paint(){if(!ov)return;const has=!!(st.transcript||st.draft),off=engine()==="none";E.bubble.hidden=!has;if(has)E.bubble.textContent='"'+((st.draft?st.draft+" ":"")+st.transcript).trim()+'"';
 E.main.className="vbtn vmain "+(has?"send":st.state==="listening"&&!off?"listening":"idle");put(E.main,has||off?ICON.send:st.state==="listening"?ICON.micoff:ICON.mic);
 E.mute.classList.toggle("off",st.muted);put(E.mute,st.muted?ICON.volx:ICON.vol);E.circle.style.setProperty("--vl",st.level.toFixed(3));
 put(E.circle,st.state==="speaking"?ICON.vol:st.state==="listening"&&!off?ICON.mic:ICON.phone);
 E.help.textContent=line.down?"No line. Your words are kept.":micGone?"The microphone was taken away. I listen again when it is back.":st.state==="speaking"?(hushed?"Speaking… tap to interrupt":"Speaking… start talking to interrupt"):st.state==="thinking"?"Thinking… the seat replies in its own time (15–90s is normal)":st.state==="processing"?"Sending…":has?"Tap the green button to send":off?offWhy():st.state==="listening"?opening()?OPENING:(engine()==="mock"?"Listening… type an utterance below, or hold the mic":"Listening… tap when done"):"Tap the mic to start"}
function sayErr(m,ms=4000){E.err.textContent=m;E.err.hidden=false;clearTimeout(errT);errT=setTimeout(()=>E.err.hidden=true,ms)}
const ttsQ=[];
const silent=cfg.tts==="none"||(!useTts&&!mockForce&&!(useBrowser&&window.speechSynthesis));
function showText(t){E.reply.hidden=false;E.reply.append(el("div","",t));setState(st.awaiting?"thinking":rec?"listening":"idle")}
function enqueue(t,key,reply){if(t&&t.trim()){if(t!==STILL&&!cfg.no_answers?.includes(t.trim()))heard();if(silent)return showText(t);ttsQ.push({t,key,reply:reply||""});pump()}}
function unshift(t){if(t&&t.trim()){if(silent){E.reply.textContent="";return showText(t)}ttsQ.unshift({t,key:"",reply:""});pump()}}
// The last answer he heard, or cut short himself, per seat and on this device: opening the call does not speak it again.
let speakKey="",speakReply="",speakText="";
const cutReplies=new Set();
// Her answer to a sentence that asked nothing is not read out once he has said more; it stands on the page. All else is read.
const stale=new Set(),PLAIN=/^\s*(?:i|we|my|our|it|that|this|there|thanks|thank you|okay|ok|yes|yeah|no|well|so)\b(?!.*\b(?:want|need|like|wonder|please|you|what|how|when|where|who|why|which|tell|show|give|check)\b)[^?]*$/i;let lastAsk="";
const heardKey=()=>"fleet.voice.heard."+seatName();
function wasHeard(k){try{const h=localStorage.getItem(heardKey())||"";return h===k||h.split(" ").includes(k)}catch{return false}} // or a list: the program of a phone call names all that stood there when it began
const callPost=(body,how)=>fetch("/api/owner/voice/call",{method:"POST",headers:{"Content-Type":"application/json","X-Fleet-Page":D.body.dataset.key||"",...win?.headers()},body:JSON.stringify({seat:seatName(),...body}),...how});
function voiceCall(body){if(!cfg.calls)return;try{callPost(body,{keepalive:true}).catch(()=>{})}catch{}}
// How many answers of other agents are still on their way to this call (out), how many turns of his the voice has not decided on
// (turns), and how long ago he said something to her that wants no answer (said_ms); none known within 3 s counts as none.
async function stillOut(){const no=new AbortController(),t=setTimeout(()=>no.abort(),3000);try{return await(await callPost({event:"quiet"},{signal:no.signal})).json()}catch{return{}}finally{clearTimeout(t)}}
function markHeard(sent){if(speakKey){try{localStorage.setItem(heardKey(),speakKey)}catch{}if(sent!==false)voiceCall({event:"heard",row_id:speakKey})}speakKey="";speakReply=""}
// Contract §4: never start a returning answer while he is in the middle of a sentence (rec.busy()) or while offline (line.down).
function pump(){if(speakingNow||st.muted||line.down||!ttsQ.length||rec?.busy?.()||lastAsk&&ttsQ[0].reply===lastAsk&&rec?.owes?.())return;nextSpeak()}
function nextSpeak(){const q=ttsQ.shift();if(!q){drain();return}const t=speakText=q.t;speakKey=q.key;speakReply=q.reply||"";const ss=pieces(t);let i=0,played=true;const gen=++speakGen;saidOf=["",""];speakingNow=true;snd.at=Date.now();micHush();setState("speaking");
 // What would sound after this sentence: the rest of this reply, else the first of the next one queued.
 const after=()=>[...ss.slice(i),...pieces(ttsQ[0]?.t||"")].map(x=>x.trim()).find(Boolean);
 // A sentence that never sounded leaves its answer unheard. When the line took it, the rest of the answer waits for the line.
 const unplayed=byLine=>{if(!byLine){if(played)tone(330);return played=false}
  speakGen++;speakingNow=false;speakKey="";speakReply="";dropAhead();ttsQ.unshift({t:ss.slice(i-1).join(" "),key:q.key,reply:q.reply||""});drain();pump()};
 const step=()=>{if(gen!==speakGen)return;if(st.state!=="speaking"||st.muted){speakingNow=false;dropAhead();drain();return}if(i>=ss.length){speakingNow=false;if(played)markHeard();else{speakKey="";speakReply=""}drain();return pump()}
  const s=ss[i++].trim();if(!s)return step();saidOf=[saidOf.join(" ").trim(),s];showSpeak(s);speakOne(s,step,gen,after,unplayed)};
 step()}
// One sentence's voice. useTts routes it through the console's /api/owner/voice/tts proxy to
// the owner's Kokoro upstream; a refusal — unset upstream, an error answer, undecodable or
// empty audio — gives the sentence to speakLocal and never stalls the queue, and no answer at
// all makes the rest of the reply wait for the line (unplayed). speakLocal is the
// slice-1 path verbatim: browser speechSynthesis only on the opted-in browser path, else the
// timed mock bubble.
let ttsCtx=null,ttsNow=null,ttsAbort=null,ttsAhead=null;
// The pieces of this answer that have sounded, and the one that sounds. held: his first sound stopped her, and nothing begins until it is let go.
let saidOf=["",""],held=null;
function holdVoice(){if(held||!speakingNow)return;held={};held.p=new Promise(go=>{held.go=go});ttsNow?.pause();if(useBrowser&&!useTts&&!ANDROID)window.speechSynthesis?.pause?.()}
function letGo(){const h=held;if(!h)return false;held=null;h.go();if(useBrowser&&!useTts&&!ANDROID)window.speechSynthesis?.resume?.();return true}
function goOnVoice(){if(letGo())ttsNow?.play()}
function heardSoFar(){const[done,s]=saidOf,at=ttsNow?.at()??0,of=ttsNow?.of??0;return{heard:(done+" "+heardOf(s,at,of)).trim(),played_ms:Math.round(at*1000),piece_ms:Math.round(of*1000)}}
// While a sentence sounds, the next one is already asked for, one ahead and never more: the speech server takes
// seconds a sentence. It carries its own abort, and haltSpeak drops it.
// The silence that ends his turn has to be waited out in any case, so the answer is made inside it: after AHEAD_MS of it
// (console.voice_ahead_ms, 0: never) what he said is transcribed, the front says what it would answer, and that sentence's
// sound is fetched. Nothing is shown, sent or played from here: his turn takes the words when it is cut, the front takes the
// text when they are sent, and speakOne takes the sound when that sentence stands in the room. He goes on: dropTry.
let ahead=null,tryNo=0;
const ASKS=/\?\s*$|^\s*(?:what|how|when|where|who|why|which|is|are|do|does|did|can|could|will|would)\b/i,HANGING=/\b(?:the|an?|and|or|but|if|then|my|your|whether|because|(?:\w+[^\w.!?]+){2}how (?:many|much|long))\W*$/i,OPEN=/\b(?:that|is|are|on|in|at|to|for|of|with|so)[^\w?]*$/i;
const SWITCH=/^\s*(?:(?:(?:turn|switch) )?(?:the )?grinch (?:on|off)|(?:turn|switch) (?:on|off) (?:the )?grinch|be (?:gentle|challenging|plain))(?:,? please)?[\s.!?]*$/i;
const askFront=text=>callPost({event:"try",no:tryNo=Math.max(tryNo+1,Date.now()),text}).then(good("json"));
function tryAhead(turn,blob,meta){
 const a=ahead={turn,ac:null,asked:false,sound:null};
 a.heard=sttPost(blob,meta,a).then(async t=>{await turn.judge;if(ahead!==a)return t; // what the words mean hangs on the judge's answer, which may come after them
  let[cmd,words]=t&&!noise(t,meta.speech_ms)?grammar(st.draft,t):["none",""],text=words.trim();
  const sw=SWITCH.test(text),hangs=HANGING.test(text),open=!sw&&OPEN.test(text),bare=!/[.!?]$/.test(text)&&!cmd,ended=turn.eotYes&&!cmd;
  let word=null;a.asks=ended;
  if(text&&!hangs&&(turn.eotExtended||ended)){
   word=sw?Promise.resolve(true):Promise.race([callPost({event:"whole",text:text.replace(/[.!?\s]+$/,"")}).then(good("json")).then(r=>r.whole),new Promise(go=>setTimeout(go,STT_EOT_WAIT_MS))]).catch(()=>{});
   word.then(w=>{a.whole=w===true&&(sw||ASKS.test(text)?STT_WHOLE_MS:STT_SAID_MS)});
   if(bare&&await word){t=t.trim()+".";text+=".";if(ahead!==a)return t}}
  if(!ended)a.hanging=hangs||open;
  if(text&&(cmd==="send"||!cmd&&autoSend&&(/[.!?]$/.test(text)||text.length>50))){a.asked=true;
   askFront(text).then(r=>{if(ahead!==a||!r.say||!useTts||st.muted)return;const s=pieces(r.say)[0].trim();if(s)a.sound=askTts(s)},()=>{})}
  // A yes that comes after the cut still sends at once, unless he has gone on since.
  if(ended){const w=await word;a.hanging=hangs||w===false||open&&w!==true;a.asks=false;turn.yes=ahead===a&&!a.hanging}
  return t});
 a.heard.catch(()=>{a.hanging??=false})}
// Its transcription runs to its end: the console keeps that sound too, and only the answer names it.
function dropTry(){const a=ahead;if(!a)return;ahead=null;a.dropped=true;a.sound?.ac.abort();if(a.asked)askFront("").catch(()=>{})}
function askTts(s){const ac=new AbortController();
 const bytes=reach("/api/owner/voice/tts",ac,{method:"POST",headers:{"Content-Type":"application/json","X-Fleet-Page":D.body.dataset.key||"",...win?.headers()},body:JSON.stringify({text:s})},good("arrayBuffer"));
 bytes.catch(()=>{});return{s,ac,bytes}}
function dropAhead(){ttsAhead?.ac.abort();ttsAhead=null}
function speakOne(s,next,gen,after,unplayed){
 const local=()=>{if(useBrowser&&window.speechSynthesis){const u=new SpeechSynthesisUtterance(s);u.rate=1.1;u.pitch=1;u.volume=1;
   const v=speechSynthesis.getVoices().find(v=>v.lang.startsWith("en")&&(v.name.includes("Google")||v.name.includes("Samantha")||v.name.includes("Natural")));if(v)u.voice=v;
   u.onend=()=>{if(gen!==speakGen)return;speakTimer=setTimeout(next,100)};u.onerror=()=>{if(gen!==speakGen)return;next()};speechSynthesis.speak(u)}
  else{speakTimer=setTimeout(next,Math.min(6000,Math.max(700,s.length*45)))}};
 if(!useTts)return local();
 ttsAbort?.abort();if(ttsAhead?.s!==s)dropAhead();
 const early=ahead?.sound;ahead=null;if(early&&early!==ttsAhead){if(early.s===s&&!ttsAhead)ttsAhead=early;else early.ac.abort()} // a sound that is not played leaves the speaker free
 const{ac,bytes}=ttsAhead||askTts(s);ttsAhead=null;ttsAbort=ac;
 const sounding=()=>{const n=after();if(n&&!ttsAhead)ttsAhead=askTts(n)};
 bytes.finally(()=>{if(ttsAbort===ac)ttsAbort=null})
  .then(b=>(gen===speakGen&&st.state==="speaking"&&!st.muted&&b.byteLength)?playTts(b,gen,sounding).catch(()=>Promise.reject(0)):Promise.reject(0))
  .then(()=>[true],e=>[false,typeof e!=="number"])
  .then(([ok,byLine])=>{if(gen!==speakGen)return;if(st.state!=="speaking"||st.muted){speakingNow=false;dropAhead();drain();return}
   if(ok){speakTimer=setTimeout(next,100);return}
   if(!useBrowser){unplayed(byLine);if(gen!==speakGen)return}
   local()})}
const LINE_ASK_MS=3000,LINE_WAIT_MS=20000,line={down:false,owes:false,back:null,go:null};
// One request of the call, read to its end. A status that is no success rejects with its number; no whole answer in time is the line.
const good=how=>r=>r.ok?r[how]():Promise.reject(r.status);
async function reach(path,ac,init,read,wait=LINE_WAIT_MS,api){let late=false;const t=setTimeout(()=>{late=true;ac.abort()},wait);
 try{return await read(await fetch(path,{...init,signal:ac.signal}))}
 catch(e){if(!api?.dropped&&(late||!(ac.signal.aborted||typeof e==="number"||e instanceof SyntaxError)))lineLost();throw e}
 finally{clearTimeout(t)}}
function tone(...hz){try{const c=ttsCtxGet();deafTill=Math.max(deafTill,Date.now()+hz.length*160+lag()+150);const g=c.createGain();g.gain.value=.25;g.connect(c.destination);
 hz.forEach((f,i)=>{const o=c.createOscillator();o.frequency.value=f;o.connect(g);o.start(c.currentTime+i*.16);o.stop(c.currentTime+i*.16+.14)})}catch{}}
function lineLost(){if(line.down)return;line.down=true;line.back=new Promise(go=>{line.go=go});if(st.open){tone(440,330);paint()}lineAsk()}
function lineAsk(){setTimeout(()=>{const ac=new AbortController(),t=setTimeout(()=>ac.abort(),8000);
 fetch("/console_voice.css",{cache:"no-store",signal:ac.signal}).then(r=>r.ok,()=>false).then(ok=>{clearTimeout(t);if(ok||!st.open&&!sttPending)lineBack(ok);else lineAsk()})},LINE_ASK_MS)}
async function lineBack(ok){
 // Words whose answer was lost on the way may stand in the room already: the room is read first, and they are not sent twice.
 try{if(ok&&typeof refresh==="function")await refresh()}catch{}
 for(const t of tried.splice(0))if(st.draft.startsWith(t.text)&&mineRows(t.text).some(k=>!t.had.has(k))){st.draft=st.draft.slice(t.text.length).trim();st.sounds=st.sounds.filter(s=>s!==t.sounds)}
 line.down=false;line.go();if(!st.open)return;
 tone(330,440);sayErr("The line is back.");
 if(line.owes&&autoSend){if(rec?.deferSend){rec.deferSend(sendDraft);rec.settle()}else sendDraft()}
 line.owes=false;paint();pump()}
function sendDraft(){const m=st.draft.trim();st.draft="";st.transcript="";paint();if(m)sendDM(m)}
const tried=[],mineRows=text=>laneRows().filter(a=>a.classList.contains("mine")&&replyText(a)===text).map(keyOf);
// --- Loudness. The voice arrives at about -26 dBFS: each sentence is lifted to cfg.tts_loudness_db (default -14
// dBFS RMS over its spoken parts) times his own choice for this device, with a limiter behind it so a peak never
// breaks. That choice, and Android's microphone below, are made in Settings (console_places.js) and read as each
// call begins.
const LOUD_DB=Number.isFinite(+cfg.tts_loudness_db)&&cfg.tts_loudness_db!=null?+cfg.tts_loudness_db:-14;
let loud=100,earMic=false;
function choices(){try{const v=+localStorage.getItem("fleet.voice.loud");loud=v>=10&&v<=200?v:100;earMic=localStorage.getItem("fleet.voice.earmic")==="1"}catch{}}
function speechGain(audio){const x=audio.getChannelData(0),w=Math.max(1,Math.round(audio.sampleRate/50)),e=[];
 for(let i=0;i<x.length;i+=w){let s=0;const n=Math.min(w,x.length-i);for(let j=0;j<n;j++)s+=x[i+j]*x[i+j];e.push(s/n)}
 const top=e.reduce((a,b)=>Math.max(a,b),0),on=e.filter(v=>v>top*.001);if(!top||!on.length)return 1;
 return Math.min(16,Math.max(.25,10**(LOUD_DB/20)/Math.sqrt(on.reduce((a,b)=>a+b,0)/on.length)))}
function louder(ctx,src,lift){const g=ctx.createGain(),lim=ctx.createDynamicsCompressor();
 lim.threshold.value=-6;lim.knee.value=0;lim.ratio.value=20;lim.attack.value=.002;lim.release.value=.12;
 g.gain.value=lift*loud/100;src.connect(g);g.connect(lim);lim.connect(ctx.destination)}
// A phone plays everything at its quiet call volume while a page holds the microphone with echo cancelling, so there the
// microphone rests while the seat speaks and he interrupts with a tap. A turn he is in the middle of is never cut for it.
// Android also fixes the volume a sound path belongs to when the path opens, so the voice opens a new one.
const PHONE=/Android|iPhone|iPad|iPod/i.test(navigator.userAgent),ANDROID=/Android/i.test(navigator.userAgent);
// Each time the microphone was shut or opened, Android moved the earbuds between their call link and their music
// link. So on Android one microphone and one sound context last the whole call, in a mode that never changes: the
// phone's own microphone without echo cancelling (no call mode, full volume), or, when he chose so in Settings,
// the earbuds' with it. While the seat speaks the page throws away what the microphone brings. false: as before.
const ONE=ANDROID&&useTts;
let hushed=false,hushT=0,buds=false,deafTill=0,micKind="",micSet={},micTop=0;
const lag=()=>Math.min(1000,(ttsCtx?.outputLatency||0)*1000);
function micHush(){clearTimeout(hushT);if(!PHONE||!useTts||hushed)return;if(ONE){hushed=true;micList();return}if(rec?.busy?.()||!pipe)return;hushed=true;pipeDestroy();if(ANDROID){ttsCtx?.close().catch(()=>{});ttsCtx=null}}
// The ears open when the last piece has been heard, which over Bluetooth is later than it was played; after a tap at once, or as
// soon as the phone's own speaker is still.
function micBack(ms){clearTimeout(hushT);if(!hushed)return;if(ONE)ms=ms?lag()+100:buds||earMic?0:150;
 hushT=setTimeout(()=>{if(!hushed||speakingNow||!st.open)return;hushed=false;if(D.hidden)return;rec?.clear?.();rec?.start?.();meterStart();paint()},ms)}
function meterStart(){pipeInit().then(()=>{if(pipe?.analyser){meterOn=true;meterTick()}}).catch(()=>ov?.classList.add("nometer"))}
function ttsCtxGet(){ttsCtx??=new (window.AudioContext||window.webkitAudioContext)();if(ttsCtx.state==="suspended")ttsCtx.resume().catch(()=>{});return ttsCtx}
// What only his phone can tell, per answer and in numbers: ms to the first sound, how far behind the sound path runs then and a
// second later, how loud he came in, how often the microphone was taken and told of, and what kind of microphone it is.
const snd={at:0,gen:0,tones:0,taken:0};
function soundNote(){if(snd.gen===speakGen)return;snd.gen=speakGen;const row_id=speakKey,first_ms=Date.now()-snd.at,lat_ms=Math.round(lag()),{tones,taken}=snd,mic_db=micTop?Math.round(10*Math.log10(micTop)):null;
 snd.tones=snd.taken=micTop=0;const{echoCancellation:ec,noiseSuppression:ns,autoGainControl:agc,sampleRate:rate,channelCount:ch}=micSet;
 setTimeout(()=>voiceCall({event:"sound",row_id,first_ms,lat_ms,lat1_ms:Math.round(lag()),mic_db,tones,taken,mic:micKind,ec,ns,agc,rate,ch}),1000)}
async function playTts(buf,gen,sounding){
 // The one context is not used before the microphone has settled its mode.
 if(ONE&&pipeInitP)await Promise.race([pipeInitP.catch(()=>{}),new Promise(go=>setTimeout(go,2000))]);
 if(gen!==speakGen)throw 0;
 const audio=await ttsCtxGet().decodeAudioData(buf);while(held)await held.p;
 return new Promise((res,rej)=>{
 if(gen!==speakGen||st.state!=="speaking"||st.muted)return rej(0);
 const lift=speechGain(audio),x=audio.getChannelData(0),rate=audio.sampleRate,of=audio.duration||0;let src=null,late=0,from=0,began=0,stopped=0;
 // From a sample on: what is left is a sound of its own (the phone program plays only whole ones, and makes none).
 const rest=()=>{if(!from)return audio;const y=x.subarray(from),b=ttsCtx.createBuffer?.(1,y.length,rate);b?.getChannelData(0).set(y);return b??{duration:y.length/rate,length:y.length,sampleRate:rate,numberOfChannels:1,getChannelData:()=>y}};
 const over=(done,why)=>{clearTimeout(late);if(ttsNow===me)ttsNow=null;done(why)};
 const me={of,at:()=>src?Math.min(of,from/rate+Math.max(0,Date.now()-began-lag())/1000):stopped,
  play(){const s=src=ttsCtx.createBufferSource();s.buffer=rest();louder(ttsCtx,s,lift);
   // A sound path the browser holds shut never ends its sentence: past its length the sentence goes the local way.
   late=setTimeout(()=>{me.stop();over(rej,0)},(of-from/rate)*1000+3000);s.onended=()=>{if(src===s)over(res)};began=Date.now();s.start()},
  pause(){if(!src)return;stopped=me.at();from=Math.max(from,backTo(x,rate,stopped*rate));me.stop()},
  stop(){const s=src;if(!s)return;stopped=me.at();src=null;clearTimeout(late);try{s.stop()}catch{}}};
 ttsNow=me;try{me.play();soundNote();sounding()}catch(e){over(rej,e)}})}
// The sheet says first that he heard the answer, then the model reads it.
function drain(){micBack(300);E.reply.hidden=true;if(st.awaiting){setState("thinking");return}setState(rec?"listening":"idle");if(rec)setTimeout(warm,300)}
function showSpeak(s){E.reply.hidden=false;E.reply.textContent="";
 if(useBrowser||useTts)E.reply.append(el("span","","speaking: "),el("q","",s));
 else E.reply.append(el("span","","would speak: "),el("q","",s),el("small","","mock voice — set console.voice_browser_speech or console.voice_tts=kokoro for real speech"))}
// interruptTTS: cancel, clear the queue, back to listening. The GPU path's in-flight
// fetch is aborted and its source stopped; speakGen makes whatever resolves late a no-op.
// Contract §4: cutting in ends THAT answer (and any later rows carrying the same data-reply),
// while keeping unrelated queued look-up results and agent replies.
function haltSpeak(){speakGen++;clearTimeout(speakTimer);speakingNow=false;ttsQ.length=0;ttsAbort?.abort();ttsAbort=null;dropAhead();ttsNow?.stop();ttsNow=null;letGo();if(useBrowser&&!silent&&window.speechSynthesis)speechSynthesis.cancel()}
function haltCut(cutRep){const keep=cutRep?ttsQ.filter(x=>x.reply!==cutRep):ttsQ.slice();haltSpeak();ttsQ.push(...keep)}
function interrupt(){const cutKey=speakKey,cutRep=speakReply;if(cutRep)cutReplies.add(cutRep);if(cutRep||speakingNow&&cutKey)voiceCall({event:"cut",row_id:cutKey,turn_id:cutRep,...heardSoFar()})
 if(speakingNow)markHeard(false);haltCut(cutRep);micBack(0);E.reply.hidden=true;setState(rec?"listening":"idle")}
// --- The utterance interface: start/stop/abort + onresult(transcript,isFinal) + onspeechstart/onend/onerror.
// mockRecog takes typed words (and the tests' demo words): no microphone, no cloud.
function startRecog(){if(rec||!ov||!st.open)return;const e=engine();rec=e==="stt"?sttRecog():e==="browser"?browserRecog():mockRecog();rec.onresult=onResult;rec.onspeechstart=onSpeechStart;
 // onerror's second arg marks a fatal engine error: surface it and drop the recognizer so
 // the UI idles cleanly and the next tap starts a fresh attempt (no restart loop, no wedge).
 rec.onerror=(m,fatal)=>{sayErr(m);if(fatal)killRecog()};rec.start();setState("listening")}
function killRecog(){if(rec){try{rec.abort?.()}catch{}rec=null}if(st.state==="listening")setState("idle")}
// onspeechstart/onaudiostart: a voice starting while the seat "speaks" barges in;
// either way the owner is being heard, so the state goes listening.
function onSpeechStart(){if(speakingNow)interrupt();else setState("listening")}
// On the voice's own line words alone are no sign of him: he may be talking with somebody beside the phone. Her answer to them is.
function onResult(text,final,named){if(final&&named)st.sounds.push(named);if(quiet.asked&&END.test(text)){st.transcript=final?"":text;paint();if(final)close();return}
 if(text.trim()&&!cfg.asks_out)heard();st.transcript=text;paint();if(final)onFinal(text)}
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
 // onend: restart while the call still listens (api.live is the isListeningRef).
 r.onend=()=>{api.running=false;if(api.live)try{r.start();api.running=true}catch{}};
 r.onerror=e=>{
  // no-speech/aborted are transient: onend's live-restart recovers them silently.
  if(e.error==="no-speech"||e.error==="aborted")return;
  // Fatal (not-allowed, audio-capture, network…): stop the onend restart loop, surface the
  // error, and flag it fatal so startRecog drops the engine instead of wedging the call.
  api.live=false;api.running=false;api.onerror?.("voice error: "+e.error,true)};
 return api}
let sttChain=Promise.resolve(),sttPending=0,sttPtt=false,sttGen=0;
const STT_MIN_PCM=10;
const PHONE_LINE=navigator.userAgent==="fleet phone call";
// Her answer ends, or he begins to speak: the quick model reads its prompt now, before his words are known. Nothing waits for it.
// On a slow card the changed status takes longer to read than a short sentence to say, so it is read while he thinks; what was
// read then holds for WARM_MS.
const WARM_MS=30000;let warmAt=-WARM_MS;
function warm(held=5000){const now=Date.now();if(cfg.warm!==true||now-warmAt<held)return;warmAt=now;
 fetch("/api/owner/voice/warm",{method:"POST",headers:{"Content-Type":"application/json","X-Fleet-Page":D.body.dataset.key||"",...win?.headers()},body:"{}"}).catch(()=>{})}
// The speech net hears his voice through road noise, where loudness cannot tell them apart (console_voice_silero.js).
// Its weights come when a call opens and nothing waits for them: until they are there, and whenever it does not run,
// loudness decides as before. Each call writes one line of what it cost on his phone; too slow for a hop, it is off.
const NET_SLOW_MS=12;
let net=null,netAsk=null,netCall=null;
function netLoad(){netCall={ms:[],worst:0,off:""};if(netAsk||engine()!=="stt")return;
 netAsk=(async()=>{try{if(!window.sileroVad)await import("/console_voice_silero.js");const r=await fetch("/console_voice_silero.bin?v=6.3");if(!r.ok)throw 0;net=window.sileroVad(await r.arrayBuffer())}catch{netAsk=null}})()}
const netMid=()=>[...netCall.ms].sort((a,b)=>a-b)[netCall.ms.length>>1];
// How sure the net is that the newest hop holds speech; null when it has no say.
function netPush(hop){const c=netCall;if(!net||!c||c.off)return null;
 try{const t=performance.now(),p=net.push(hop),ms=performance.now()-t;c.worst=Math.max(c.worst,ms);c.ms.push(ms);if(c.ms.length>50)c.ms.shift();
  if(c.ms.length===50&&netMid()>NET_SLOW_MS)c.off="slow";return p}catch{c.off="error";return null}}
function netNote(){const c=netCall;if(!c||engine()!=="stt")return;const mid=c.ms.length?netMid():null;
 voiceCall({event:"net",vad:c.off||(c.ms.length?"on":"not_loaded"),vad_ms:mid,vad_worst_ms:mid===null?null:c.worst});netCall=null}
function sttRecog(){
 const gen=++sttGen;
 const api={onresult:null,onspeechstart:null,onend:null,onerror:null,live:false,running:false};
 // The previous final may arrive AFTER speech resumes. Keep its send intent, but
 // wait for the current turn and all queued transcripts (including cancel).
 let autoT=0,sendTurn=null,sendWait=0,eotDone=false,voicedAt=0;
 api.deferSend=(flush,wait=2*STT_REDEEM_MS)=>{sendTurn=flush;sendWait=wait;if(wait>2*STT_REDEEM_MS)eotDone=false};
 api.cancelSend=()=>{clearTimeout(autoT);autoT=0;sendTurn=null;eotDone=false};
 api.markEot=on=>{eotDone=!!on};
 api.settle=()=>{
  const still=ears.still();if(still&&!ears.held())pump();
  if(!api.live||!sendTurn||!still||sttPending)return;
  if(!st.draft){sendTurn=null;eotDone=false;return}
  clearTimeout(autoT);
  // The answer and its sound are on their way already, so a send as early as they allow would only cut into his pauses.
  const early=AHEAD_MS&&eotDone?voicedAt+STT_EOT_SEND_MS-Date.now():0;
  if(early>0){autoT=setTimeout(api.settle,early);return}
  if(eotDone){eotDone=false;const flush=sendTurn;sendTurn=null;flush();return}
  // Both waits count from his last voiced sample: the time the transcription took is part of the second one.
  autoT=setTimeout(()=>{const flush=sendTurn;sendTurn=null;flush()},Math.max(0,voicedAt+sendWait-Date.now()))};
 const ears=rules.turns({
  live:()=>api.live&&gen===sttGen,sure:netPush,speaking:()=>speakingNow||st.state==="speaking",saying:()=>speakText,ownVoiceOut:PHONE_LINE,
  his:()=>barge(),quiet:holdVoice,goOn:goOnVoice,idle:()=>api.settle(),onset(){if(micGone)micFound()},goesOn:dropTry,early:t=>ahead?.turn===t?ahead:null,
  hear:(pcm,m)=>sttPost(soundOf(pcm),m,{dropped:true}),
  judge:useEot&&((pcm,signal)=>Promise.resolve(soundOf(pcm)).then(body=>fetch("/api/owner/voice/eot",{method:"POST",signal,headers:{"Content-Type":body.type,"X-Fleet-Page":D.body.dataset.key||"",...win?.headers()},body}))
   .then(r=>r.ok?r.json():{complete:false,fallback:true})),
  tryAhead:(t,pcm,m)=>tryAhead(t,soundOf(pcm),m),
  cut({behind_ms,...note}){voicedAt=Date.now()-behind_ms;voiceCall({event:"turn",...note})},
  turn(pcm,meta,heard){
   // His hand on the button that ends the call is no word.
   if(!api.live||pcm.length<STT_MIN_PCM||meta.short&&meta.end_reason==="hangup"){stateLine();api.settle();return}
   sttSend(soundOf(pcm),api,gen,meta.speech_ms,meta,meta.short?null:heard)}});
 const barge=()=>{dropTry();voiceCall({event:"speaks",call:callId});if(!ears.open())warm(WARM_MS);clearTimeout(autoT);autoT=0;eotDone=false;if(speakingNow||st.state==="speaking")interrupt();api.onspeechstart?.()};
 const feedF32=f=>ears.feed(f,pipe?.ctx?.sampleRate);
 const detach=()=>{if(pipe&&pipe.onPcm===feedF32)pipe.onPcm=null};
 api.pttHold=ears.hold;
 api.busy=ears.busy;api.owes=()=>!!(sttPending||sendTurn);
 api.clear=()=>{if(ears.clear())net?.reset()};
 api.start=()=>{api.live=true;api.running=true;
  pipeInit().then(()=>{if(!pipe||!api.live)return;if(pipe.onPcm!==feedF32){net?.reset();pipe.onPcm=feedF32}if(!pipe.stream)st.had&&!pipe.denied?micLost():sttFail(api,gen,"no microphone")}).catch(()=>sttFail(api,gen,"no microphone"))};
 api.stop=()=>{api.live=false;api.running=false;ears.drop();detach()};
 api.abort=()=>{clearTimeout(autoT);api.live=false;api.running=false;ears.drop();detach();api.ac?.abort()};
 // Hanging up: the turn he is in is cut and transcribed, and it and every turn still under way go to hear, not to the call.
 api.leave=hear=>{api.cancelSend();ears.hangUp();api.stop();api.hear=hear};
 return api}
function sttSend(sound,api,gen,ms,meta,heard){
 sttPending++;stateLine();
 // Without an answer the same recording is sent again once the line is back, also after he has hung up, and one that did not
 // arrive whole (408) as often as it takes; a speech server that answers badly gets two more tries.
 // Snapshot roomNames() when the turn is recorded so retries (line.back, 408/5xx, stuckAsk) across SPA swaps keep its room's names.
 const m={...meta,names:roomNames()};
 let tries=0;const kept=()=>api.live||api.hear,said={sound,meta:m,ms,seat:seatName(),call:callNo};
 // What a try has heard as a whole sentence is not asked for again.
 const ask=()=>{const h=heard;heard=null;return h?h.catch(()=>"").then(t=>/[.!?]$/.test(t)?t:sttPost(sound,m,api)):sttPost(sound,m,api)};
 const post=()=>ask().catch(e=>{
  if(line.down&&kept())return line.back.then(()=>kept()?post():Promise.reject(e));
  if((e===408||(e===413||e>=500)&&tries++<2)&&kept())return new Promise(go=>setTimeout(go,1000)).then(post);throw e});
 const done=()=>{sttPending--;sttMaybeFlush();stateLine()};
 const work=()=>(kept()&&!stuck.some(ours)?post():Promise.reject(0)).then(t=>{
  try{if(!t||noise(t,ms)||unsure(t,m)||m.of?.cutHer&&rules.hushes(t))return;if(api.hear)api.hear(t,m.named);else if(api.live&&gen===sttGen){api.markEot?.(m?.end_reason==="eot"||m?.end_reason==="whole"||m?.of?.yes);api.onresult?.(t,true,m.named)}}finally{done();api.settle()}},
  e=>{if(hard4xx(e)){done();api.settle();if(st.open&&gen===sttGen){sayErr(MISSED);enqueue(MISSED)}return}
   stuck.push(said);stuckT||=setTimeout(stuckAsk,STUCK_MS);done();if(e!==0)sttFail(api,gen,e>0&&e<500?"That recording was not taken":OFFLINE)});
 sttChain=sttChain.then(work,work)}
// What the speech server did not take is offered again until it does, as long as its own call is open. Then the ear opens again
// too, and turns said since then come after it. After the hang-up it is offered on for STUCK_KEEP_MS, and its words go unsent
// into the message box of the seat they were said to: never into another call. Permanent 4xx refusals (400/403/413, not 408/429)
// are dropped instead of looping in stuck; the ear stays or comes back open and he is told aloud so no sentence is lost silently.
const stuck=[],STUCK_MS=5000,STUCK_KEEP_MS=180000,MISSED="That sentence did not get through, please say it again.",hard4xx=e=>typeof e==="number"&&e>0&&e<500&&e!==408&&e!==429;let stuckT=0,callNo=0,callId="";
const ours=s=>st.open&&s.call===callNo&&s.seat===seatName();
async function stuckAsk(){let took=false;const now=Date.now();
 for(const s of stuck.splice(0))if(ours(s)||now<(s.till??=now+STUCK_KEEP_MS))stuck.push(s);
 try{for(const own of[true,false]){const s=stuck.find(s=>ours(s)===own);
  if(!s||line.down||own&&(speakingNow||rec?.busy?.()||sttDead&&E.din.querySelector("input").value))continue;
  let err=0;const t=await sttPost(s.sound,s.meta,{}).catch(e=>{err=e;return null});stuck.splice(stuck.indexOf(s),1);
  if(t===null){if(!hard4xx(err)){own?stuck.unshift(s):stuck.push(s);continue}
   took=true;if(ours(s)){if(sttDead){sttDead="";killRecog();startRecog();paintTyped()}sayErr(MISSED);enqueue(MISSED);rec?.settle?.()}continue}
  took=true;const words=noise(t,s.ms)||unsure(t,s.meta)?"":t;
  if(!ours(s)){if(words)toBox(words,s.seat);continue}
  if(sttDead){sttDead="";killRecog();startRecog();paintTyped();sayErr("Transcription is back.")}
  if(words)onResult(words,true,s.meta.named);rec?.settle?.()}}
 finally{stuckT=stuck.length?setTimeout(stuckAsk,took?0:STUCK_MS):0}}
async function sttPost(sound,meta,api){
 const ac=new AbortController();api.ac=ac;
 const m=meta||{},names="names"in m?m.names:roomNames(),blob=await sound;
 return reach("/api/owner/voice/stt",ac,{method:"POST",headers:{"Content-Type":blob.type||"audio/wav","X-Fleet-Page":D.body.dataset.key||"",...win?.headers(),
  "X-Fleet-Voice-Preroll-Ms":String(m.preroll_ms??0),"X-Fleet-Voice-Speech-Ms":String(m.speech_ms??0),
  "X-Fleet-Voice-Silence-Ms":String(m.silence_ms??0),"X-Fleet-Voice-End-Reason":m.end_reason||"turn",
  ...(names?{"X-Fleet-Voice-Names":names}:{})},body:blob},good("json"),LINE_WAIT_MS+blob.size/16,api)
  .then(a=>{const t=typeof a?.transcript==="string"?a.transcript.trim():"";if(t&&a.kept)m.named?.push(a.kept);m.both=a?.both;return t})}
// A dead proxy hands the call to the local engine once: say so, drop the STT recognizer, and
// start whatever engine() now names — browser speech when console.voice_browser_speech
// opted in, else the demo recognizer. Guarded on live+gen so an abort during close or an
// already-latched failure stays silent.
function sttFail(api,gen,why){
 if(!(api.live||api.tapped&&st.open)||gen!==sttGen||sttDead)return;
 sttDead=why;micGone=false;
 tone(330,330);sayErr(why+" — "+(engine()==="browser"?"browser speech took over":"type your words instead"));
 killRecog();
 if(engine()==="none")pipeDestroy();
 if(st.open)startRecog();
 if(ov)paintTyped()}
// A PTT release is the send: once the released turn's transcription has settled
// (sttPending back to zero) the accumulated draft+transcript goes to the DM write —
// the same flush the browser path's pttFinish does synchronously.
function sttMaybeFlush(){if(!sttPtt||sttPending!==0||!st.open)return;sttPtt=false;
 const m=((st.draft?st.draft+" ":"")+st.transcript).trim();if(!m)return;rec?.cancelSend?.();st.draft="";st.transcript="";paint();sendDM(m)}
const REPEAT=["repeat","read again","say again","what","pardon","again","one more time"];
// grammar answers [command, the words that stand after it]; a call he has hung up asks it too.
const grammar=(draft,text)=>REPEAT.includes(rules.plain(text))?["repeat",""]:rules.grammar(draft,text);
function onFinal(text){const seg=text.toLowerCase().trim(),[cmd,words]=grammar(st.draft,text);st.transcript="";
 if(cmd){heard();rec?.cancelSend?.();if(cmd==="stop")interrupt();const last=cmd==="repeat"&&lastReply();if(last)unshift(last);
  st.draft="";paint();if(words)sendDM(words);else takeSounds();return}
 st.draft=words;
 if(autoSend&&(/[.!?]$/.test(seg)||seg.length>50||st.draft.length>50)){
  // End-of-turn redemption on the VAD engine: the auto-send holds until speech stays
  // inactive for stt_redemption_ms, and a voice resume (api.voice) cancels it — a
  // mid-sentence pause while walking keeps one turn so its sentences land as ONE DM.
  // The other engines' finals already mark a finished utterance, so they send at once.
  if(rec?.deferSend){rec.deferSend(sendDraft);paint()}
  else sendDraft();
  return}
 // A few words without a full stop may go on; when nothing comes, they are his question all the same.
 if(autoSend&&st.draft)rec?.deferSend?.(sendDraft,STT_MAX_REDEEM_MS+STT_REDEEM_MS);
 paint();pump()}
// --- Send path: the room's own write, same headers console_chat.js uses (POST /api/owner/dm).
// Words whose text comes later carry their seat (to): the page may show another one by then. stay: the call is still his.
async function sendDM(text,to,stay,sounds=takeSounds(),call=callId){const seat=to||seatName();if(!seat)return;if(st.open&&!speakingNow)setState("processing");
 // A failed send must not eat the dictated draft: hand it back (ahead of anything
 // dictated while the POST was in flight) so the bubble offers it for retry.
 // After hanging up the bubble is gone, so they go into the message box.
 const fail=m=>{if(to&&!stay||!st.open||seat!==seatName())return toBox(text,seat);st.draft=st.draft?text+" "+st.draft:text;st.sounds.unshift(sounds);line.owes||=line.down;paint();sayErr(m);setState(speakingNow?"speaking":rec?"listening":"idle");pump()};
 if(line.down)return fail("No line. Your words are kept.");
 const had=new Set(mineRows(text));
 try{const[r,a]=await reach("/api/owner/dm",new AbortController(),{method:"POST",keepalive:true,headers:{"Content-Type":"application/json","X-Fleet-Page":D.body.dataset.key||"",...win?.headers()},body:JSON.stringify({seat,text,...!typed()&&{heard:true,sounds,call}})},
   async r=>[r,await r.json().catch(()=>({error:"The answer was cut off, so it is not known whether this was sent. Look in the conversation before sending again."}))]);
  if(!r.ok||a.error){fail(a.error||"The answer was cut off, so it is not known whether this was sent. Look in the conversation before sending again.");return}
  if(to&&seat!==seatName())return;
  saidMore(a.id,text);
  // awaiting clears when a speakable seat article newer than the one standing at send time lands (scan).
  st.awaitKey=(()=>{const a=seatArts().filter(forHim);return a.length?keyOf(a[a.length-1]):""})();st.awaiting=true;waitNote(seat);
  if(st.open&&!speakingNow)setState("thinking")}catch{if(line.down)tried.push({text,had,sounds});fail(line.down?"No line. Your words are kept.":"no answer from the console")}}
// The talk has changed: the model reads it anew, now or when he speaks on.
function saidMore(id,text){warmAt=-WARM_MS;if(rec?.busy?.())warm();if(cfg.quick&&id){if(lastAsk)stale.add(lastAsk);lastAsk=PLAIN.test(text)?id:"";
 const keep=ttsQ.filter(x=>!stale.has(x.reply));if(speakingNow&&stale.has(speakReply)){haltSpeak();speakKey=speakReply="";drain()}ttsQ.splice(0,ttsQ.length,...keep)}pump()}
const WAIT_MS=8000;let waitT=0;const WAIT_SAID="Sent. I will read you the answer.";
function unsay(t){const i=ttsQ.findIndex(q=>q.t===t);if(i>=0)ttsQ.splice(i,1)}
function waitNote(seat){clearTimeout(waitT);unsay(WAIT_SAID);if(cfg.quick)return;
 waitT=setTimeout(()=>{if(st.open&&st.awaiting&&!silent&&!st.muted&&!line.down&&seat===seatName())enqueue(WAIT_SAID)},WAIT_MS)}
// Unsent words wait in the message box of their own seat, or for it when the page shows another.
const owed={};
function toBox(text,seat){owed[seat]=owed[seat]?owed[seat]+" "+text:text;pour()}
function pour(){const s=seatName(),b=$("form.post[data-write='dm'] textarea");if(!b||!owed[s])return;b.value=(b.value?b.value+" ":"")+owed[s];delete owed[s];b.dispatchEvent(new Event("input",{bubbles:true}))}
// Hanging up, or the page going away, sends what he said: the words on the page at once, the turns still being
// recorded or transcribed when their text comes. rec is let go, so each goes once. Without auto-send they wait in
// the message box. When the browser kills the page first, those later turns are lost. tap: he ended the turn
// himself with the call open, so it is sent in either mode and the call goes on.
function partingWords(tap){const r=rec,seat=seatName(),call=callId;
 const give=(t,named)=>{const sounds=named.splice(0).flat();if(t)tap||autoSend?sendDM(t,seat,tap,sounds,call):toBox(t,seat)};
 const hear=(had,t,named)=>{const[cmd,words]=grammar(had,t);if(tap&&st.open&&cmd==="repeat")unshift(lastReply());if(cmd!=="send")return words;if(words)sendDM(words,seat,tap,named.splice(0).flat(),call);return""};
 const now=st.transcript?hear(st.draft,st.transcript,st.sounds):st.draft;st.draft="";st.transcript="";give(now.trim(),st.sounds);
 if(r?.leave){let said="";const late=[];r.leave((t,named)=>{late.push(named);said=hear(said,t,late)});r.tapped=tap;rec=null;
  sttChain=sttChain.then(()=>{if(tap&&st.open&&!said&&st.state==="processing")setState(rec?"listening":st.awaiting?"thinking":"idle");give(said,late)})}}
function laneRows(e=$("#rows")){return[...e?.children||[]].flatMap(a=>a.tagName==="ARTICLE"?a.classList.contains("turn")?[]:[a]:a.classList.contains("auto")?[]:laneRows(a))}
function whoOf(a){return a.querySelector(".meta b")?.textContent.trim()||""}
function replyText(a){const t=a.querySelector(".txt");if(!t)return"";const c=t.cloneNode(true);c.querySelectorAll(".foreign-badge,.rx,.whole").forEach(n=>n.remove());return c.textContent.trim()}
function keyOf(a){return a.dataset.id||replyText(a)}
function seatArts(){const seat=seatName();return laneRows().filter(a=>!a.classList.contains("mine")&&whoOf(a)===seat&&a.querySelector(".txt"))}
const gone=a=>cutReplies.has(a.dataset.reply)||stale.has(a.dataset.reply);
const forHim=a=>forEar(replyText(a),a.dataset.call,st.open?callId:"");
function lastReply(){const arts=seatArts().filter(forHim);return arts.length?replyText(arts[arts.length-1]):""}
function scan(open){const arts=seatArts();if(!arts.length)return;
 if(open){const talk=arts.filter(forHim);const newest=talk[talk.length-1];
  if(newest&&keyOf(newest)!==st.awaitKey)st.awaiting=false;
  arts.forEach(a=>st.seen.add(keyOf(a)));
  if(!newest)return;
  // Contract §0e: reopening speaks EVERY unheard row in order (oldest first), not only the newest.
  let toSpeak=[];
  if(silent){toSpeak=[newest]}
  // A lane read as text too: of what stands there only the answers to this call's own words, else the newest.
  else if(!cfg.voice_room){const at=k=>talk.findIndex(a=>keyOf(a)===k)+1;toSpeak=talk.slice(st.awaitKey===null?-1:at(st.awaitKey));
   toSpeak=toSpeak.slice(1+toSpeak.findLastIndex(a=>wasHeard(keyOf(a))))}
  else{let lastIdx=-1;for(let i=talk.length-1;i>=0;i--){if(wasHeard(keyOf(talk[i]))){lastIdx=i;break}}
   if(lastIdx>=0)toSpeak=talk.slice(lastIdx+1);
   else if(newest.dataset.reply)toSpeak=talk.filter(a=>a.dataset.reply===newest.dataset.reply);
   else toSpeak=[newest]}
  toSpeak=toSpeak.filter(a=>!gone(a));
  if(toSpeak.length){if(silent)E.reply.textContent="";toSpeak.forEach(a=>enqueue(replyText(a),keyOf(a),a.dataset.reply||""))}
  return}
 const fresh=arts.filter(a=>!st.seen.has(keyOf(a)));fresh.forEach(a=>st.seen.add(keyOf(a)));
 const said=fresh.filter(a=>forHim(a)&&!gone(a));if(!said.length)return;st.awaiting=false;unsay(WAIT_SAID);
 if(speakingNow&&speakText===WAIT_SAID){const q=ttsQ.splice(0);haltSpeak();ttsQ.push(...q);drain()}
 if(silent)E.reply.textContent="";
 said.forEach(a=>enqueue(replyText(a),keyOf(a),a.dataset.reply||""))}
// --- Audio: the PCM capture node + AnalyserNode meter (audio-pipeline.ts): fftSize 256
// meter, getUserMedia echoCancellation+noiseSuppression+AGC 16kHz mono. The node forwards
// every input block to pipe.onPcm (the STT engine's turn capture); AudioWorklet preferred
// / ScriptProcessor fallback, outputs zeroed so nothing echoes. No mic -> CSS state-pulse.
// One loop, however often it is started: each answer on an Android phone started one more, each painting every frame.
let meterRaf=0;
function meterTick(){cancelAnimationFrame(meterRaf);if(!meterOn||!pipe?.analyser)return;const d=new Uint8Array(pipe.analyser.frequencyBinCount);pipe.analyser.getByteFrequencyData(d);st.level=d.reduce((a,b)=>a+b,0)/d.length/255;paint();meterRaf=requestAnimationFrame(meterTick)}
// One getUserMedia in flight serves every asker (open, the STT engine's start, PTT):
// concurrent pipeInit() calls each opened the mic and leaked all but the last stream's
// tracks. A stream resolving after close()/pagehide belongs to nobody — stopped on the spot.
let pipeInitP=null;
function pipeInit(){if(engine()==="none")return Promise.resolve();pipe??={};if(pipe.stream)return Promise.resolve(pipe.stream);if(pipeInitP)return pipeInitP;
 const p=pipe,pr=pipeInitGo(p);pipeInitP=pr;
 pr.then(()=>{if(pipeInitP===pr)pipeInitP=null},()=>{if(pipeInitP===pr)pipeInitP=null});
 return pr}
// Which microphone. Echo cancelling is what puts Android in call mode (noise and level control do not: Chromium does those itself),
// and without a name Chromium takes the earbuds' microphone, which shuts their music link all the same: so the phone's own is
// asked for by name. Names are empty until he has allowed the microphone once; then it is opened a second time, that first call only.
const NOT_OWN=/bluetooth|headset|earbud|buds|sco|hands.?free|wired|usb/i;
async function micList(){const l=(await navigator.mediaDevices?.enumerateDevices?.().catch(()=>[])||[]).filter(d=>d.kind==="audioinput");
 buds=l.some(d=>/bluetooth|wired|usb/i.test(d.label));return l}
async function micOpen(){const ask=a=>navigator.mediaDevices.getUserMedia({audio:{echoCancellation:false,noiseSuppression:true,autoGainControl:true,channelCount:1,...a}});
 if(!ONE)return ask({echoCancellation:true,sampleRate:16000});
 if(earMic){micKind="earbuds";await micList();return ask({echoCancellation:true})}
 const own=async()=>{const l=(await micList()).filter(d=>d.label&&d.deviceId!=="default");return l.find(d=>/speakerphone/i.test(d.label))||l.find(d=>!NOT_OWN.test(d.label))};
 let d=await own();micKind="default";
 if(!d){const s=await ask();d=await own();if(!d)return s;s.getTracks().forEach(t=>t.stop())}
 try{const s=await ask({deviceId:{exact:d.deviceId}});micKind="phone";return s}catch(e){if(e?.name!=="OverconstrainedError"&&e?.name!=="NotFoundError")throw e;return ask()}}
async function pipeInitGo(p){
 const stale=()=>pipe!==p||!st.open;
 const orphan=()=>{p.stream?.getTracks().forEach(t=>t.stop());if(!ONE)try{p.ctx?.close()}catch{}};
 let stream;
 try{stream=await micOpen()}catch(e){p.denied=e?.name==="NotAllowedError";if(!stale())ov?.classList.add("nometer");return}
 if(stale()){stream.getTracks().forEach(t=>t.stop());return}
 p.stream=stream;
 const AC=window.AudioContext||window.webkitAudioContext;if(!AC){stream.getTracks().forEach(t=>t.stop());p.stream=null;if(!stale())ov?.classList.add("nometer");return}
 p.ctx=ONE?ttsCtxGet():new AC();if(p.ctx.state==="suspended")await p.ctx.resume().catch(()=>{});
 if(stale()){orphan();if(pipe===p)p.stream=null;return}
 st.had=true;micSet=stream.getTracks()[0].getSettings?.()||{};micWatch(p,stream.getTracks()[0]);
 p.analyser=p.ctx.createAnalyser();p.analyser.fftSize=256;p.analyser.smoothingTimeConstant=0.8;
 p.src=p.ctx.createMediaStreamSource(stream);p.src.connect(p.analyser);if(!stale())ov?.classList.remove("nometer");
 if(window.AudioWorkletNode){try{await pcmWorklet(p);if(!stale())return}catch{}}
 if(stale()){orphan();return}
 pcmScript(p)}
const MIC_ASK_MS=2000,MIC_ZERO_S=3,MIC_GATE_MS=60000;
let micGone=false,micT=0;
function micFrame(p,f){if(pipe!==p)return;if(!p.on){p.on=true;stateLine();paint()}let s=0;
 if(f.some(v=>v!==0)){p.zero=0;if(p.silent){p.silent=false;st.soundAt=Date.now();if(micGone&&p.live())micFound()}}
 else if(!p.silent&&!speakingNow&&!hushed&&!st.gate&&(p.zero=(p.zero||0)+f.length/p.ctx.sampleRate)>=MIC_ZERO_S){
  if(Date.now()-st.soundAt<MIC_GATE_MS)st.gate=true;else{p.silent=true;micLost()}}
 // What our own voice and tones bring back into an open microphone is not his.
 if(ONE&&(hushed||!buds&&!earMic&&Date.now()<deafTill&&!rec?.busy?.()))return;
 for(const v of f)s+=v*v;micTop=Math.max(micTop,s/f.length);
 pipe.onPcm?.(f)}
function micWatch(p,tr){p.silent=micGone&&!st.gate;p.ended=()=>tr.readyState==="ended";p.live=()=>!p.ended()&&!tr.muted&&!p.silent&&p.ctx.state==="running";
 tr.onmute=tr.onunmute=tr.onended=p.ctx.onstatechange=()=>{if(pipe!==p||!st.open)return;if(!p.live())micLost();else if(micGone)micFound()}}
// One pair of tones in 10 s at most: a phone that takes the microphone and gives it back again and again would make a noise of them.
let pairAt=-1e5,paired=false;
function micTone(gone){if(!gone){if(paired)tone(330,440);paired=false;return}
 snd.taken++;micLow()}
function micLow(){if(paired||Date.now()-pairAt<10000)return;paired=true;pairAt=Date.now();snd.tones++;tone(440,330)}
function micLost(){if(engine()!=="stt")return;if(!micGone){micGone=true;micTone(true);rec?.pttHold?.(false);setState(st.state)}micAgain()}
function micFound(){micGone=false;clearTimeout(micT);micTone(false);sayErr("I hear you again.");rec?.start?.();if(!meterOn)meterStart();setState(st.state)}
function micAgain(){clearTimeout(micT);micT=setTimeout(()=>{if(!micGone||!st.open)return;micLow();if(speakingNow||hushed)return micAgain();
 if(pipe?.ended?.())pipeDestroy();
 pipeInit().then(()=>{if(!micGone||!st.open)return;if(pipe?.live?.())return micFound();
  if(pipe?.denied){micGone=false;rec?.start?.();return setState(st.state)}
  pipe?.ctx?.resume().catch(()=>{});micAgain()},micAgain)},MIC_ASK_MS)}
// The capture node forwards raw input blocks to pipe.onPcm — the STT engine's turn VAD
// does its own gating, so the node carries no threshold or debounce of its own. The
// worklet accumulates ~2048-sample frames before posting to keep the message rate sane;
// the ScriptProcessor fallback posts each 4096-sample block. Neither lets the microphone through to its output. In the one
// session of a phone it gives a noise nobody hears (-90 dBFS) there: after 30 s of true silence Chromium stops the output, the earbuds' link
// falls asleep, and the start of the next word is lost in waking it.
const HUM=ONE?3e-5:0;
async function pcmWorklet(p){const code='class P extends AudioWorkletProcessor{constructor(o){super();this.h=o.processorOptions.hum;this.b=[];this.n=0}process(i,o){const c=i[0]&&i[0][0];if(c&&c.length){this.b.push(c.slice(0));this.n+=c.length;if(this.n>=2048){const m=new Float32Array(this.n);let w=0;for(const x of this.b){m.set(x,w);w+=x.length}this.port.postMessage(m,[m.buffer]);this.b=[];this.n=0}}const d=o[0]&&o[0][0];if(d)for(let k=0;k<d.length;k++)d[k]=this.h&&(Math.random()*2-1)*this.h;return true}}registerProcessor("pcm-processor",P)';
 // A context takes a worklet's name once.
 if(!p.ctx.pcm){const url=URL.createObjectURL(new Blob([code],{type:"application/javascript"}));
  try{await p.ctx.audioWorklet.addModule(url);p.ctx.pcm=true}finally{URL.revokeObjectURL(url)}}
 if(pipe!==p||!st.open)return;
 p.proc=new AudioWorkletNode(p.ctx,"pcm-processor",{numberOfInputs:1,numberOfOutputs:1,processorOptions:{hum:HUM}});
 p.proc.port.onmessage=e=>{micFrame(p,e.data)};p.analyser.connect(p.proc);p.proc.connect(p.ctx.destination)}
function pcmScript(p){p.proc=p.ctx.createScriptProcessor(4096,1,1);
 p.proc.onaudioprocess=e=>{const inp=e.inputBuffer.getChannelData(0);micFrame(p,inp.slice(0));const d=e.outputBuffer.getChannelData(0);for(let k=0;k<d.length;k++)d[k]=HUM&&(Math.random()*2-1)*HUM};
 p.analyser.connect(p.proc);p.proc.connect(p.ctx.destination)}
function pipeDestroy(){meterOn=false;pipeInitP=null;pipe?.stream?.getTracks().forEach(t=>t.stop());if(pipe?.proc?.port)pipe.proc.port.onmessage=null;try{pipe?.proc?.disconnect()}catch{}try{pipe?.analyser?.disconnect()}catch{}try{pipe?.src?.disconnect()}catch{}if(!ONE)pipe?.ctx?.close().catch(()=>{});pipe=null;st.level=0;ov?.classList.add("nometer")}
const HOLD_MS=1500,HINT_MS=2000,POCKET_HINT="Tap: it stops, you speak.\nPress and hold: leave.";
let lock=null,lockAsked=false,holdT=0,hintT=0,finger=null;
async function screenOn(){if(lock||lockAsked||!st.open||D.hidden||!navigator.wakeLock)return;lockAsked=true;
 try{const l=await navigator.wakeLock.request("screen");if(!st.open)l.release();else{lock=l;l.addEventListener("release",()=>{if(lock===l)lock=null})}}catch{}
 lockAsked=false}
function screenFree(){lock?.release();lock=null}
function hint(t){E.hint.textContent=t;E.hint.hidden=false;clearTimeout(hintT);hintT=setTimeout(()=>{E.hint.hidden=true},HINT_MS)}
// Full screen also takes the phone's own back gesture out of reach; where a phone has none, the page is black all the same.
function pocketFull(){if(!D.fullscreenElement)E.pocket.requestFullscreen?.({navigationUI:"hide"})?.catch?.(()=>{})}
function pocketIn(){E.pocket.hidden=false;pocketFull();screenOn();hint(navigator.wakeLock?POCKET_HINT:"This phone may turn its screen off, and the call with it.\n"+POCKET_HINT)}
function pocketOut(){clearTimeout(holdT);finger=null;if(!E.pocket||E.pocket.hidden)return;E.pocket.hidden=true;if(D.fullscreenElement)D.exitFullscreen?.()?.catch?.(()=>{})}
function pocketBuild(){const p=E.pocket=el("div","vpocket");p.hidden=true;E.hint=el("div","vhint");p.append(E.hint);
 p.addEventListener("contextmenu",e=>e.preventDefault());p.addEventListener("click",e=>e.stopPropagation?.());
 p.addEventListener("pointerdown",e=>{if(finger)return finger.bad=true;const f=finger={id:e.pointerId,x:e.clientX,y:e.clientY};hint(POCKET_HINT);
  clearTimeout(holdT);holdT=setTimeout(()=>{if(finger===f&&!f.bad){f.held=true;hint("Let go")}},HOLD_MS)});
 p.addEventListener("pointermove",e=>{if(finger?.id===e.pointerId&&Math.hypot(e.clientX-finger.x,e.clientY-finger.y)>30)finger.bad=true});
 p.addEventListener("pointercancel",()=>{clearTimeout(holdT);finger=null});
 p.addEventListener("pointerup",e=>{const f=finger;if(f?.id!==e.pointerId)return;clearTimeout(holdT);finger=null;if(f.bad)return;
  if(f.held)return void setTimeout(pocketOut,50);
  pocketFull();if(speakingNow||st.state==="speaking"){interrupt();startRecog()}else if(!rec)startRecog()});
 return p}
const QUIET_MS=(cfg.quiet_end_min??3)*60000,STILL_MS=(cfg.quiet_hangup_s??30)*1000,ANSWER_MS=1800000,STILL="Still on the line. Say stop to end it.",quiet={ms:0,waited:0,asked:false,t:0};
const END=/^\W*(?:(?:yes|okay|ok|no|please)\W+)*stop(?:\W+(?:it|now|talking|please|thanks|thank you))*\W*$/i;
function heard(){quiet.ms=quiet.waited=0;if(!quiet.asked)return;quiet.asked=false;E.err.hidden=true;unsay(STILL)}
function callStart(){st.had=st.gate=false;st.soundAt=-MIC_GATE_MS;heard();quietTick()}
function quietTick(){clearTimeout(quiet.t);if(QUIET_MS&&st.open)quiet.t=setTimeout(()=>{
 const toSay=()=>!st.muted&&ttsQ.some(q=>q.t!==STILL);
 if(!(D.hidden||speakingNow||!line.down&&(sttPending||toSay()||!cfg.asks_out&&st.awaiting&&(quiet.waited+=1000)<ANSWER_MS))){
  quiet.ms+=1000;const over=quiet.ms-(quiet.asked?STILL_MS:QUIET_MS),late=over>STT_TURN_MAX_MS+5000,go=()=>quiet.asked?close():askQuiet();
  // He may be in the middle of a turn: its words are waited for, no longer than one turn can last.
  if(over>=0&&(!rec?.busy?.()||late)){if(!cfg.asks_out){if(quiet.asked)return close();askQuiet()}
   else return void stillOut().then(({out,turns,said_ms:said})=>{if(!st.open)return;if(out)heard();else if(said!=null&&said<quiet.ms){heard();quiet.ms=said}else if(quiet.ms&&!speakingNow&&!toSay()&&(late||!turns))go();quietTick()})}}
 quietTick()},1000)}
on("fleet:hole",e=>{if(!st.open)return;const cut=!!rec?.busy?.();if(cut){rec.stop();rec.cancelSend?.();st.transcript="";st.draft=st.draft.match(/^.*[.!?]/s)?.[0]||"";rec.start();
  if(autoSend&&st.draft)rec.deferSend?.(sendDraft,STT_MAX_REDEEM_MS+STT_REDEEM_MS);rec.settle?.();paint()}
 if(cut||e.spoke||!e.she)enqueue(e.say)});
function askQuiet(){quiet.asked=true;quiet.ms=0;sayErr(STILL,STILL_MS*2);if(silent||st.muted||line.down)tone(440,330);else enqueue(STILL)}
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
 const sayb=E.sayb=el("button","","Say");sayb.type="button";sayb.onclick=()=>{const t=inp.value.trim();if(t){inp.value="";rec?.say(t)}};
 inp.onkeydown=e=>{if(e.key==="Enter")sayb.click()};E.din.append(inp,sayb);E.demo.append(E.chips,E.din);
 E.pocketb=el("button","vpocketb","Pocket");E.pocketb.type="button";E.pocketb.hidden=!PHONE;E.pocketb.onclick=pocketIn;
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
 ov.append(E.close,E.status,E.stage,E.err,E.demo,E.pocketb,E.bar,pocketBuild());D.body.append(ov);
 for(const k of["pointerdown","keydown"])ov.addEventListener(k,heard,true);
 ov.addEventListener("click",e=>{if(e.target===ov)close()})}
// The typed box under the call: the only way in without speech input, and the tests' demo path.
function paintTyped(){E.demo.hidden=!typed();E.chips.hidden=engine()!=="mock";E.din.querySelector("input").placeholder=engine()==="none"?"Type your message…":"Type what you'd say…"}
function pttBegin(){if(speakingNow||st.state==="speaking")interrupt();startRecog();rec?.pttHold?.(true);pipeInit().catch(()=>{});setState("listening")}
// Releasing a hold-to-talk talk button sends what was captured: the parakeet path cuts
// its open PCM turn on release (pttHold(false) -> finalize "ptt" -> one WAV post), arms
// the flush, and sends the accumulated draft once the transcription settles
// (sttMaybeFlush waits on sttPending). Typed words go through the recognizer's say().
function pttFinish(){const e=engine();
 if(e==="stt"){sttPtt=true;rec?.pttHold?.(false);sttMaybeFlush();return}
 // The browser path hands the accumulated draft+transcript to the DM write directly (PTT release IS the send).
 if(typed()){E.sayb.click();return}
 const t=((st.draft?st.draft+" ":"")+st.transcript).trim();if(t){st.draft="";st.transcript="";paint();sendDM(t)}}
// A tap while the seat speaks is a barge-in (empty draft); with a draft it sends, as before.
function mainAction(){const t=((st.draft?st.draft+" ":"")+st.transcript).trim();if(t){rec?.cancelSend?.();st.draft="";st.transcript="";paint();sendDM(t);return}if(speakingNow||st.state==="speaking"){interrupt();startRecog();return}if(engine()==="none"){startRecog();E.sayb.click();return}if(st.state!=="listening")return startRecog();if(rec?.leave)partingWords(true);const late=!rec&&sttPending;killRecog();if(late)setState("processing")}
function open(){if(!ov)build();choices();sttDead="";callNo++;callId=Date.now().toString(36)+Math.random().toString(36).slice(2,10);nameCall(callId);opusAsk();if(useTts&&!(ONE&&earMic))try{ttsCtxGet()}catch{}ov.hidden=false;st.open=true;if(!cfg.quick)D.body.dataset.call="1";screenOn();E.mute.hidden=silent;paintTyped();voiceCall({event:"open"});netLoad();startRecog();scan(true);if(!hushed)meterStart();if(!speakingNow)setState(st.awaiting?"thinking":"listening");callStart()}
function micRelease(){partingWords();micGone=false;clearTimeout(micT);clearTimeout(hushT);hushed=false;clearTimeout(pttT);pttHold=false;pttActive=false;suppressClick=false;sttPtt=false;killRecog();pipeDestroy()}
// The room's live stream and every read of it name the open call: the console leaves the private answers of other calls out of what it draws.
function nameCall(id){if(id)D.body.dataset.callId=id;else delete D.body.dataset.callId;D.dispatchEvent(new Event("fleet:call"))}
function close(){st.open=false;delete D.body.dataset.call;nameCall();netNote();voiceCall({event:"close",call:callId});screenFree();pocketOut();haltSpeak();micRelease();if(ONE){ttsCtx?.close().catch(()=>{});ttsCtx=null}if(E.reply)E.reply.hidden=true;if(ov)ov.hidden=true;st.state="idle";paint()}
// --- Mount: the mic button in the composer, only where the page carries a writable DM lane.
function mount(){pour();const f=$("form.post[data-write='dm'][data-seat]");const r=rm();if(!f||!r||!r.dataset.room?.startsWith("dm-")||!r.dataset.voice)return;if(f.querySelector(".vmic"))return;
 const b=el("button","vmic");b.type="button";b.title="Voice call";b.setAttribute("aria-label","Voice call");b.innerHTML=ICON.mic;b.onclick=()=>open();f.prepend(b)}
// Its sheet comes from where the page's import map finds the scripts, so the browser keeps it too.
function boot(){const l=el("link");l.rel="stylesheet";l.href=(D.querySelector("script[type=importmap]")?.textContent.match(/\/v\/\w+/)??"")+"/console_voice.css";D.head.append(l);mount();on("swapped",()=>{mount();if(st.open)scan()});on("fleet:chat-drawn",()=>{if(st.open)scan()});on("keydown",e=>{if(e.key==="Escape"&&st.open)E.pocket.hidden?close():pocketOut()});
 // The mic is a shared OS resource: hiding the page or navigating away releases every
 // track and AudioContext at once so dictation and other apps get it immediately; a page
 // that comes back with the call still open re-acquires the pipe.
 on("visibilitychange",()=>{if(document.hidden)micRelease();else if(st.open){if(speakingNow)micHush();heard();screenOn();startRecog();if(!speakingNow)setState(st.awaiting?"thinking":"listening");meterStart()}});
 // A page of a newer release waits for the call, and for words of it that are not out yet.
 on("fleet:renew",e=>{if(st.open||sttPending||stuck.length||Object.keys(owed).length)e.preventDefault()});
 window.addEventListener("offline",()=>{if(st.open)lineLost()});
 window.addEventListener("pagehide",()=>{netNote();micRelease()})}
if(rm()?.dataset.room?.startsWith("dm-")&&seatName()){boot();if(cfg.phone_line){const calls=()=>import("/console_call.js").then(m=>m.draw()).catch(()=>{});calls();on("swapped",calls)}}
})();
