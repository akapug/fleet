(()=>{
const D=document,$=(s,d=D)=>d.querySelector(s),el=(t,c,w="")=>Object.assign(D.createElement(t),{className:c,textContent:w});
const on=D.addEventListener.bind(D);
const rm=()=>$(".room[data-room]"),seatName=()=>$("form.post[data-write='dm']")?.dataset.seat||"";
// The page carries the voice knobs on the room section (chat.rs controls -> room_pane data-voice).
let cfg={};try{cfg=JSON.parse(rm()?.dataset.voice||"{}")}catch{}
const mockForce=cfg.mock===true;
const useBrowser=cfg.browser_speech===true&&!mockForce;
const autoSend=cfg.auto_send!==false;
const useTts=cfg.tts==="kokoro";
const useStt=cfg.stt==="parakeet";
const useEot=cfg.eot===true;
let sttDead=false;
const engine=()=>cfg.stt==="none"?"none":mockForce?"mock":useStt&&!sttDead?"stt":useBrowser&&browserOK()?"browser":"none";
// Words can be typed on these two; only "mock" (tests) has the demo chips.
const typed=()=>engine()==="mock"||engine()==="none";
const offWhy=()=>cfg.stt==="none"?"Speech input is off (console.voice_stt=none): type, or set it to parakeet, or to browser with console.voice_browser_speech=true.":useStt&&sttDead?"Transcription is offline: type your words, and check console.voice_stt_url.":useBrowser?"This browser has no speech recognition: type, or set console.voice_stt=parakeet with console.voice_stt_url.":"Speech input is off: type, or set console.voice_browser_speech=true, or console.voice_stt=parakeet with console.voice_stt_url.";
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
function setState(s){st.state=s;if(!ov)return;ov.dataset.vstate=s;E.state.textContent=s==="listening"&&engine()==="none"?"Ready":LABEL[s]||s;
 // Returning to listening must revive a recognition the engine dropped mid-call (mobile
 // audio-focus loss during TTS): api.start() is a guarded no-op while it still runs.
 if(s==="listening"&&!hushed)rec?.start?.();paint()}
function paint(){if(!ov)return;const has=!!(st.transcript||st.draft),off=engine()==="none";E.bubble.hidden=!has;if(has)E.bubble.textContent='"'+((st.draft?st.draft+" ":"")+st.transcript).trim()+'"';
 E.main.className="vbtn vmain "+(has?"send":st.state==="listening"&&!off?"listening":"idle");E.main.innerHTML=has||off?ICON.send:(st.state==="listening"?ICON.micoff:ICON.mic);
 E.mute.classList.toggle("off",st.muted);E.mute.innerHTML=st.muted?ICON.volx:ICON.vol;E.circle.style.setProperty("--vl",st.level.toFixed(3));
 E.circle.innerHTML=st.state==="speaking"?ICON.vol:(st.state==="listening"&&!off?ICON.mic:ICON.phone);
 E.help.textContent=st.state==="speaking"?(hushed?"Speaking… tap to interrupt":"Speaking… start talking to interrupt"):st.state==="thinking"?"Thinking… the seat replies in its own time (15–90s is normal)":st.state==="processing"?"Sending…":has?"Tap the green button to send":off?offWhy():st.state==="listening"?(engine()==="mock"?"Listening… type an utterance below, or hold the mic":"Listening… tap when done"):"Tap the mic to start"}
function sayErr(m){E.err.textContent=m;E.err.hidden=false;clearTimeout(errT);errT=setTimeout(()=>E.err.hidden=true,4000)}
const ttsQ=[];
const sentences=t=>t.match(/[^.!?]+[.!?]+/g)||[t];
const silent=cfg.tts==="none"||(!useTts&&!mockForce&&!(useBrowser&&window.speechSynthesis));
function showText(t){E.reply.hidden=false;E.reply.append(el("div","",t));setState(st.awaiting?"thinking":rec?"listening":"idle")}
function enqueue(t){if(t&&t.trim()){if(silent)return showText(t);ttsQ.push(t);pump()}}
function unshift(t){if(t&&t.trim()){if(silent){E.reply.textContent="";return showText(t)}ttsQ.unshift(t);pump()}}
function pump(){if(speakingNow||st.muted||!ttsQ.length)return;nextSpeak()}
function nextSpeak(){const t=ttsQ.shift();if(!t){drain();return}const ss=sentences(t);let i=0;const gen=++speakGen;speakingNow=true;micHush();setState("speaking");
 // What would sound after this sentence: the rest of this reply, else the first of the next one queued.
 const after=()=>[...ss.slice(i),...sentences(ttsQ[0]||"")].map(x=>x.trim()).find(Boolean);
 const step=()=>{if(gen!==speakGen)return;if(st.state!=="speaking"||st.muted){speakingNow=false;dropAhead();drain();return}if(i>=ss.length){speakingNow=false;drain();return pump()}
  const s=ss[i++].trim();if(!s)return step();showSpeak(s);speakOne(s,step,gen,after)};
 step()}
// One sentence's voice. useTts routes it through the console's /api/owner/voice/tts proxy to
// the owner's Kokoro upstream; ANY failure — unset upstream, an error answer, undecodable or
// empty audio — resolves false and the sentence takes speakLocal silently, so a TTS hiccup
// never goes quiet, never shows an error, and never stalls the queue. speakLocal is the
// slice-1 path verbatim: browser speechSynthesis only on the opted-in browser path, else the
// timed mock bubble.
let ttsCtx=null,ttsSrc=null,ttsAbort=null,ttsAhead=null;
// While a sentence sounds, the next one is already asked for, one ahead and never more: the speech server takes
// seconds a sentence. It carries its own abort, and haltSpeak drops it.
function askTts(s){const ac=new AbortController();
 const bytes=fetch("/api/owner/voice/tts",{method:"POST",signal:ac.signal,headers:{"Content-Type":"application/json","X-Fleet-Page":D.body.dataset.key||"",...win?.headers()},body:JSON.stringify({text:s})}).then(r=>r.ok?r.arrayBuffer():Promise.reject(0));
 bytes.catch(()=>{});return{s,ac,bytes}}
function dropAhead(){ttsAhead?.ac.abort();ttsAhead=null}
function speakOne(s,next,gen,after){
 const local=()=>{if(useBrowser&&window.speechSynthesis){const u=new SpeechSynthesisUtterance(s);u.rate=1.1;u.pitch=1;u.volume=1;
   const v=speechSynthesis.getVoices().find(v=>v.lang.startsWith("en")&&(v.name.includes("Google")||v.name.includes("Samantha")||v.name.includes("Natural")));if(v)u.voice=v;
   u.onend=()=>{if(gen!==speakGen)return;speakTimer=setTimeout(next,100)};u.onerror=()=>{if(gen!==speakGen)return;next()};speechSynthesis.speak(u)}
  else{speakTimer=setTimeout(next,Math.min(6000,Math.max(700,s.length*45)))}};
 if(!useTts)return local();
 ttsAbort?.abort();if(ttsAhead?.s!==s)dropAhead();
 const{ac,bytes}=ttsAhead||askTts(s);ttsAhead=null;ttsAbort=ac;
 const sounding=()=>{const n=after();if(n&&!ttsAhead)ttsAhead=askTts(n)};
 bytes.finally(()=>{if(ttsAbort===ac)ttsAbort=null})
  .then(b=>(gen===speakGen&&st.state==="speaking"&&!st.muted&&b.byteLength)?playTts(b,gen,sounding):Promise.reject(0))
  .then(()=>true,()=>false)
  .then(ok=>{if(gen!==speakGen)return;if(st.state!=="speaking"||st.muted){speakingNow=false;dropAhead();drain();return}
   if(ok){speakTimer=setTimeout(next,100);return}local()})}
// --- Loudness. The voice arrives at about -26 dBFS: each sentence is lifted to cfg.tts_loudness_db (default -14
// dBFS RMS over its spoken parts) times his own slider, with a limiter behind it so a peak never breaks.
const LOUD_DB=Number.isFinite(+cfg.tts_loudness_db)&&cfg.tts_loudness_db!=null?+cfg.tts_loudness_db:-14,LOUD_KEY="fleet.voice.loud",LOUD_MAX=200;
let loud=(()=>{try{const v=+localStorage.getItem(LOUD_KEY);return v>=10&&v<=LOUD_MAX?v:100}catch{return 100}})(),ttsGain=null;
function speechGain(audio){const x=audio.getChannelData(0),w=Math.max(1,Math.round(audio.sampleRate/50)),e=[];
 for(let i=0;i<x.length;i+=w){let s=0;const n=Math.min(w,x.length-i);for(let j=0;j<n;j++)s+=x[i+j]*x[i+j];e.push(s/n)}
 const top=e.reduce((a,b)=>Math.max(a,b),0),on=e.filter(v=>v>top*.001);if(!top||!on.length)return 1;
 return Math.min(16,Math.max(.25,10**(LOUD_DB/20)/Math.sqrt(on.reduce((a,b)=>a+b,0)/on.length)))}
function louder(ctx,src,lift){const g=ctx.createGain(),lim=ctx.createDynamicsCompressor();
 lim.threshold.value=-6;lim.knee.value=0;lim.ratio.value=20;lim.attack.value=.002;lim.release.value=.12;
 g.lift=lift;g.gain.value=lift*loud/100;src.connect(g);g.connect(lim);lim.connect(ctx.destination);return g}
function setLoud(v){loud=v;try{localStorage.setItem(LOUD_KEY,String(v))}catch{}if(ttsGain)ttsGain.gain.value=ttsGain.lift*loud/100}
// A phone plays everything at its quiet call volume while a page holds the microphone with echo cancelling, so there the
// microphone rests while the seat speaks and he interrupts with a tap. A turn he is in the middle of is never cut for it.
// Android also fixes the volume a sound path belongs to when the path opens, so the voice opens a new one.
const PHONE=/Android|iPhone|iPad|iPod/i.test(navigator.userAgent),ANDROID=/Android/i.test(navigator.userAgent);
let hushed=false,hushT=0;
function micHush(){clearTimeout(hushT);if(!PHONE||!useTts||hushed||rec?.busy?.()||!pipe)return;hushed=true;pipeDestroy();if(ANDROID){ttsCtx?.close().catch(()=>{});ttsCtx=null}}
function micBack(ms){clearTimeout(hushT);if(!hushed)return;hushT=setTimeout(()=>{if(!hushed||speakingNow||!st.open)return;hushed=false;rec?.start?.();meterStart();paint()},ms)}
function meterStart(){pipeInit().then(()=>{if(pipe?.analyser){meterOn=true;meterTick()}}).catch(()=>ov?.classList.add("nometer"))}
function ttsCtxGet(){ttsCtx??=new (window.AudioContext||window.webkitAudioContext)();if(ttsCtx.state==="suspended")ttsCtx.resume().catch(()=>{});return ttsCtx}
function playTts(buf,gen,sounding){return ttsCtxGet().decodeAudioData(buf).then(audio=>new Promise((res,rej)=>{
 if(gen!==speakGen||st.state!=="speaking"||st.muted)return rej(0);
 const src=ttsCtx.createBufferSource();src.buffer=audio;ttsGain=louder(ttsCtx,src,speechGain(audio));ttsSrc=src;
 // A sound path the browser holds shut never ends its sentence: past its length the sentence goes the local way.
 const late=setTimeout(()=>{if(ttsSrc===src)ttsSrc=null;try{src.stop()}catch{}rej(0)},(audio.duration||0)*1000+3000);
 src.onended=()=>{clearTimeout(late);if(ttsSrc===src)ttsSrc=null;res()};
 try{src.start();sounding()}catch(e){clearTimeout(late);if(ttsSrc===src)ttsSrc=null;rej(e)}}))}
function drain(){micBack(300);E.reply.hidden=true;if(st.awaiting){setState("thinking");return}setState(rec?"listening":"idle")}
function showSpeak(s){E.reply.hidden=false;E.reply.textContent="";
 if(useBrowser||useTts)E.reply.append(el("span","","speaking: "),el("q","",s));
 else E.reply.append(el("span","","would speak: "),el("q","",s),el("small","","mock voice — set console.voice_browser_speech or console.voice_tts=kokoro for real speech"))}
// ContextOS interruptTTS: cancel, clear the queue, back to listening. The GPU path's in-flight
// fetch is aborted and its source stopped; speakGen makes whatever resolves late a no-op.
function haltSpeak(){speakGen++;clearTimeout(speakTimer);speakingNow=false;ttsQ.length=0;ttsAbort?.abort();ttsAbort=null;dropAhead();try{ttsSrc?.stop()}catch{}ttsSrc=null;if(useBrowser&&!silent&&window.speechSynthesis)speechSynthesis.cancel()}
function interrupt(){haltSpeak();micBack(0);E.reply.hidden=true;setState(rec?"listening":"idle")}
// --- The utterance interface: start/stop/abort + onresult(transcript,isFinal) + onspeechstart/onend/onerror.
// mockRecog takes typed words (and the tests' demo words): no microphone, no cloud.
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
const STT_MIN_BLOB=64;
const STT_REDEEM_MS=cfg.stt_redemption_ms??1000,STT_MIN_SPEECH_MS=cfg.stt_min_speech_ms??250;
const STT_MAX_REDEEM_MS=Math.max(STT_REDEEM_MS,cfg.stt_max_redemption_ms??2500);
// Pre-roll: milliseconds of audio kept before detected onset at the head of every turn
// WAV (console.voice_stt_preroll_ms, default 500). The ring is sized preroll + slack so a
// confirmed onset always finds its head inside it.
const STT_PREROLL_MS=cfg.stt_preroll_ms??500;
const STT_TURN_MAX_MS=30000,STT_TAIL_MS=400,STT_HOP=400,STT_ONSET_HOPS=3;
const STT_PCM_RATE=16000;
const STT_EOT_MIN_SPEECH_S=650*16,STT_EOT_PROBE1_S=450*16,STT_EOT_PROBE2_S=1400*16,STT_EOT_TAIL_S=50*16,STT_EOT_MAX_PCM_S=8*STT_PCM_RATE;
const sttPhantomMs=cfg.stt_phantom_ms>0?cfg.stt_phantom_ms:1500;
const STT_NOISE_RE=/^[\s,.!?'’…\-—]*$/;
const STT_FILLER=new Set(["yeah","yep","yup","ya","ok","okay","kk","um","uh","er","ah","oh","eh","hm","hmm","mm","mmm","mhm","mhmm","huh","wow","whoa"]);
const sttPhantom=(t,ms)=>{const s=(t||"").trim();if(!s)return false;
 if(STT_NOISE_RE.test(s))return true;
 if(ms>sttPhantomMs)return false;
 const words=s.toLowerCase().replace(/[^a-z0-9\s-]+/g," ").split(/[\s-]+/).filter(Boolean);
 return words.length>0&&words.every(w=>STT_FILLER.has(w))};
function sttRecog(){
 const gen=++sttGen;
 const api={onresult:null,onspeechstart:null,onend:null,onerror:null,live:false,running:false};
 // The previous final may arrive AFTER speech resumes. Keep its send intent, but
 // wait for the current turn and all queued transcripts (including cancel).
 let autoT=0,sendTurn=null,eotDone=false;
 api.deferSend=flush=>{sendTurn=flush};
 api.cancelSend=()=>{clearTimeout(autoT);autoT=0;sendTurn=null;eotDone=false};
 api.markEot=on=>{eotDone=!!on};
 api.settle=()=>{
  if(!api.live||!sendTurn||turn||cand||sttPending)return;
  if(!st.draft){sendTurn=null;eotDone=false;return}
  clearTimeout(autoT);
  if(eotDone){eotDone=false;const flush=sendTurn;sendTurn=null;flush();return}
  autoT=setTimeout(()=>{const flush=sendTurn;sendTurn=null;flush()},STT_REDEEM_MS)};
 const prerollS=Math.max(0,Math.round(STT_PREROLL_MS*16));
 const ringN=prerollS+24576; // preroll + ~1.5 s slack for onset depth and chunk tails
 const ring=new Int16Array(ringN);let ringW=0,ringN2=0;
 const rs={acc:0,fill:0,rate:0,pos:0,last:0}; // resampler state carried across chunks
 let totalIn=0,prevEndS=0,turn=null,cand=null,hopBuf=new Int16Array(STT_HOP),hopLen=0,hopStart=0,floor=0.004,pttHeld=false,eotAbort=null,turnSeq=0;
 const abortEot=()=>{eotAbort?.abort();eotAbort=null};
 const barge=()=>{clearTimeout(autoT);autoT=0;eotDone=false;if(speakingNow||st.state==="speaking")interrupt();api.onspeechstart?.()};
 function ringWrite(pcm){const n=pcm.length;
  if(n>=ringN){const w=totalIn%ringN,tail=pcm.subarray(n-ringN);
   ring.set(tail.subarray(0,ringN-w),w);if(w)ring.set(tail.subarray(ringN-w),0);ringW=w;ringN2=ringN;return}
  const first=Math.min(n,ringN-ringW);ring.set(pcm.subarray(0,first),ringW);if(first<n)ring.set(pcm.subarray(first),0);ringW=(ringW+n)%ringN;ringN2=Math.min(ringN,ringN2+n)}
 // Sample at absolute pos q sits at ring[q % ringN]; ringSlice returns the `cnt` retained
 // samples ending at `end` (caller keeps cnt <= ringN2 and end <= totalIn).
 function ringSlice(end,cnt){const out=new Int16Array(cnt);for(let i=0;i<cnt;i++)out[i]=ring[(end-cnt+i)%ringN];return out}
 // Float32 ctx-rate chunk -> Int16 16 kHz. Downsampling (>16 kHz, e.g. 44.1/48 kHz on Chrome/
 // iOS Safari) uses area/boxcar averaging carried across chunk boundaries so high-frequency
 // energy does not alias into speech; upsampling (<16 kHz) linearly interpolates across chunks.
 function feedF32(f32){
  if(!f32||!f32.length)return;
  const rate=pipe?.ctx?.sampleRate;
  let pcm;
  if(rate>0&&rate!==STT_PCM_RATE){
   const step=rate/STT_PCM_RATE,out=[];
   if(rs.rate!==rate){rs.acc=0;rs.fill=0;rs.pos=0;rs.last=0;rs.rate=rate}
   if(step>1){
    for(let i=0;i<f32.length;i++){
     const x=Number.isFinite(f32[i])?f32[i]:0;
     let rem=1;
     while(rem>1e-9){
      const take=Math.min(rem,step-rs.fill);
      rs.acc+=x*take;rs.fill+=take;rem-=take;
      if(rs.fill>=step-1e-9){out.push(rs.acc/rs.fill);rs.acc=0;rs.fill=0}
     }
    }
   }else{
    for(let i=0;i<f32.length;i++){
     const x=Number.isFinite(f32[i])?f32[i]:0;
     while(rs.pos<1){out.push(rs.last+(x-rs.last)*rs.pos);rs.pos+=step}
     rs.pos-=1;rs.last=x;
    }
   }
   pcm=out;
  }else{rs.acc=0;rs.fill=0;rs.pos=0;rs.last=0;rs.rate=STT_PCM_RATE;pcm=f32}
  const n=pcm.length,i16=new Int16Array(n);
  for(let i=0;i<n;i++){const v=Number.isFinite(pcm[i])?pcm[i]:0;i16[i]=v<=-1?-32768:v>=1?32767:Math.round(v*32767)}
  if(n)feed16(i16)}
 function feed16(pcm){
  const cs=totalIn;
  // A held PTT opens its turn BEFORE ringWrite so a large chunk cannot overwrite its pre-roll.
  if(pttHeld&&!turn)openTurn(cs,cs,0,cs);
  totalIn+=pcm.length;ringWrite(pcm);
  if(turn&&turn.appendFrom<totalIn){const from=Math.max(turn.appendFrom,cs);
   if(totalIn>from){turn.chunks.push(pcm.subarray(from-cs));turn.appendFrom=totalIn}}
  let off=0;
  while(off<pcm.length){
   const take=Math.min(STT_HOP-hopLen,pcm.length-off);
   hopBuf.set(pcm.subarray(off,off+take),hopLen);hopLen+=take;off+=take;
   if(hopLen===STT_HOP){const s=hopStart;hopStart+=STT_HOP;vadHop(hopBuf,s);hopLen=0}
  }
 }
 // One turn's WAV spans [headS, keep): head reaches prerollS before firstS (bounded by
 // what the ring still holds, [totalIn - ringN2, totalIn), and never overlapping prevEndS),
 // then every feed16 chunk appends in order.
 function openTurn(firstS,endS,carrySpeech,activeEnd){
  const oldest=totalIn-ringN2,headS=Math.max(0,oldest,prevEndS,firstS-prerollS),cnt=Math.max(0,endS-headS);
  const head=cnt>0?ringSlice(endS,cnt):new Int16Array(0);
  turn={seq:++turnSeq,pauseGen:0,eotProbes:0,eotInFlight:false,eotExtended:false,eotFailed:false,
   chunks:[head],headS:endS-cnt,appendFrom:endS,speech:carrySpeech,lastActiveEnd:activeEnd??endS,silence:0,firstS}}
 function turnPcm(t,keepEnd){
  const keep=Math.max(0,Math.min(keepEnd??totalIn,totalIn)-t.headS);
  let n=0;for(const c of t.chunks)n+=c.length;
  const all=new Int16Array(n);let o=0;for(const c of t.chunks){all.set(c,o);o+=c.length}
  return all.length>keep?all.slice(0,keep):all}
 function finalize(reason,keepEnd){
  const t=turn;if(!t)return;turn=null;abortEot();
  const actualEnd=Math.min(keepEnd??totalIn,totalIn);
  prevEndS=Math.max(prevEndS,actualEnd);
  const pcm=turnPcm(t,actualEnd);
  const meta={preroll_ms:Math.max(0,Math.round((t.firstS-t.headS)/16)),speech_ms:Math.round(t.speech/16),
   silence_ms:(reason==="hangover"||reason==="eot")?Math.round(t.silence/16):0,end_reason:reason};
  onTurn(new Blob([wavBlob(pcm)],{type:"audio/wav"}),meta)}
 function eotProbe(t){
  abortEot();
  const ac=new AbortController();eotAbort=ac;
  const mySeq=t.seq,myPause=t.pauseGen;
  t.eotProbes++;t.eotInFlight=true;
  let pcm=turnPcm(t,t.lastActiveEnd+STT_EOT_TAIL_S);
  if(pcm.length>STT_EOT_MAX_PCM_S)pcm=pcm.subarray(pcm.length-STT_EOT_MAX_PCM_S);
  const blob=new Blob([wavBlob(pcm)],{type:"audio/wav"});
  fetch("/api/owner/voice/eot",{method:"POST",signal:ac.signal,headers:{"Content-Type":"audio/wav","X-Fleet-Page":D.body.dataset.key||"",...win?.headers()},body:blob})
   .then(r=>r.ok?r.json():{complete:false,fallback:true},()=>({complete:false,fallback:true}))
   .then(a=>{
    if(eotAbort===ac)eotAbort=null;
    if(!api.live||gen!==sttGen||!turn||turn.seq!==mySeq||turn.pauseGen!==myPause||pttHeld||turn.silence<=0)return;
    turn.eotInFlight=false;
    if(!a||a.fallback===true||typeof a.complete!=="boolean"){
     turn.eotFailed=true;
     const lim=(turn.eotExtended?STT_MAX_REDEEM_MS:STT_REDEEM_MS)*16;
     if(turn.silence>lim)finalize("hangover",Math.min(totalIn,turn.lastActiveEnd+STT_TAIL_MS*16));
     return}
    if(a.complete===true){finalize("eot",Math.min(totalIn,turn.lastActiveEnd+STT_TAIL_MS*16));return}
    turn.eotExtended=true;
    if(turn.silence>STT_MAX_REDEEM_MS*16)finalize("hangover",Math.min(totalIn,turn.lastActiveEnd+STT_TAIL_MS*16));
   })}
 function vadHop(hop,startS){
  let s=0;for(let i=0;i<hop.length;i++){const v=hop[i]/32768;s+=v*v}
  const rms=Math.sqrt(s/hop.length),endS=startS+STT_HOP;
  // Adaptive floor: drops to the quietest recent hop at once, rises ~0.1%/hop toward
  // sustained loudness — speech bursts never lift it, a loud room adapts within ~30 s.
  floor=Math.min(0.015,Math.max(0.0008,Math.min(Math.max(rms,0.0008),floor*1.0008+0.000004)));
  const thrOn=Math.max(floor*4,0.008),thrOff=Math.max(floor*2.5,0.005);
  if(!turn){
   if(cand){
    if(rms>thrOn){cand.hot++;cand.speech+=STT_HOP;
     if(cand.hot>=STT_ONSET_HOPS){barge();openTurn(cand.firstS,totalIn,cand.speech,endS);cand=null}}
    else{cand=null;api.settle()}
   }else if(rms>thrOn){cand={firstS:startS,hot:1,speech:STT_HOP}}
  }else{
   if(rms>thrOff){
    if(turn.silence>0||turn.eotInFlight||turn.eotExtended||turn.eotProbes>0){
     abortEot();turn.pauseGen++;turn.eotProbes=0;turn.eotInFlight=false;turn.eotExtended=false;turn.eotFailed=false}
    turn.speech+=STT_HOP;turn.lastActiveEnd=endS;turn.silence=0;
    if(endS-turn.headS>STT_TURN_MAX_MS*16){finalize("rotate",startS);openTurn(startS,totalIn,0,endS)}}
   else{turn.silence+=STT_HOP;
    if(!pttHeld){
     const lim=(turn.eotExtended?STT_MAX_REDEEM_MS:STT_REDEEM_MS)*16;
     if(turn.silence>lim){finalize("hangover",Math.min(totalIn,turn.lastActiveEnd+STT_TAIL_MS*16))}
     else if(useEot&&!turn.eotFailed&&!turn.eotInFlight&&turn.speech>=STT_EOT_MIN_SPEECH_S){
      if(turn.eotProbes===0&&turn.silence>=STT_EOT_PROBE1_S)eotProbe(turn);
      else if(turn.eotProbes===1&&turn.eotExtended&&turn.silence>=STT_EOT_PROBE2_S&&turn.silence<STT_MAX_REDEEM_MS*16)eotProbe(turn);
     }}}
  }
 }
 const onTurn=(blob,meta)=>{
  const ms=meta.speech_ms;
  if(!api.live||(meta.end_reason!=="ptt"&&ms<STT_MIN_SPEECH_MS)||blob.size<STT_MIN_BLOB){api.settle();return}
  sttSend(blob,api,gen,ms,meta)};
 const detach=()=>{if(pipe&&pipe.onPcm===feedF32)pipe.onPcm=null};
 const dropTurn=()=>{abortEot();turn=null;cand=null};
 api.pttHold=on=>{pttHeld=!!on;if(on){if(turn){abortEot();turn.pauseGen++;turn.eotInFlight=false}barge()}else if(turn)finalize("ptt",totalIn)};
 api.busy=()=>!!(turn||cand||pttHeld);
 api.start=()=>{api.live=true;api.running=true;
  pipeInit().then(()=>{if(!pipe||!api.live)return;pipe.onPcm=feedF32;if(!pipe.stream)sttFail(api,gen,"no microphone")}).catch(()=>sttFail(api,gen,"no microphone"))};
 api.stop=()=>{api.live=false;api.running=false;dropTurn();detach()};
 api.abort=()=>{clearTimeout(autoT);api.live=false;api.running=false;dropTurn();detach();sttAbort?.abort();sttAbort=null};
 return api}
// One turn's WAV: 16 kHz mono 16-bit PCM in a canonical 44-byte RIFF header.
function wavBlob(pcm){
 const n=pcm.length,data=n*2,buf=new ArrayBuffer(44+data),v=new DataView(buf);
 const tag=(o,s)=>{for(let i=0;i<s.length;i++)v.setUint8(o+i,s.charCodeAt(i))};
 tag(0,"RIFF");v.setUint32(4,36+data,true);tag(8,"WAVE");tag(12,"fmt ");v.setUint32(16,16,true);
 v.setUint16(20,1,true);v.setUint16(22,1,true);v.setUint32(24,STT_PCM_RATE,true);
 v.setUint32(28,STT_PCM_RATE*2,true);v.setUint16(32,2,true);v.setUint16(34,16,true);
 tag(36,"data");v.setUint32(40,data,true);
 new Int16Array(buf,44).set(pcm);
 return buf}
function sttSend(blob,api,gen,ms,meta){
 sttPending++;
 const work=()=>sttPost(blob,meta).then(t=>{
  try{if(t&&api.live&&gen===sttGen&&!sttPhantom(t,ms)){api.markEot?.(meta?.end_reason==="eot");api.onresult?.(t,true)}}finally{sttPending--;sttMaybeFlush();api.settle()}},
  ()=>{sttPending--;sttMaybeFlush();sttFail(api,gen,"transcription offline")});
 sttChain=sttChain.then(work,work)}
function sttPost(blob,meta){
 const ac=new AbortController();sttAbort=ac;
 const m=meta||{};
 return fetch("/api/owner/voice/stt",{method:"POST",signal:ac.signal,headers:{"Content-Type":blob.type||"audio/wav","X-Fleet-Page":D.body.dataset.key||"",...win?.headers(),
  "X-Fleet-Voice-Preroll-Ms":String(m.preroll_ms??0),"X-Fleet-Voice-Speech-Ms":String(m.speech_ms??0),
  "X-Fleet-Voice-Silence-Ms":String(m.silence_ms??0),"X-Fleet-Voice-End-Reason":m.end_reason||"turn"},body:blob})
  .then(r=>{if(sttAbort===ac)sttAbort=null;return r.ok?r.json():Promise.reject(0)},e=>{if(sttAbort===ac)sttAbort=null;return Promise.reject(e)})
  .then(a=>typeof a?.transcript==="string"?a.transcript.trim():"",()=>{throw 0})}
// A dead proxy hands the call to the local engine once: say so, drop the STT recognizer, and
// start whatever engine() now names — browser speech when console.voice_browser_speech
// opted in, else the demo recognizer. Guarded on live+gen so an abort during close or an
// already-latched failure stays silent.
function sttFail(api,gen,why){
 if(!api.live||gen!==sttGen||sttDead)return;
 sttDead=true;
 sayErr("transcription offline — "+(engine()==="browser"?"browser speech took over":"type your words instead"));
 killRecog();
 if(engine()==="none")pipeDestroy();
 if(st.open)startRecog();
 if(ov)paintTyped()}
// A PTT release is the send: once the released turn's transcription has settled
// (sttPending back to zero) the accumulated draft+transcript goes to the DM write —
// the same flush the browser path's pttFinish does synchronously.
function sttMaybeFlush(){if(!sttPtt||sttPending!==0||!st.open)return;sttPtt=false;
 const m=((st.draft?st.draft+" ":"")+st.transcript).trim();if(!m)return;rec?.cancelSend?.();st.draft="";st.transcript="";paint();sendDM(m)}
function onFinal(text){const seg=text.toLowerCase().trim();const base=seg.replace(/[.!?…,;\s]+$/,"");st.transcript="";st.draft=st.draft?st.draft+" "+text:text;
 if(CANCEL.some(c=>base===c)){rec?.cancelSend?.();st.draft="";st.transcript="";paint();return}
 if(SEND_RE.test(seg)){
  rec?.cancelSend?.();
  const msg=st.draft.replace(SEND_STRIP,"").replace(/[\s,;:]+$/,"").trim();
  st.draft="";st.transcript="";paint();if(msg)sendDM(msg);return}
 if(STOP.some(c=>base===c)){rec?.cancelSend?.();interrupt();st.draft="";st.transcript="";paint();return}
 if(REPEAT.some(c=>base===c)){rec?.cancelSend?.();const last=lastReply();if(last)unshift(last);st.draft="";st.transcript="";paint();return}
 if(autoSend&&(/[.!?]$/.test(seg)||seg.length>50||st.draft.length>50)){
  // End-of-turn redemption on the VAD engine: the auto-send holds until speech stays
  // inactive for stt_redemption_ms, and a voice resume (api.voice) cancels it — a
  // mid-sentence pause while walking keeps one turn so its sentences land as ONE DM.
  // The other engines' finals already mark a finished utterance, so they send at once.
  const flush=()=>{const msg=st.draft.trim();st.draft="";st.transcript="";paint();if(msg)sendDM(msg)};
  if(rec?.deferSend){rec.deferSend(flush);paint()}
  else flush();
  return}
 paint()}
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
  if(newest){const t=replyText(newest);if(silent)E.reply.textContent="";if(t)enqueue(t)}return}
 const fresh=arts.filter(a=>!st.seen.has(keyOf(a)));fresh.forEach(a=>st.seen.add(keyOf(a)));
 const said=fresh.filter(a=>speakable(replyText(a)));if(!said.length)return;st.awaiting=false;
 if(silent)E.reply.textContent="";
 said.forEach(a=>{const t=replyText(a);if(t)enqueue(t)})}
// --- Audio: the PCM capture node + AnalyserNode meter (audio-pipeline.ts): fftSize 256
// meter, getUserMedia echoCancellation+noiseSuppression+AGC 16kHz mono. The node forwards
// every input block to pipe.onPcm (the STT engine's turn capture); AudioWorklet preferred
// / ScriptProcessor fallback, outputs zeroed so nothing echoes. No mic -> CSS state-pulse.
function meterTick(){if(!meterOn||!pipe?.analyser)return;const d=new Uint8Array(pipe.analyser.frequencyBinCount);pipe.analyser.getByteFrequencyData(d);st.level=d.reduce((a,b)=>a+b,0)/d.length/255;paint();requestAnimationFrame(meterTick)}
// One getUserMedia in flight serves every asker (open, the STT engine's start, PTT):
// concurrent pipeInit() calls each opened the mic and leaked all but the last stream's
// tracks. A stream resolving after close()/pagehide belongs to nobody — stopped on the spot.
let pipeInitP=null;
function pipeInit(){if(engine()==="none")return Promise.resolve();pipe??={};if(pipe.stream)return Promise.resolve(pipe.stream);if(pipeInitP)return pipeInitP;
 const p=pipe,pr=pipeInitGo(p);pipeInitP=pr;
 pr.then(()=>{if(pipeInitP===pr)pipeInitP=null},()=>{if(pipeInitP===pr)pipeInitP=null});
 return pr}
async function pipeInitGo(p){
 const stale=()=>pipe!==p||!st.open;
 const orphan=()=>{p.stream?.getTracks().forEach(t=>t.stop());try{p.ctx?.close()}catch{}};
 let stream;
 try{stream=await navigator.mediaDevices.getUserMedia({audio:{echoCancellation:true,noiseSuppression:true,autoGainControl:true,sampleRate:16000,channelCount:1}})}catch{if(!stale())ov?.classList.add("nometer");return}
 if(stale()){stream.getTracks().forEach(t=>t.stop());return}
 p.stream=stream;
 const AC=window.AudioContext||window.webkitAudioContext;if(!AC){stream.getTracks().forEach(t=>t.stop());p.stream=null;if(!stale())ov?.classList.add("nometer");return}
 p.ctx=new AC();if(p.ctx.state==="suspended")await p.ctx.resume().catch(()=>{});
 if(stale()){orphan();if(pipe===p)p.stream=null;return}
 p.analyser=p.ctx.createAnalyser();p.analyser.fftSize=256;p.analyser.smoothingTimeConstant=0.8;
 p.src=p.ctx.createMediaStreamSource(stream);p.src.connect(p.analyser);if(!stale())ov?.classList.remove("nometer");
 if(window.AudioWorkletNode){try{await pcmWorklet(p);if(!stale())return}catch{}}
 if(stale()){orphan();return}
 pcmScript(p)}
// The capture node forwards raw input blocks to pipe.onPcm — the STT engine's turn VAD
// does its own gating, so the node carries no threshold or debounce of its own. The
// worklet accumulates ~2048-sample frames before posting to keep the message rate sane;
// the ScriptProcessor fallback posts each 4096-sample block. Both zero their output.
async function pcmWorklet(p){const code='class P extends AudioWorkletProcessor{constructor(){super();this.b=[];this.n=0}process(i,o){const c=i[0]&&i[0][0];if(c&&c.length){this.b.push(c.slice(0));this.n+=c.length;if(this.n>=2048){const m=new Float32Array(this.n);let w=0;for(const x of this.b){m.set(x,w);w+=x.length}this.port.postMessage(m,[m.buffer]);this.b=[];this.n=0}}const d=o[0]&&o[0][0];if(d)d.fill(0);return true}}registerProcessor("pcm-processor",P)';
 const url=URL.createObjectURL(new Blob([code],{type:"application/javascript"}));
 try{await p.ctx.audioWorklet.addModule(url)}finally{URL.revokeObjectURL(url)}
 if(pipe!==p||!st.open)return;
 p.proc=new AudioWorkletNode(p.ctx,"pcm-processor",{numberOfInputs:1,numberOfOutputs:1});
 p.proc.port.onmessage=e=>{if(pipe===p)pipe.onPcm?.(e.data)};p.analyser.connect(p.proc);p.proc.connect(p.ctx.destination)}
function pcmScript(p){p.proc=p.ctx.createScriptProcessor(4096,1,1);
 p.proc.onaudioprocess=e=>{const inp=e.inputBuffer.getChannelData(0);if(pipe===p)pipe.onPcm?.(inp.slice(0));e.outputBuffer.getChannelData(0).fill(0)};
 p.analyser.connect(p.proc);p.proc.connect(p.ctx.destination)}
function pipeDestroy(){meterOn=false;pipeInitP=null;pipe?.stream?.getTracks().forEach(t=>t.stop());if(pipe?.proc?.port)pipe.proc.port.onmessage=null;try{pipe?.proc?.disconnect()}catch{}try{pipe?.analyser?.disconnect()}catch{}try{pipe?.src?.disconnect()}catch{}pipe?.ctx?.close().catch(()=>{});pipe=null;st.level=0;ov?.classList.add("nometer")}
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
 // How loud the voice is, his own and kept on this device.
 E.loud=el("label","vloud","Loudness");E.loud.hidden=!useTts;const lr=el("input");lr.type="range";lr.min="10";lr.max=String(LOUD_MAX);lr.step="10";lr.value=String(loud);
 lr.oninput=()=>setLoud(+lr.value);E.loud.append(lr);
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
 ov.append(E.close,E.status,E.stage,E.err,E.demo,E.loud,E.bar);D.body.append(ov);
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
function mainAction(){const t=((st.draft?st.draft+" ":"")+st.transcript).trim();if(t){rec?.cancelSend?.();st.draft="";st.transcript="";paint();sendDM(t);return}if(speakingNow||st.state==="speaking"){interrupt();startRecog();return}if(engine()==="none"){startRecog();E.sayb.click();return}if(st.state==="listening")killRecog();else startRecog()}
function open(){if(!ov)build();sttDead=false;if(useTts)try{ttsCtxGet()}catch{}ov.hidden=false;st.open=true;E.mute.hidden=silent;paintTyped();startRecog();scan(true);if(!hushed)meterStart();if(!speakingNow)setState(st.awaiting?"thinking":"listening")}
function micRelease(){clearTimeout(hushT);hushed=false;clearTimeout(pttT);pttHold=false;pttActive=false;suppressClick=false;sttPtt=false;killRecog();pipeDestroy()}
function close(){st.open=false;haltSpeak();micRelease();if(E.reply)E.reply.hidden=true;if(ov)ov.hidden=true;st.state="idle";st.transcript="";st.draft="";paint()}
// --- Mount: the mic button in the composer, only where the page carries a writable DM lane.
function mount(){const f=$("form.post[data-write='dm'][data-seat]");const r=rm();if(!f||!r||!r.dataset.room?.startsWith("dm-")||!r.dataset.voice)return;if(f.querySelector(".vmic"))return;
 const b=el("button","vmic");b.type="button";b.title="Voice call";b.setAttribute("aria-label","Voice call");b.innerHTML=ICON.mic;b.onclick=()=>open();f.prepend(b)}
function boot(){if(!D.querySelector("link[href='/console_voice.css']")){const l=el("link");l.rel="stylesheet";l.href="/console_voice.css";D.head.append(l)}mount();on("swapped",()=>{mount();if(st.open)scan()});on("fleet:chat-drawn",()=>{if(st.open)scan()});on("keydown",e=>{if(e.key==="Escape"&&st.open)close()});
 // The mic is a shared OS resource: hiding the page or navigating away releases every
 // track and AudioContext at once so dictation and other apps get it immediately; a page
 // that comes back with the call still open re-acquires the pipe.
 on("visibilitychange",()=>{if(document.hidden)micRelease();else if(st.open){startRecog();if(!speakingNow)setState(st.awaiting?"thinking":"listening");pipeInit().then(()=>{if(pipe?.analyser){meterOn=true;meterTick()}}).catch(()=>{})}});
 window.addEventListener("pagehide",micRelease)}
if(rm()?.dataset.room?.startsWith("dm-")&&seatName())boot();
})();
