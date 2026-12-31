export const voiceRules=(cfg={})=>{
const SEND_RE=/(?:(?:^|\s)(?:send message|send it|post it)|(?:^|[.!?]\s+)(?:submit|send|post|go))\b[\s.!?…,;:'"’]*$/i;
const SEND_STRIP=/(?:^|\s)(?:send message|send it|post it|submit|send|post|go)\b[\s.!?…,;:'"’]*$/i;
const STOP=["stop","quiet","silence","pause","halt","stop talking"];
const CANCEL=["nevermind","never mind","cancel","clear","scratch that","forget it","delete that"];
// No point inside a number or a name ends a sentence ("0.1.9", "example.com").
const sentences=t=>t.match(/(?:[^.!?]|[.!?](?=[\p{L}\p{N}]))+(?:[.!?]+["')\]]*|(?<=\S)$)/gu)||[t];
// The speech server makes a piece whole before it sends any of it, some 15 ms a sign: a long first sentence begins with its
// part up to the comma, and the rest is made while that sounds.
const pieces=t=>{const ss=sentences(t),m=ss[0].length>40&&/^(.{12,}?[,;:])\s+(.{8,})$/s.exec(ss[0].trim());if(m)ss.splice(0,1,m[1],m[2]);return ss};
const noiseMs=cfg.stt_phantom_ms>0?cfg.stt_phantom_ms:1500;
const NOISE=/^[\s,.!?'’…\-—]*$/;
const FILLER=new Set(["yeah","yep","yup","ya","ok","okay","kk","um","uh","er","ah","oh","eh","hm","hmm","mm","mmm","mhm","mhmm","huh","wow","whoa"]);
const noise=(t,ms)=>{const s=(t||"").trim();if(!s)return false;
 if(NOISE.test(s))return true;
 if(ms>noiseMs)return false;
 const words=s.toLowerCase().replace(/[^a-z0-9\s-]+/g," ").split(/[\s-]+/).filter(Boolean);
 return words.length>0&&words.every(w=>FILLER.has(w))};
// So she goes on, what was heard is asked for its words as it grows, and his words stop her: one that calls her at
// once; three and more (two, if the server has two ears and both heard them), or a "no", when the next hearing
// begins with the same, for a dog or a tyre makes such words too, others each time; three the two ears heard alike
// and nothing else, at once. Her own words in his microphone do not.
const CALLS=new RegExp(String.raw`\b(?:stop|wait|hold|pause|quiet|cancel${cfg.her?`|${cfg.her}`:""}|enough|skip|again|louder|slower|repeat|next|no not)\b`),NOES=/^(?:no|nope)$/;
// Such a word alone, said while she spoke, only quiets her: it may be to somebody beside him, so it is sent to nobody.
const HUSH=/^(?:(?:please|okay|ok|no|nope|stop|wait|hold|on|hey|pause|quiet|be|it|now|a|minute|second|thats|enough)(?: |$))+$/;
const plain=t=>(t||"").toLowerCase().replace(/['’]/g,"").replace(/[^\p{L}\p{N}]+/gu," ").trim();
// Her own words, also as a microphone hears them: of four and more at least three in four are in what she says.
const hers=(w,saying)=>{const s=" "+plain(saying)+" ",all=[...new Set(w.split(" "))];return s.includes(" "+w+" ")||all.length>3&&all.filter(x=>s.includes(" "+x+" ")).length>=all.length*.75};
// -> whether it stops her, and his words, for the next hearing.
const stopsVoice=(t,both,before,saying)=>{const w=plain(both??t);if(!w)return[false,[]];if(CALLS.test(w)&&w.split(" ").length<4)return[true,[]];
 const his=[...new Set(w.split(" "))].filter(x=>!FILLER.has(x));if(!his.length||hers(w,saying))return[false,[]];
 let same=0;while(same<his.length&&his[same]===before[same])same++;return[same>(both==null?2:1)||his.length>2&&both!=null&&w===plain(t)||same===1&&his.length===1&&before.length===1&&NOES.test(w),his]};
// A turn under stt_min_speech_ms is a sound, or one word of his: "stop" measured 175 ms, and such turns were
// thrown away unheard while he asked whether he was heard. The ear is asked, and only words that both of its ears
// heard alike count, or a command in what both heard: one ear made "Stop it" of 4 of 51 short stops, and no noise
// of 829 gave both a command.
const unsure=(t,m)=>m.short&&(m.both==null||plain(m.both)!==plain(t)&&!CALLS.test(plain(m.both)));
// --- A turn of his, in numbers.
// Asked ahead after so much of his silence (0: never), so many times a turn.
const AHEAD_MS=cfg.ahead_ms||0,AHEAD_MAX=4;
const STT_REDEEM_MS=cfg.stt_redemption_ms??750,STT_MIN_SPEECH_MS=cfg.stt_min_speech_ms??250;
const STT_MAX_REDEEM_MS=Math.max(STT_REDEEM_MS,cfg.stt_max_redemption_ms??2500);
const STT_WHOLE_MS=Math.min(STT_MAX_REDEEM_MS,Math.max(STT_REDEEM_MS,1200)),STT_SAID_MS=Math.min(STT_MAX_REDEEM_MS,STT_WHOLE_MS+500);
// Pre-roll: milliseconds of audio kept before detected onset at the head of every turn
// WAV (console.voice_stt_preroll_ms, default 500). The ring is sized preroll + slack so a
// confirmed onset always finds its head inside it.
const STT_PREROLL_MS=cfg.stt_preroll_ms??500;
// pause of 150 ms, and of no more than the last 6 s.
const STT_OVER_S=300*16,STT_OVER_PAUSE_S=150*16,STT_OVER_MAX_S=6000*16,STT_OVER_WAIT_S=1500*16,STT_OVER_WARY_S=30000*16;
const STT_TURN_MAX_MS=30000,STT_TAIL_MS=400,STT_HOP=400,STT_ONSET_HOPS=3;
const STT_PCM_RATE=16000;
const STT_EOT_TAIL_S=250*16,STT_EOT_MIN_SPEECH_S=650*16,STT_EOT_ASK_S=Math.max(STT_EOT_TAIL_S,Math.min(AHEAD_MS||450,450)*16),STT_EOT_ACT_S=(AHEAD_MS?550:450)*16,STT_EOT_WAIT_MS=700,STT_EOT_SEND_MS=1000,STT_EOT_PROBE2_S=1400*16,STT_EOT_PART_S=500*16,STT_EOT_PART_PRE_S=200*16,STT_EOT_MAX_PCM_S=8*STT_PCM_RATE;
// --- A turn of his. on.live(): the call is open. on.sure(hop): how sure a speech net is of a voice in it, or null. on.speaking(): the voice
// sounds; on.ownVoiceOut: it is taken out of the microphone's sound before it comes here. on.his(): he speaks. on.turn(pcm,meta,heard):
// his turn is over. Optional: on.hear(pcm,meta), an ear quick enough to be asked while the voice sounds, with on.saying(), what it says:
// then only his words end it, else on.his() comes at his first sound; on.quiet() and on.goOn(), the voice stops where it is and goes on from there; on.judge(pcm,signal), whether the sound of a sentence is its end;
// on.tryAhead(turn,pcm,meta), on.early(turn), on.goesOn(): an answer made inside his silence; on.onset(), on.idle(), on.cut(note),
// on.voiced(ms), on.level(rms).
function turns(on){
 const prerollS=Math.max(0,Math.round(STT_PREROLL_MS*16));
 const ringN=prerollS+24576; // preroll + ~1.5 s slack for onset depth and chunk tails
 const ring=new Int16Array(ringN);let ringW=0,ringN2=0;
 const rs={acc:0,fill:0,rate:0,pos:0,last:0}; // resampler state carried across chunks
 let totalIn=0,prevEndS=0,lastTurnEnd=0,turn=null,cand=null,hopBuf=new Int16Array(STT_HOP),hopLen=0,hopStart=0,floor=0.015,pttHeld=false,eotAbort=null,turnSeq=0;
 const abortEot=()=>{eotAbort?.abort();eotAbort=null};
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
 function feed(f32,rate){
  if(!f32||!f32.length)return;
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
   chunks:[head],headS:endS-cnt,appendFrom:endS,speech:carrySpeech,lastActiveEnd:activeEnd??endS,silence:0,firstS,loud:0}}
 function turnPcm(t,keepEnd){
  const keep=Math.max(0,Math.min(keepEnd??totalIn,totalIn)-t.headS);
  let n=0;for(const c of t.chunks)n+=c.length;
  const all=new Int16Array(n);let o=0;for(const c of t.chunks){all.set(c,o);o+=c.length}
  return all.length>keep?all.slice(0,keep):all}
 function finalize(reason,keepEnd){
  const t=turn;if(!t)return;turn=null;abortEot();
  const actualEnd=Math.min(keepEnd??totalIn,totalIn);
  prevEndS=Math.max(prevEndS,actualEnd);
  // How long this turn waited and what ended it, and how soon after the one before he spoke again: whether a wait cut him.
  on.cut?.({end:reason,behind_ms:(totalIn-t.lastActiveEnd)/16,wait_ms:Math.round(t.silence/16),speech_ms:Math.round(t.speech/16),gap_ms:lastTurnEnd?Math.max(0,Math.round((t.firstS-lastTurnEnd)/16)):null});lastTurnEnd=totalIn;
  const pcm=turnPcm(t,actualEnd);
  const meta=turnMeta(t,reason);meta.short=reason!=="ptt"&&meta.speech_ms<STT_MIN_SPEECH_MS;
  on.turn(pcm,meta,t.tried?on.early?.(t)?.heard??null:null)}
 // The transcriber hears a sentence end only with quiet behind it, as much as a cut leaves there.
 const withTail=pcm=>{const all=new Int16Array(pcm.length+Math.max(0,(STT_TAIL_MS-AHEAD_MS)*16));all.set(pcm);return all};
 const turnMeta=(t,reason)=>({preroll_ms:Math.max(0,Math.round((t.firstS-t.headS)/16)),speech_ms:Math.round(t.speech/16),
  silence_ms:reason==="ptt"||reason==="rotate"||reason==="hangup"?0:Math.round(t.silence/16),end_reason:reason,of:t,named:t.named??=[]});
 function eotProbe(t){
  abortEot();
  const ac=new AbortController();eotAbort=ac;
  const mySeq=t.seq,myPause=t.pauseGen;
  t.eotProbes++;t.eotInFlight=true;
  let pcm=turnPcm(t,t.lastActiveEnd+STT_EOT_TAIL_S);
  if(AHEAD_MS&&(t.tries??0)<AHEAD_MAX&&t.partS>t.headS)pcm=pcm.subarray(t.partS-t.headS);
  if(pcm.length>STT_EOT_MAX_PCM_S)pcm=pcm.subarray(pcm.length-STT_EOT_MAX_PCM_S);
  t.judge=Promise.resolve(on.judge(pcm,ac.signal)).catch(()=>({complete:false,fallback:true}))
   .then(a=>{
    if(eotAbort===ac)eotAbort=null;
    if(!on.live()||!turn||turn.seq!==mySeq||turn.pauseGen!==myPause||pttHeld||turn.silence<=0)return;
    turn.eotInFlight=false;
    if(!a||a.fallback===true||typeof a.complete!=="boolean"){
     turn.eotFailed=true;
     const lim=(turn.eotExtended?STT_MAX_REDEEM_MS:STT_REDEEM_MS)*16;
     if(turn.silence>lim)finalize("hangover",Math.min(totalIn,turn.lastActiveEnd+STT_TAIL_MS*16));
     return}
    // With a try under way its words are waited for (vadHop).
    if(a.complete===true){if(turn.silence<STT_EOT_ACT_S||on.early?.(turn)){turn.eotYes=true;return}finalize("eot",Math.min(totalIn,turn.lastActiveEnd+STT_TAIL_MS*16));return}
    turn.eotExtended=true;
    if(turn.silence>STT_MAX_REDEEM_MS*16)finalize("hangover",Math.min(totalIn,turn.lastActiveEnd+STT_TAIL_MS*16));
   });
  startTry(t)}
 // The try begins with the judge, not after its answer: his question leaves 0.67 s after his last word, 0.86
 // before, and her first sound comes after 1.23 s in the middle, 1.49 before. Turns too short for the judge begin
 // it by themselves (vadHop).
 const startTry=t=>{if(!AHEAD_MS||t.tried||t.speech<STT_MIN_SPEECH_MS*16||(t.tries??=0)>=AHEAD_MAX)return;
  t.tried=true;t.tries++;on.tryAhead(t,withTail(turnPcm(t)),turnMeta(t,"try"))};
 function vadHop(hop,startS){
  const p=on.sure(hop);
  let s=0;for(let i=0;i<hop.length;i++){const v=hop[i]/32768;s+=v*v}
  const rms=Math.sqrt(s/hop.length),endS=startS+STT_HOP;on.level?.(rms);
  // Adaptive floor: drops to the quietest recent hop at once, rises ~0.1%/hop toward
  // sustained loudness — speech bursts never lift it, a loud room adapts within ~30 s. It starts at its cap, so the
  // first hop sets it: from a quiet guess the noise of a car opened a turn as the call began.
  floor=Math.min(0.015,Math.max(0.0008,Math.min(Math.max(rms,0.0008),floor*1.0008+0.000004)));
  if(turn)turn.loud=rms>turn.loud?p===null||p>=.5?Math.min(rms,turn.loud*1.1+0.002):turn.loud:turn.loud*0.998;
  const thrOn=p===null?Math.max(floor*4,0.008):p>=.5?!on.ownVoiceOut&&on.speaking()?Math.max(floor*4,0.008):0.008:Infinity;
  const thrOff=p===null?Math.max(floor*2.5,0.005,(turn?.loud??0)*0.22):p>=.35?Math.max(0.005,(turn?.loud??0)*0.22):Infinity;
  if(!turn){
   if(cand){
    if(rms>thrOn){cand.hot++;cand.speech+=STT_HOP;
     if(cand.hot>=STT_ONSET_HOPS){on.onset?.();const over=herTurn();if(over)quiet();else his();openTurn(cand.firstS,totalIn,cand.speech,endS);turn.over=over;cand=null;on.voiced?.(turn.speech/16)}}
    else{cand=null;on.idle?.()}
   }else if(rms>thrOn){cand={firstS:startS,hot:1,speech:STT_HOP}}
  }else{
   if(rms>thrOff){
    if(turn.over&&turn.silence>0)quiet();
    if(turn.silence>0||turn.eotInFlight||turn.eotExtended||turn.eotProbes>0){
     on.goesOn?.();turn.tried=false;abortEot();turn.pauseGen++;turn.eotProbes=0;turn.eotInFlight=false;turn.eotExtended=false;turn.eotFailed=false;turn.eotYes=false}
    if(turn.silence>=STT_EOT_PART_S)turn.partS=startS-STT_EOT_PART_PRE_S;
    turn.speech+=STT_HOP;turn.lastActiveEnd=endS;turn.silence=0;on.voiced?.(turn.speech/16);
    if(!turn.over&&endS-turn.headS>STT_TURN_MAX_MS*16){const{loud}=turn;finalize("rotate",startS);openTurn(startS,totalIn,0,endS);turn.loud=loud}}
   else{turn.silence+=STT_HOP;
    if(!pttHeld&&!turn.over){
     const own=on.early?.(turn)??null;
     if(own?.hanging&&turn.eotYes){turn.eotYes=false;turn.eotExtended=true}
     const whole=turn.eotExtended&&own?.whole,lim=(whole||(turn.eotExtended?STT_MAX_REDEEM_MS:STT_REDEEM_MS))*16;
     if(turn.silence>=AHEAD_MS*16&&!(on.judge&&turn.speech>=STT_EOT_MIN_SPEECH_S))startTry(turn);
     if(turn.eotYes&&turn.silence>=STT_EOT_ACT_S&&(!own||own.hanging===false)){finalize("eot",Math.min(totalIn,turn.lastActiveEnd+STT_TAIL_MS*16))}
     else if(turn.silence>lim+(turn.eotInFlight||own?.asks||turn.eotYes&&own&&own.hanging==null?STT_EOT_WAIT_MS*16:0)){finalize(whole?"whole":"hangover",Math.min(totalIn,turn.lastActiveEnd+STT_TAIL_MS*16))}
     else if(on.judge&&!turn.eotFailed&&!turn.eotInFlight&&turn.speech>=STT_EOT_MIN_SPEECH_S){
      if(turn.eotProbes===0&&turn.silence>=STT_EOT_ASK_S)eotProbe(turn);
      else if(turn.eotProbes===1&&turn.eotExtended&&turn.silence>=STT_EOT_PROBE2_S&&turn.silence<STT_MAX_REDEEM_MS*16)eotProbe(turn);
     }}}
   if(turn?.over)hearOver(turn);
  }
 }
 const herTurn=()=>!!on.hear&&!pttHeld&&on.speaking();
 let still=false,falses=0,falseS=0;
 const quiet=()=>{if(still||!on.quiet)return;if(totalIn-falseS>STT_OVER_WARY_S)falses=0;if(falses<2){still=true;on.quiet()}};
 const goOn=()=>{if(still){still=false;falses++;falseS=totalIn;on.goOn()}};
 const his=()=>{still=false;falses=0;on.his()};
 // A turn that began while she speaks: what it says so far, asked as his sound grows and once when he pauses. Until it says
 // something it holds nothing up, and a pause without words ends it unheard. When she is through it is a turn like any other.
 function hearOver(t){
  if(!herTurn()){t.over=false;return his()}
  if(t.asks){if(t.silence===STT_OVER_WAIT_S)goOn();return}
  const more=t.speech-(t.askedS??0),pause=t.silence===STT_OVER_PAUSE_S&&more>0;
  if(!more&&t.words?.length===0&&t.silence>=STT_OVER_PAUSE_S)goOn();
  if(more>=(t.askedS?Math.max(2560,t.speech>>2):STT_OVER_S)||pause){
   t.asks=true;t.askedS=t.speech;let pcm=turnPcm(t);if(pcm.length>STT_OVER_MAX_S)pcm=pcm.subarray(pcm.length-STT_OVER_MAX_S);
   const m=turnMeta(t,"listen");on.hear(withTail(pcm),m).catch(()=>"").then(w=>{t.asks=false;
    if(turn!==t||!t.over||!on.live())return;
    const[stops,words]=stopsVoice(w,m.both,t.words??[],on.saying());t.words=words;if(stops){t.over=false;t.cutHer=true;return his()}
    if(words.length)return;const own=plain(m.both??w);if(own.includes(" ")&&hers(own,on.saying()))falses=2;
    if(t.silence>0||totalIn-t.firstS>=STT_OVER_WAIT_S)goOn()});return}
  if(t.silence>STT_REDEEM_MS*16||totalIn-t.headS>STT_TURN_MAX_MS*16){turn=null;prevEndS=t.lastActiveEnd;goOn()}}
 // Takes his hand on the button: the turn is his from the press to the release, whatever is silent in it.
 const hold=down=>{pttHeld=!!down;if(down){if(turn){turn.over=false;abortEot();turn.pauseGen++;turn.eotInFlight=false}his()}else if(turn)finalize("ptt",totalIn)};
 return{feed,hold,open:()=>!!turn,held:()=>pttHeld,still:()=>!turn&&!cand,
  busy:()=>!!(turn&&!turn.over||cand||pttHeld),
  // The ears open again: what stood in the buffers before the voice spoke is not the head of his next turn.
  clear(){if(turn)return false;cand=null;hopLen=0;hopStart=prevEndS=totalIn;rs.acc=rs.fill=rs.pos=rs.last=0;return true},
  drop(){on.goesOn?.();abortEot();turn=null;cand=null;goOn()},
  // He hangs up: the turn he is in is cut and told.
  hangUp(){if(turn)finalize(pttHeld?"ptt":"hangup",turn.lastActiveEnd+STT_TAIL_MS*16);pttHeld=false}}}
const heardOf=(text,at,length)=>{const s=text.trim(),n=length>0?s.length*Math.min(1,Math.max(0,at)/length):0;let end=0;
 for(const m of s.matchAll(/\S+/g)){if(m.index+m[0].length>n+.5)break;end=m.index+m[0].length}return s.slice(0,end)};
// Where a stopped sound goes on: x its samples, at the one it stopped on. From the last gap between two words in the 0.7 s before, else half a
// second back.
const backTo=(x,rate,at)=>{at=Math.min(x.length,Math.max(0,Math.round(at)));const w=Math.max(1,Math.round(rate/50)),low=Math.max(0,at-Math.round(rate*.7)),e=[];let top=0;
 for(let i=low;i+w<=at;i+=w){let s=0;for(let j=i;j<i+w;j++)s+=x[j]*x[j];e.push(s);top=Math.max(top,s)}
 for(let k=e.length-6;k>0;k--)if(e[k]<top*.003&&e[k-1]<top*.003)return low+k*w;
 return Math.max(0,at-Math.round(rate/2))};
// --- What he said, as a file.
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
const OPUS={codec:"opus",sampleRate:STT_PCM_RATE,numberOfChannels:1,bitrate:24000,opus:{complexity:5}}; // 5: 9 s are packed in a quarter of the time, to the same size
// At the 48 kHz Ogg counts in: 20 ms a packet, and what the packer puts before the first sample. (Chrome's own header says 104, which is 16 kHz.)
const OPUS_STEP=960,OPUS_SKIP=312;
let opus=null,crcOf=null;
async function opusAsk(){if(opus===null)try{opus=false;opus=(await AudioEncoder.isConfigSupported(OPUS)).supported===true}catch{}}
const wavOf=pcm=>new Blob([wavBlob(pcm)],{type:"audio/wav"});
const soundOf=pcm=>opus?Promise.race([oggOpus(pcm),new Promise((_,no)=>setTimeout(no,2000))]).catch(()=>wavOf(pcm)):wavOf(pcm);
async function oggOpus(pcm){
 const packs=[],end=new Int16Array(640),v=b=>new DataView(b.buffer);
 const enc=new AudioEncoder({error(){},output:c=>{const b=new Uint8Array(c.byteLength);c.copyTo(b);packs.push(b)}});
 enc.configure(OPUS);let at=0;
 for(const data of[pcm,end]){const a=new AudioData({format:"s16",sampleRate:STT_PCM_RATE,numberOfChannels:1,numberOfFrames:data.length,timestamp:at/16*1000,data});enc.encode(a);a.close();at+=data.length}
 await enc.flush();enc.close();
 crcOf??=Uint32Array.from({length:256},(_,i)=>{let c=i<<24;for(let k=0;k<8;k++)c=c<<1^(c<0?0x04c11db7:0);return c});
 const total=OPUS_SKIP+pcm.length*3,serial=Math.random()*2**32>>>0,pages=[];packs.length=Math.min(packs.length,Math.ceil(total/OPUS_STEP));
 const page=(kind,samples,list)=>{const lace=list.flatMap(p=>[...Array(p.length/255|0).fill(255),p.length%255]);let o=27+lace.length;
  const b=new Uint8Array(o+list.reduce((n,p)=>n+p.length,0)),d=v(b);d.setUint32(0,0x4f676753);b[5]=kind;d.setUint32(6,samples,true);d.setUint32(14,serial,true);d.setUint32(18,pages.length,true);
  b[26]=lace.length;b.set(lace,27);for(const p of list){b.set(p,o);o+=p.length}
  let c=0;for(const x of b)c=c<<8^crcOf[c>>>24^x];d.setUint32(22,c>>>0,true);pages.push(b)};
 const text=s=>[...s].map(c=>c.charCodeAt(0)),head=new Uint8Array([...text("OpusHead"),1,1,0,0,0,0,0,0,0,0,0]);
 v(head).setUint16(10,OPUS_SKIP,true);v(head).setUint32(12,STT_PCM_RATE,true);
 page(2,0,[head]);page(0,0,[new Uint8Array([...text("OpusTags"),5,0,0,0,...text("fleet"),0,0,0,0])]);
 for(let i=0;i<packs.length;i+=50){const last=i+50>=packs.length;page(last?4:0,last?total:(i+50)*OPUS_STEP,packs.slice(i,i+50))}
 return new Blob(pages,{type:"audio/ogg"})}
function grammar(draft,text){const seg=text.toLowerCase().trim(),base=seg.replace(/[.!?…,;\s]+$/,""),all=draft?draft+" "+text:text;
 if(CANCEL.includes(base))return["cancel",""];
 if(SEND_RE.test(seg))return["send",all.replace(SEND_STRIP,"").replace(/[\s,;:]+$/,"").trim()];
 return STOP.includes(base)?["stop",""]:["",all]}
// --- What is for the ear.
// Slice-4: only conversational rows may be spoken or replayed. Bracketed status/hook/
// dispatch rows ("[task-released] …", "[from fleet] …"), emoji/symbol-led alerts
// ("📢 …", "⚠️ …"), and JSON payloads are console noise — they must never reach TTS,
// never clear "thinking", and never hijack "repeat".
function speakable(t){const s=(t||"").trim();if(!s||s.startsWith("["))return false;
 if(/^\p{Extended_Pictographic}/u.test(s))return false;
 if(s.startsWith("{")&&s.endsWith("}")){try{JSON.parse(s);return false}catch{}}
 return true}
// Whether a row is for this page's ear. mark: the call a private row was written for (data-call); call: the page's own open call, or
// "". An agent's answer to one call stands in a lane that every page of the front reads: a second page, the page beside the phone, or
// one brought back must not say it aloud, show it over its call, or repeat it. A row without a mark is for whoever listens.
const forEar=(text,mark,call)=>speakable(text)&&(!mark||mark===call);
const numbers={AHEAD_MS,STT_REDEEM_MS,STT_MAX_REDEEM_MS,STT_WHOLE_MS,STT_SAID_MS,STT_EOT_WAIT_MS,STT_EOT_SEND_MS,STT_TURN_MAX_MS,STT_PCM_RATE};
return{numbers,forEar,sentences,pieces,grammar,noise,unsure,plain,stopsVoice,hushes:t=>HUSH.test(plain(t)),turns,heardOf,backTo,opusAsk,soundOf}};
