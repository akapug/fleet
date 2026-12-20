
pub(crate) const DOOR_PAGE: &str = r##"<!doctype html><meta charset=utf-8><title>Decisions</title>
<style>body{font:16px system-ui;max-width:46em;margin:1em auto;padding:0 1em}section{border:1px solid #8884;border-radius:8px;padding:1em;margin:1em 0}
button{margin:.2em;padding:.5em .8em;font:inherit}.why{color:#666}pre{white-space:pre-wrap;font:inherit}.bad{color:#b00}</style>
<section id=chat hidden><h1>Write in <span id=room></span></h1><p class=why>Your words go to the room as yours, the way they would from the chat.</p>
<textarea id=words rows=4 style="width:100%;font:inherit" placeholder="Write to the room"></textarea><br><button id=send>Post</button>
<button id=read>Mark the room read</button> <a id=back>Back to the room</a></section>
<section id=react hidden><h1>React to a message in <span id=rroom></span></h1><p class=why>A second press of the same one takes it off, as in the chat.</p>
<div id=emojis></div></section>
<section id=seat hidden><h1>Seat <span id=sname></span></h1>
<h2>Message it</h2><p class=why>A private message to this seat only, from you. It reads it at its next turn.</p>
<textarea id=dmwords rows=4 style="width:100%;font:inherit" placeholder="Write to the seat"></textarea><br><button id=dmsend>Send</button>
<h2>Kudos</h2><p class=why>A sticker on its mood record. Nothing wakes the seat.</p><div id=stickers></div>
<input id=kwhy style="width:100%;font:inherit" placeholder="What for (optional)">
<h2>Rest it</h2><p class=why>Pause this named seat on your recorded word. A seat mid-turn is stopped and the answer says how. Only an explicit resume starts it again.</p>
<label>Reason (required) <input id=restwhy required style="width:100%;font:inherit"></label><br>
<label>Until (optional) <input id=restuntil placeholder="30m or ISO-8601 UTC instant"></label>
<p class=why>Use a duration (seconds, minutes, hours or days: 30s, 30m, 2h, 1d) or a UTC instant. Blank means no expiry. Expiry wakes nothing.</p>
<button id=restseat>Rest</button><p id=seatcontext class=why></p>
<h2>Hold it</h2><p class=why>Held: no wake reaches it and no beacon nag names it, and rows addressed to it go to its lead. It is the same rest record fleet seat rest writes, in the words "held by owner from the console". Unchecking ends the hold; nothing is woken.</p>
<label><input type=checkbox id=holdbox> Held</label>
<h2>Bring it back</h2><p class=why>Resume starts it again where it left off; relaunch restarts it fresh. Each runs the same command the terminal does.
End rest lifts a rest you put it on; it wakes nothing, so resume it after if it should start.</p>
<button id=resume>Resume</button> <button id=relaunch>Relaunch</button> <button id=endrest>End rest</button>
<h2>Archive it</h2><p class=why>Set this seat aside. It leaves Seats down. Its saved session and settings stay, so a later resume restores it. Unarchive only removes that mark.</p>
<label>Reason (required) <input id=archwhy style="width:100%;font:inherit"></label><br>
<button id=archive>Archive</button> <button id=unarchive>Unarchive</button>
<h2>Rename it</h2><p class=why>The seat's name everywhere it is kept; its old name keeps reaching it. Only a seat that has stopped can be renamed.
Preview says what would move and changes nothing.</p>
<input id=newname placeholder="New name"> <button id=rnpreview>Preview</button> <button id=rnapply>Rename</button></section>
<section id=tray hidden><h1>Launch tray</h1><p class=why>Each opens one session in its own pane, with the command the terminal runs: fleet sessions resume ID --go.</p>
<div id=traylist></div><button id=trayall>Open them all</button></section>
<section id=own hidden><h1 id=ownh></h1><p class=why>Each save runs the verb your terminal would, as you, and keeps a receipt.</p><div id=forms></div>
<a id=ownback>Back to the console</a></section>
<section id=cap hidden><h1>Subagent cap for <span id=capname></span></h1><p id=capline class=why></p>
<p class=why>A number caps the seat or family at that many live subagents; -1 uncaps it; "default" removes its word so the next layer decides.
A day ends the word after that day.</p>
<input id=capn size=8 placeholder="2, -1 or default"> until <input id=capuntil type=date> <input id=capwhy size=40 placeholder="Why (required)">
<button id=capset>Set the cap</button> <a id=capback>Back to capacity</a></section>
<section id=decl hidden><h1>Declare a budget</h1><p class=why>Your colour for a family, until it ends. Seats read it beside the measured one.</p>
<select id=dfam></select> <select id=dcol><option>YELLOW<option>ORANGE<option>RED</select>
<select id=duntil><option value=24h>for 24 hours<option value=7d>for 7 days</select> <input id=dwhy size=40 placeholder="Why (required)">
<button id=dset>Declare</button> <a id=dback>Back to quota</a></section>
<h1>Decisions</h1><button id=signout>Sign out of this browser</button><p id=posture></p><p id=said></p><div id=cards></div>
<script>
const CONSOLE=@@SLOT0@@, STICKERS=@@SLOT1@@, EMOJIS=@@SLOT2@@, PAGE=@@SLOT3@@;
const json=async r=>{let t="";try{t=await r.text()}catch(e){return{error:String(e&&e.message||e||"Read failed")}}let d;try{d=t?JSON.parse(t):null}catch(_){const b=t.trim();return{error:"HTTP "+r.status+(b&&b[0]!=="<"&&b.length<=200?": "+b:(r.statusText?" "+r.statusText:""))}}if(!r.ok)return d&&typeof d==="object"&&!Array.isArray(d)&&d.error?d:{error:"HTTP "+r.status+(r.statusText?" "+r.statusText:"")};return d==null?{error:"HTTP "+r.status+": empty response"}:d};
const get=p=>fetch(p,{credentials:"same-origin"}).then(json,e=>({error:String(e&&e.message||e||"Request failed")}));
const post=(p,b)=>fetch(p,{method:"POST",credentials:"same-origin",headers:{"Content-Type":"application/json",...(PAGE?{"X-Fleet-Page":PAGE}:{})},body:JSON.stringify(b)}).then(json,e=>({error:String(e&&e.message||e||"Request failed")}));
signout.onclick=()=>post("/api/owner/signout",{}).then(a=>{if(a.ok){if(PAGE)location.replace("/");else location.reload()}else{said.textContent=a.error||"Sign out failed.";said.className="bad"}});
const el=(t,txt,cls)=>{const e=document.createElement(t);if(txt)e.textContent=txt;if(cls)e.className=cls;return e};
function done(a){said.textContent=a.error||a.said||(a.delivered===false?"Recorded, not delivered: "+a.delivery_error:"Recorded.");said.className=a.error?"bad":"";draw()}
async function draw(){
 const p=await get("/api/owner/posture");posture.textContent="";
 if(p.error||!p.away){const m=p.error||"Could not read posture.";posture.append(el("span",m,"bad"));if(!said.textContent){said.textContent=m;said.className="bad"}}
 else{posture.append(p.away.state==="away"?"You are marked away. ":"You are here. ");
  const b=el("button",p.away.state==="away"?"I'm back":"I'm away");b.onclick=()=>post("/api/owner/posture",{action:p.away.state==="away"?"back":"away"}).then(done);posture.append(b);}
 const q=await get("/api/decisions");cards.textContent="";
 if(q.error){cards.append(el("p",q.error,"bad"));if(!said.textContent){said.textContent=q.error;said.className="bad"}return}
 if(q.unavailable){cards.append(el("p","The queue is unavailable: "+(q.why||"unknown"),"bad"));return}
 const entries=Array.isArray(q.entries)?q.entries:[];
 if(!entries.length)cards.append(el("p","Nothing is waiting on you."));
 for(const c of entries){const s=el("section");s.append(el("h2",c.title),el("pre",c.context),el("p","asked by "+c.asker+", rev "+c.rev+(c.revised_after_comment?", revised after your comment":""),"why"));
  if(c.replies.length){s.append(el("h3","Replies"));for(const r of c.replies){const a=el("article");a.append(el("p",r.by+" · "+r.ts+(r.rev?" · rev "+r.rev:""),"why"),el("pre",r.text));s.append(a)}}
  if(c.status==="open"){for(const o of c.options){const k=el("button",(o.recommended?"★ ":"")+o.label);k.title=o.consequence;k.onclick=()=>post("/api/decisions/verdict",{id:c.id,choice:o.key,rev:c.rev}).then(done);s.append(k,el("div",o.consequence,"why"));if(o.authorize&&typeof o.authorize==="object"){const a=o.authorize,v=a.value===undefined?"":" "+(typeof a.value==="string"?a.value:JSON.stringify(a.value));s.append(el("div","authorize "+(a.kind||"settings")+" "+(a.action||"")+" "+(a.key||"")+v,"why"))}}
   const t=el("textarea");t.rows=2;t.placeholder="Not yet, tell me more";const n=el("button","Comment");n.onclick=()=>post("/api/decisions/comment",{id:c.id,text:t.value}).then(done);
   const w=el("button","Send as my answer");w.onclick=()=>post("/api/decisions/verdict",{id:c.id,choice:"own-words",comment:t.value,rev:c.rev}).then(done);s.append(t,w,n)}
  else{s.append(el("p","Your answer: "+(c.verdict?c.verdict.label:"")));const d=el("button","Send it again");d.onclick=()=>post("/api/decisions/deliver",{id:c.id}).then(done);s.append(d)}
  cards.append(s)}
}
const Q=new URLSearchParams(location.search);
function form(title,fields,go){const s=el("section");s.append(el("h2",title));const v={};
 for(const [k,label,kind,opts] of fields){const l=el("label",label+" ");let i;
  if(kind==="select"){i=el("select");for(const o of opts){const op=el("option",o);op.value=o;i.append(op)}}
  else{i=el("input");i.type=kind||"text";if(opts!==undefined)i.value=opts}
  i.id="f_"+title.replace(/[^A-Za-z0-9]/g,"")+"_"+k;v[k]=i;l.append(i);s.append(l,el("br"))}
 const b=el("button","Save");b.onclick=()=>post(...go(v)).then(done);s.append(b);forms.append(s)}
const num=x=>x===""?undefined:Number(x), list=x=>x.split(",").map(w=>w.trim()).filter(Boolean);
function own(head){document.getElementById("own").hidden=false;ownh.textContent=head;ownback.href=CONSOLE||"";ownback.hidden=!CONSOLE}
if(Q.get("project")){const P=Q.get("project");own("Project "+P);
 form("Light",[["colour","Colour","select",["green","yellow","orange","red","clear"]],["reason","Reason"]],v=>["/api/owner/projects/state",{name:P,colour:v.colour.value,reason:v.reason.value}]);
 form("Team",[["add","Add (SEAT:ROLE:FAMILY, comma separated)"],["remove","Remove (SEAT, comma separated)"],["role","Change role (SEAT:ROLE)"],["expect","Team version shown","number",Q.get("team_v")||""],["reason","Reason"]],
  v=>["/api/owner/projects/team",{name:P,add:list(v.add.value),remove:list(v.remove.value),role:list(v.role.value),expect:num(v.expect.value),reason:v.reason.value}]);
 form("Ship mode",[["mode","Mode","select",["gated","fast"]],["hours","Hours (fast only)","number"],["because","Because"]],
  v=>["/api/owner/ship/mode",{project:P,mode:v.mode.value,hours:num(v.hours.value),because:v.because.value}])}
if(Q.get("model")!==null){const M=Q.get("model")||"";own(M?"Model "+M:"Model role");
 form("Role",[["name","Model","text",M],["role","Role","select",(Q.get("roles")||"").split(",").filter(Boolean)],["because","Because"]],v=>["/api/owner/models",{action:"set",name:v.name.value,role:v.role.value,because:v.because.value}]);
 if(M){
 form("Move",[["action","Move","select",["promote","demote","drop","trial","unrank"]],["because","Because"]],v=>["/api/owner/models",{action:v.action.value,name:M,because:v.because.value}]);
 form("Rank",[["rank","Your rank","number"],["because","Because"]],v=>["/api/owner/models",{action:"rank",name:M,rank:num(v.rank.value),because:v.because.value}])}}
if(Q.get("proposal")!==null){const N=Number(Q.get("proposal"));own("Model proposal "+N);
 form("Answer",[["action","Answer","select",["approve","reject"]],["because","Because"]],v=>["/api/owner/models",{action:v.action.value,index:N,because:v.because.value}])}
if(Q.get("tree")!==null){const T=Q.get("tree");own("Review tree");
 form("Tree",[["words","Rungs in order (comma separated; wait-for-reset last)","text",T],["because","Because"]],
  v=>["/api/owner/models",{action:"tree-set",tree:list(v.words.value),because:v.because.value}])}
if(Q.get("setting")){const K=Q.get("setting");own("Setting "+K);
 if(K==="console.lan_name")forms.append(el("p","LAN access is off by default. Enable it only on a trusted network: the read-only page sends your session cookie over plain HTTP."));
 form("Value",[["value","Value as the verb takes it"],["project","Project (blank for every project)"],["because","Because"]],
  v=>["/api/owner/settings",Object.assign({key:K,value:v.value.value,because:v.because.value},v.project.value?{project:v.project.value}:{})])}
const C=new URLSearchParams(location.search).get("cap");
async function capnow(){const a=await get("/api/owner/capacity?name="+encodeURIComponent(C));
 capline.textContent=a.error||("Now: "+(a.limit===null?"uncapped":a.limit)+", from "+a.source+(a.word?"; its word: "+a.word:""))}
if(C){cap.hidden=false;capname.textContent=C;capback.href=CONSOLE?CONSOLE+"capacity":"";capback.hidden=!CONSOLE;capnow();
 capset.onclick=()=>{const v=capn.value.trim();if(!v)return;const n=v==="default"?v:Number(v);
  post("/api/owner/capacity/set",{name:C,n:n,until:capuntil.value||null,because:capwhy.value}).then(a=>{done(a);capnow()})}}
if(new URLSearchParams(location.search).get("declare")){decl.hidden=false;dback.href=CONSOLE?CONSOLE+"quota":"";dback.hidden=!CONSOLE;
 get("/api/owner/burn/families").then(a=>{if(a.error){said.textContent=a.error;said.className="bad";return}for(const f of a.families||[])dfam.append(el("option",f))});
 dset.onclick=()=>post("/api/owner/burn/declare",{family:dfam.value,colour:dcol.value,until:duntil.value,reason:dwhy.value}).then(done)}
const R=new URLSearchParams(location.search).get("room");
if(R){chat.hidden=false;room.textContent=R;back.href=CONSOLE?CONSOLE+"chat/"+encodeURIComponent(R):"";back.hidden=!CONSOLE;
 send.onclick=()=>{if(!words.value.trim())return;post("/api/owner/chat",{room:R,text:words.value}).then(a=>{if(!a.error)words.value="";done(a)})};
 read.onclick=()=>post("/api/owner/chat/read",{room:R}).then(done)}
const ROW=Q.get("row"),SEAT=Q.get("seat");
if(R&&ROW){react.hidden=false;rroom.textContent=R;for(const e of EMOJIS){const k=el("button",e);k.onclick=()=>post("/api/owner/react",{room:R,id:ROW,emoji:e}).then(done);emojis.append(k)}}
const TRAY=(Q.get("tray")||"").split(",").filter(Boolean);
if(TRAY.length){tray.hidden=false;const go=id=>post("/api/owner/launch",{session:id});
 for(const id of TRAY){const p=el("p");const k=el("button","Open "+id.slice(0,8));k.onclick=()=>go(id).then(done);p.append(k," ",el("code","fleet sessions resume "+id+" --go"));traylist.append(p)}
 trayall.onclick=async()=>{if(!confirm("Open all "+TRAY.length+" sessions, one pane each?"))return;for(const id of TRAY){const a=await go(id);done(a);if(a.error)break}}}
if(SEAT){seat.hidden=false;sname.textContent=SEAT;
 restwhy.value=Q.get("because")||"";restuntil.value=Q.get("until")||"";
 const requested=Q.get("action");
 holdbox.checked=Q.get("held")==="1";
 holdbox.onchange=()=>post("/api/owner/seat",{seat:SEAT,action:holdbox.checked?"hold":"unhold"}).then(done);
 if(["rest","end-rest","hold","unhold","resume","relaunch","archive","unarchive"].includes(requested))seatcontext.textContent="Requested: "+requested+". Review the seat and press its button to confirm; this link changes nothing.";
 restseat.onclick=()=>{if(!restwhy.value.trim()){said.textContent="A reason is required to rest a seat.";said.className="bad";return}
  if(!confirm("Rest "+SEAT+"? A seat mid-turn is stopped now. Nothing is woken."))return;
  post("/api/owner/seat",{seat:SEAT,action:"rest",because:restwhy.value,until:restuntil.value}).then(done)};
 dmsend.onclick=()=>{if(!dmwords.value.trim())return;post("/api/owner/dm",{seat:SEAT,text:dmwords.value}).then(a=>{if(!a.error)dmwords.value="";done(a)})};
 for(const w of STICKERS){const k=el("button",w);k.onclick=()=>post("/api/owner/kudos",{seat:SEAT,sticker:w,why:kwhy.value}).then(done);stickers.append(k)}
 resume.onclick=()=>confirm("Resume "+SEAT+" now?")&&post("/api/owner/seat",{seat:SEAT,action:"resume"}).then(done);
 relaunch.onclick=()=>confirm("Relaunch "+SEAT+" now? It restarts fresh.")&&post("/api/owner/seat",{seat:SEAT,action:"relaunch"}).then(done);
 endrest.onclick=()=>confirm("End "+SEAT+"'s rest now? Nothing is woken.")&&post("/api/owner/seat",{seat:SEAT,action:"end-rest"}).then(done);
 archive.onclick=()=>{if(!archwhy.value.trim()){said.textContent="A reason is required to archive a seat.";said.className="bad";return}
  if(!confirm("Archive "+SEAT+"? Its session and settings stay."))return;
  post("/api/owner/seat",{seat:SEAT,action:"archive",because:archwhy.value}).then(done)};
 unarchive.onclick=()=>confirm("Unarchive "+SEAT+"? Nothing is started.")&&post("/api/owner/seat",{seat:SEAT,action:"unarchive"}).then(done);
 const rn=apply=>{const n=newname.value.trim();if(!n)return;if(apply&&!confirm("Rename "+SEAT+" to "+n+"?"))return;
  post("/api/owner/seat/rename",{seat:SEAT,new:n,apply:apply}).then(done)};
 rnpreview.onclick=()=>rn(false);rnapply.onclick=()=>rn(true);}
draw()
</script>"##;

pub(crate) const FORMS_PAGE: &str = r##"<!doctype html><meta charset=utf-8><title>Your switches</title>
<style>body{font:16px system-ui;max-width:46em;margin:1em auto;padding:0 1em}section{border:1px solid #8884;border-radius:8px;padding:1em;margin:1em 0}
button{margin:.2em;padding:.5em .8em;font:inherit}.why{color:#666}pre{white-space:pre-wrap;font:inherit}.bad{color:#b00}input,textarea,select{font:inherit;max-width:100%;box-sizing:border-box}</style>
<p><a id=home>Back to the console</a></p>
<section id=piece hidden><h1>Piece <span id=pname></span></h1><p id=pstate class=why></p><pre id=pplan></pre>
<input id=pwhy size=40 placeholder="Why (required)"> <button id=pgo></button></section>
<section id=skill hidden><h1>Skill <span id=sname></span></h1><p id=sstate class=why></p>
<p class=why>Off renames its folder to NAME.disabled, which no harness loads; on renames it back. Take out moves it into its home's .trash folder, never deletes it.</p>
<button id=stoggle></button> <button id=sout>Take it out</button></section>
<section id=acct hidden><h1 id=atitle></h1><p class=why>A field you leave as it is keeps what is on file. No key, token or password goes here: fleet refuses one.</p>
<div id=afields></div><button id=asave>Save</button> <button id=arm hidden>Remove it from the list</button></section>
<section id=cfg hidden><h1>Config <span id=cpath></span></h1><p id=cstate class=why></p>
<textarea id=ctext rows=24 style="width:100%;font:13px ui-monospace,monospace"></textarea><br><button id=csave>Save</button>
<h2>Backups of it</h2><div id=cbacks></div></section>
<section id=tog hidden><h1>Switch <span id=tgname></span></h1><p id=tgstate class=why></p>
<input id=tgwhy size=40 placeholder="Why (optional)"> <button id=tggo></button></section>
<section id=frc hidden><h1>Force move <span id=frow></span></h1><p id=fstate class=why></p>
<p class=why>Moves the row past a missing or UNKNOWN proof (rest, custody, a live claim). The old holder is fenced off it and it and the lead are told, with your reason and the undo.</p>
To seat <input id=fto size=20> Why <input id=fwhy size=40 placeholder="Why (required)"> <button id=fgo>Force move</button></section>
<section id=dial hidden><h1>Guard refusals before a seat is told</h1><p id=dstate class=why></p>
<input id=dnum type=number min=2 max=50 size=4> <button id=dset>Set</button></section>
<section id=reboot hidden><h1>Next reboot</h1><p id=rnext class=why></p><p>Start from <select id=rpreset></select></p><div id=rseats></div>
<button id=rsave>Save the plan</button> <button id=rclear>Clear it</button></section>
<section id=furl hidden><h1>Furloughed seats</h1><p class=why>A furlough rests seats until it is recalled. Recall wakes its seats now,
as the terminal's <code>fleet recall</code> does.</p><div id=flist></div></section>
<section id=task hidden><h1>Task <span id=tname></span></h1>
<textarea id=twords rows=4 style="width:100%" placeholder="Your comment on this task"></textarea><br><button id=tsend>Comment</button>
<p class=why>Newest first.</p><div id=tnotes></div></section>
<section id=store hidden><h1>Rules waiting for you</h1><p class=why>Approve makes a rule live for every seat. Reject retires it in place,
with your reason. Each is the store's own writer.</p><div id=slist></div></section>
<section id=inj hidden><h1>Injected note <span id=iname></span></h1><p class=why>Demote, pin and retire need a reason. Rescope names
its owner (- for none). Reword sets the line it fires as; keywords replaces what it fires on.</p>
<p><select id=iact><option>demote<option>undemote<option>pin<option>retire<option>rescope<option>reword<option>keywords</select>
<input id=iproj placeholder="Project (blank for every project)"></p><p><input id=ireason size=50 placeholder="Why"></p>
<p><input id=iowner placeholder="Owner (rescope)"> <input id=ikw size=40 placeholder="Keywords, comma separated (keywords)"></p>
<textarea id=itext rows=3 style="width:100%" placeholder="The line it fires as (reword)"></textarea><br><button id=igo>Do it</button></section>
<section id=mods hidden><h1>Fleet pieces</h1><p id=mmeta class=why></p><p>Presets: <span id=mpre></span></p><div id=mloo></div>
<div id=mlist></div></section>
<section id=homes hidden><h1>Credential homes</h1><p class=why>Fleet prepares, checks and moves the folders only. Every login is yours
to run, and no key or token is touched here.</p><div id=hlist></div><h2>Prepare a new home</h2>
<select id=hprov><option>claude<option>codex</select> <input id=hemail placeholder="The account's email"> <button id=hnew>Prepare it</button></section>
<section id=sess hidden><h1>Session <span id=ssid></span></h1><h2>Re-home it</h2><p class=why>Changes the folder its resume opens in.
The transcript is not moved.</p><input id=scwd size=50 placeholder="/the/full/path"> <button id=scset>Re-home</button>
<button id=screset>Undo the re-home</button><h2>Optimize it</h2><p class=why>Makes a new, smaller copy you can resume; the original is
never changed. Preview says what it would drop.</p><select id=spre><option value=lean>lean<option value=window20k>window20k<option
value=window>window (tokens)</select> <input id=stok type=number placeholder="Tokens (window)"> <button id=sprev>Preview</button>
<button id=srun hidden>Make the copy</button><pre id=sest></pre></section>
<section id=reset hidden><h1>Codex reset <span id=rename></span></h1>
<p id=rbank class=why></p><p class=why>Redeem one banked weekly reset for this pooled account. No other account changes.
The reset writer checks the fresh reading again; an uncertain vendor outcome is not a success.
Until the vendor reset caller is wired, the button refuses and changes no count: use Orca's own Redeem button.</p>
<button id=rredeem>Redeem one banked reset</button></section>
<p id=said></p>
<script>
const CONSOLE=@@SLOT0@@, Q=new URLSearchParams(location.search);
const json=async r=>{let t="";try{t=await r.text()}catch(e){return{error:String(e&&e.message||e||"Read failed")}}let d;try{d=t?JSON.parse(t):null}catch(_){const b=t.trim();return{error:"HTTP "+r.status+(b&&b[0]!=="<"&&b.length<=200?": "+b:(r.statusText?" "+r.statusText:""))}}if(!r.ok)return d&&typeof d==="object"&&!Array.isArray(d)&&d.error?d:{error:"HTTP "+r.status+(r.statusText?" "+r.statusText:"")};return d==null?{error:"HTTP "+r.status+": empty response"}:d};
const showErr=a=>{if(a&&a.error&&!said.textContent){said.textContent=a.error;said.className="bad"}return a};
const post=(p,b)=>fetch(p,{method:"POST",credentials:"same-origin",headers:{"Content-Type":"application/json"},body:JSON.stringify(b)}).then(json,e=>({error:String(e&&e.message||e||"Request failed")}));
const get=p=>fetch(p,{credentials:"same-origin"}).then(json,e=>({error:String(e&&e.message||e||"Request failed")})).then(showErr);
const iso=t=>{if(!Number.isFinite(t))return"";const d=new Date(t*1000);return Number.isNaN(d.getTime())?"":d.toISOString()};
const el=(t,txt,cls)=>{const e=document.createElement(t);if(txt!==undefined)e.textContent=txt;if(cls)e.className=cls;return e};
home.href=CONSOLE?(Q.has("codex-reset")?CONSOLE+"quota":CONSOLE):"";home.hidden=!CONSOLE;
function done(a){said.textContent=a.error||a.said||"Done.";said.className=a.error?"bad":"";draw()}
async function draw(){
 if(Q.get("piece")){piece.hidden=false;const a=await get("/api/owner/piece?name="+encodeURIComponent(Q.get("piece")));pname.textContent=Q.get("piece");
  pstate.textContent=a.error||((a.installed?"Installed. ":"Uninstalled (run "+a.run+"). ")+a.doc);pplan.textContent=(a.plan||[]).join("\n");
  pgo.textContent=a.installed?"Uninstall it":"Put it back";pgo.hidden=!!a.error||!!a.refused;if(a.refused)pplan.textContent+="\n"+a.refused;
  pgo.onclick=()=>{if(!pwhy.value.trim()){said.textContent="Say why first.";return}
   post("/api/owner/piece",{name:Q.get("piece"),action:a.installed?"uninstall":"restore",because:pwhy.value}).then(done)}}
 if(Q.get("skill")){skill.hidden=false;const a=await get("/api/owner/skill?path="+encodeURIComponent(Q.get("skill")));
  sname.textContent=a.name||Q.get("skill");sstate.textContent=a.error||((a.disabled?"Off":"On")+", in "+a.home+(a.release?". It ships with the release, so it changes with a land, not here.":""));
  stoggle.textContent=a.disabled?"Turn it on":"Turn it off";stoggle.hidden=sout.hidden=!!a.error||a.release;
  stoggle.onclick=()=>post("/api/owner/skill",{path:a.path,action:"toggle"}).then(a2=>{if(a2.new_path)Q.set("skill",a2.new_path);done(a2)});
  sout.onclick=()=>confirm("Move "+a.name+" into the .trash folder?")&&post("/api/owner/skill",{path:a.path,action:"take-out"}).then(done)}
 if(Q.has("account")){acct.hidden=false;const id=Q.get("account");const a=await get("/api/owner/accounts?id="+encodeURIComponent(id));
  atitle.textContent=id?"Account "+id:"Add an account";afields.textContent="";if(a.error){said.textContent=a.error;said.className="bad";return}
  if(!a.editable){said.textContent="Read only here: "+a.reason;asave.hidden=true;arm.hidden=true}
  const row=a.row||{};const box={};const idf=document.createElement("input");idf.readOnly=!a.editable;if(!id){afields.append("Id ",idf,document.createElement("br"))}
  for(const [k,label] of a.fields){const i=document.createElement("input");i.size=50;i.value=row[k]==null?"":row[k];i.readOnly=!a.editable;box[k]=i;afields.append(label+" ",i,document.createElement("br"))}
  arm.hidden=!id||!a.editable;asave.onclick=()=>{const f={};for(const k in box)if(String(row[k]==null?"":row[k])!==box[k].value)f[k]=box[k].value;
   post("/api/owner/accounts",{action:"save",id:id||idf.value.trim(),fields:f,revision:a.revision}).then(done)};
  arm.onclick=()=>confirm("Remove "+id+" from the list of accounts we pay for? The account itself is untouched.")&&post("/api/owner/accounts",{action:"remove",id:id,revision:a.revision}).then(done)}
 if(Q.get("config")){cfg.hidden=false;const p=Q.get("config");cpath.textContent=p;const a=await get("/api/owner/config?path="+encodeURIComponent(p));
  cstate.textContent=a.error||(a.editable?"Saving backs it up first, checks it reads, then writes it in one step.":"Read only: "+a.reason);
  if(!a.error)ctext.value=a.content;ctext.readOnly=!a.editable;csave.hidden=!!a.error||!a.editable;csave.onclick=()=>post("/api/owner/config",{path:p,content:ctext.value,revision:a.revision}).then(done);
  cbacks.textContent="";for(const b of a.editable?a.backups||[]:[]){const k=document.createElement("button");k.textContent="Put back "+b.at;k.onclick=()=>confirm("Put this backup back over the file? What is there now is backed up first.")&&post("/api/owner/config/restore",{backup:b.backup,path:p,revision:a.revision}).then(done);cbacks.append(k)}
  if(!a.editable&&(a.backups||[]).length)cbacks.textContent=a.backups.length+" kept; a read-only file is not put back here.";else if(!(a.backups||[]).length)cbacks.textContent="None yet."}
 if(Q.get("toggle")){tog.hidden=false;const n=Q.get("toggle");tgname.textContent=n;const a=await get("/api/owner/toggle?name="+encodeURIComponent(n));
  const t=(a.toggles||{})[n]||{};tgstate.textContent=a.error||(t.status==="UNKNOWN"?"UNKNOWN: its setting did not read, so it is neither on nor off here.":(t.enabled?"On":"Off")+" ("+t.key+" = "+JSON.stringify(t.value)+").");
  tggo.hidden=!!a.error||t.status==="UNKNOWN";tggo.textContent=t.enabled?"Turn it off":"Turn it on";
  tggo.onclick=()=>post("/api/owner/toggle",{name:n,action:t.enabled?"off":"on",expected:t.enabled,because:tgwhy.value}).then(done)}
 if(Q.get("force")){frc.hidden=false;const r=Q.get("force");frow.textContent=r;const a=await get("/api/owner/force-move?row="+encodeURIComponent(r));
  fstate.textContent=a.error||("Held by "+(a.owner||"nobody")+(a.claimed?" ("+a.claimed+")":"")+".");fgo.hidden=!!a.error;
  fgo.onclick=()=>fwhy.value.trim()&&fto.value.trim()?post("/api/owner/force-move",{row:r,to:fto.value.trim(),reason:fwhy.value,expected:a.owner}).then(done):alert("Name the seat and say why.")}
 if(Q.get("dial")){dial.hidden=false;const a=await get("/api/owner/friction/dial?x=1");dstate.textContent=a.error||("Now "+a.value+(a.authored?", set by "+a.by:", the default")+". From "+a.min+" to "+a.max+".");
  dnum.value=a.value;dset.onclick=()=>post("/api/owner/friction/dial",{value:Number(dnum.value),expected:a.value}).then(done)}
 if(Q.get("reboot")){reboot.hidden=false;rnext.textContent="Reading the card the plan is checked against...";const a=await get("/api/owner/reboot-plan?x=1");if(a.error){rnext.textContent=a.error;return}
  rnext.textContent=a.next+((a.notes&&a.notes.length)?" "+a.notes.join(" "):"");rpreset.textContent="";for(const p of a.presets||[]){const o=document.createElement("option");o.value=p.id;o.textContent=p.label;rpreset.append(o)}
  rpreset.value=(a.plan&&a.plan.preset)||a.default_preset;const pick={};
  const fill=()=>{rseats.textContent="";const base=a.fills[rpreset.value]||{};for(const r of a.seats||[]){const s=document.createElement("select");
   for(const c of ["resume","idle","down"]){const o=document.createElement("option");o.textContent=c;s.append(o)}
   s.value=(a.plan&&a.plan.preset===rpreset.value&&a.plan.seats[r.seat])||base[r.seat]||r.choice;pick[r.seat]=s;
   const d=document.createElement("div");d.append(s," "+r.seat+" ("+(r.project||"no project")+", "+r.state+")");rseats.append(d)}};fill();rpreset.onchange=fill;
  rsave.onclick=()=>{const seats={};for(const k in pick)seats[k]=pick[k].value;post("/api/owner/reboot-plan",{action:"save",preset:rpreset.value,seats:seats}).then(done)};
  rclear.onclick=()=>post("/api/owner/reboot-plan",{action:"clear"}).then(done)}
 if(Q.get("furlough")){furl.hidden=false;const a=await get("/api/owner/furlough?x=1");flist.textContent="";
  if(a.error||a.state!=="ok")flist.append(el("p",a.error||a.why||"The furlough card did not read.","bad"));
  else{for(const s of a.seats||[]){const u=s.until?iso(s.until):"";flist.append(el("p",s.seat+": "+(u?"until "+u.slice(0,16)+" UTC":(s.until?"until "+s.until:"until recalled"))+(s.because?". "+s.because:"")))}
   const live=(a.epochs||[]).filter(e=>e.live&&!e.woken_at);
   for(const e of live){const k=el("button","Recall "+e.epoch+(e.members.length?" ("+e.members.length+")":""));
    k.onclick=()=>confirm("Recall "+e.epoch+"? Its seats wake now.")&&post("/api/owner/furlough/recall",{epoch:e.epoch}).then(done);
    flist.append(el("p",(e.because||"")+(e.members.length?" Seats: "+e.members.join(", ")+".":""),"why"),k)}
   if(!(a.seats||[]).length&&!live.length)flist.append(el("p","No seats are furloughed."))}}
 if(Q.get("task")){task.hidden=false;const id=Q.get("task");tname.textContent=id;tnotes.textContent="Reading its comments...";
  const a=await get("/api/owner/task/notes?id="+encodeURIComponent(id));tnotes.textContent="";
  if(a.error||a.unavailable)tnotes.append(el("p",a.error||a.why||"The comments did not read.","bad"));
  else{for(const c of (a.comments||[]).slice().reverse()){const d=document.createElement("article"),ts=c.ts_epoch?iso(c.ts_epoch):"";d.append(el("p",(c.author||c.by||"?")+" · "+(ts?ts.slice(0,16)+" UTC":(c.ts||"")),"why"),el("pre",c.text));tnotes.append(d)}
   if(!(a.comments||[]).length)tnotes.append(el("p","No comments yet.","why"))}
  tsend.onclick=()=>{if(!twords.value.trim())return;post("/api/owner/task/comment",{id:id,text:twords.value}).then(a2=>{if(!a2.error)twords.value="";done(a2)})}}
 if(Q.get("store")){store.hidden=false;const a=await get("/api/owner/store/review?x=1");slist.textContent="";
  if(a.unavailable||a.error)slist.append(el("p",a.error||"The store review did not read.","bad"));
  else{if(!(a.entries||[]).length)slist.append(el("p","Nothing waits for your review."));
   for(const e of a.entries||[]){const d=document.createElement("section");d.append(el("h3",e.id),el("p",e.type+", "+e.status+", "+(e.scope||"global")+(e.source?", captured "+e.source:"")+(e.captured_ts?" "+e.captured_ts:"")+(e.xrev_by?", read by "+e.xrev_by:""),"why"),el("pre",e.statement));
    const ok=el("button","Approve");ok.onclick=()=>post("/api/owner/store/confirm",{id:e.id,type:e.type}).then(done);
    const why=document.createElement("input");why.size=40;why.placeholder="Why reject it";
    const no=el("button","Reject");no.onclick=()=>post("/api/owner/store/reject",{id:e.id,type:e.type,reason:why.value}).then(done);d.append(ok,why,no);slist.append(d)}}}
 if(Q.has("inject")){inj.hidden=false;const id=Q.get("inject");iname.textContent=id;
  igo.onclick=()=>{const b={action:iact.value,id:id};if(ireason.value.trim())b.reason=ireason.value;if(iproj.value.trim())b.project=iproj.value.trim();
   if(iact.value==="rescope")b.owner=iowner.value.trim()||"-";if(iact.value==="reword")b.text=itext.value;
   if(iact.value==="keywords")b.keywords=ikw.value.split(",").map(w=>w.trim()).filter(Boolean);post("/api/owner/inject/act",b).then(done)}}
 if(Q.get("modules")){mods.hidden=false;const a=await get("/api/owner/modules/pieces?x=1");mlist.textContent=mpre.textContent=mloo.textContent="";
  if(a.unavailable||a.error)mmeta.textContent=a.error||a.reason||"The pieces did not read.";
  else{const run=a.loo||{},active=run.state==="active";let on=0,off=0;
   for(const c of a.pieces||[]){if(c.state==="on")on++;else if(c.state==="off")off++;const p=el("p");p.append(el("b",c.id)," "+(c.state||"unknown")+": "+(c.summary||"")+" ");
    if(c.core)p.append(el("span","core, always on","why"));
    else if(c.switchable){const to=c.state==="on"?"off":"on";const k=el("button","Turn "+to);k.disabled=active;
     k.onclick=()=>post("/api/owner/modules/switch",{piece:c.id,state:to,expected:c.state}).then(done);p.append(k)}
    else p.append(el("span",c.why||"not switchable here","why"));mlist.append(p)}
   mmeta.textContent=on+" on, "+off+" off; the core ("+(a.core||[]).join(", ")+") stays on."+((a.reasons||[]).length?" "+a.reasons.join("; "):"");
   for(const n of Object.keys(a.presets||{}).sort()){const k=el("button",n);k.disabled=active;
    k.onclick=()=>confirm("Apply the preset "+n+" to every switchable piece? The core stays on.")&&post("/api/owner/modules/preset",{name:n}).then(done);mpre.append(k)}
   if(active){mloo.append(el("p","Leave-one-out run "+run.run+" ("+run.mode+"), step "+run.step,"why"));const note=document.createElement("input");note.size=40;note.placeholder="What this step cost or broke";mloo.append(note);
    for(const r of a.results||[]){const k=el("button",r);k.onclick=()=>post("/api/owner/modules/loo",{action:"record",run:run.run,step:run.step,result:r,note:note.value}).then(done);mloo.append(k)}
    const nx=el("button","Next step");nx.onclick=()=>post("/api/owner/modules/loo",{action:"next",run:run.run,step:run.step}).then(done);
    const st=el("button","Stop and restore");st.onclick=()=>post("/api/owner/modules/loo",{action:"stop",run:run.run}).then(done);mloo.append(nx,st)}
   else{const m=document.createElement("select");for(const x of a.modes||[]){const o=el("option",x);m.append(o)}const k=el("button","Start a run");
    k.onclick=()=>confirm("Start a "+m.value+" run over every switchable piece that is on now?")&&post("/api/owner/modules/loo",{action:"start",mode:m.value}).then(done);mloo.append(el("span","Leave-one-out: "),m,k)}}}
 if(Q.get("homes")){homes.hidden=false;const a=await get("/api/owner/homes?x=1");hlist.textContent="";
  if(!Array.isArray(a))hlist.append(el("p",(a&&(a.error||(typeof a.unavailable==="string"?a.unavailable:a.why)))||"The homes did not read.","bad"));
  else{const act=(h,what,ask)=>{const k=el("button",what);k.onclick=()=>(!ask||confirm(ask))&&post("/api/owner/homes",{action:what,name:h.name,provider:h.provider}).then(done);return k};
   for(const h of a){const p=el("p");p.append(el("b",h.name)," "+(h.provider||"?")+(h.identity?", "+h.identity:"")+(h.authed?", logged in":", not logged in")+(h.archived?", archived":"")+(h.default?", the default":"")+((h.live_pids||[]).length?", "+h.live_pids.length+" live":"")+" ");
    if(h.broken_alias)p.append(el("span","a broken alias","bad"));
    else if(h.archived)p.append(act(h,"unarchive"));
    else{p.append(act(h,"verify"));if(h.canonical===false)p.append(act(h,"migrate","Rename "+h.name+" to its canonical name? An alias is left behind."));
     if(!h.default)p.append(act(h,"archive","Move "+h.name+" into the archive? It can be restored."))}hlist.append(p)}}
  hnew.onclick=()=>post("/api/owner/homes",{action:"create",provider:hprov.value,email:hemail.value.trim()}).then(done)}
 if(Q.get("session")){sess.hidden=false;const sid=Q.get("session");ssid.textContent=sid;
  scset.onclick=()=>{const c=scwd.value.trim();if(!c)return;confirm("Resume "+sid.slice(0,8)+" in "+c+"? The transcript is not moved.")&&post("/api/owner/cwd",{sid:sid,cwd:c}).then(done)};
  screset.onclick=()=>post("/api/owner/cwd",{sid:sid,cwd:null}).then(done);
  const body=()=>{const b={sid:sid,preset:spre.value};if(spre.value==="window"&&stok.value)b.tokens=Number(stok.value);return b};
  sprev.onclick=()=>post("/api/owner/prune",Object.assign(body(),{dry:true})).then(a2=>{if(a2.error){done(a2);return}sest.textContent=JSON.stringify(a2.estimate||a2,null,1);srun.hidden=false});
  srun.onclick=()=>confirm("Make the smaller copy now? The original is untouched.")&&post("/api/owner/prune",body()).then(a2=>{srun.hidden=true;done(a2)})}
 if(Q.has("codex-reset")){reset.hidden=false;const id=Q.get("codex-reset"),a=await get("/api/owner/codex-reset?member="+encodeURIComponent(id));
  rename.textContent=a.label||"UNKNOWN";const available=a.balance&&a.balance.available;
  rbank.textContent=a.error||a.why||(available==null?"Banked resets unread":available+" banked weekly reset"+(available===1?"":"s"));
  rredeem.hidden=!!a.error||a.why||!available;rredeem.onclick=()=>confirm("Redeem one banked reset for "+(a.label||"this pooled account")+"?")&&post("/api/owner/codex-reset",{member:id}).then(done)}
}
draw()
</script>"##;

#[cfg(test)]
mod tests {
    use super::{DOOR_PAGE, FORMS_PAGE};

    fn script_body(page: &str) -> &str {
        let (_, rest) = page.split_once("<script>").expect("page contains <script>");
        let (js, _) = rest.split_once("</script>").expect("page closes </script>");
        js
    }

    #[test]
    fn forms_page_formats_epoch_timestamps_via_guarded_iso_helper() {
        let js = script_body(FORMS_PAGE);
        assert!(
            !js.contains("new Date(s.until*1000).toISOString()"),
            "furlough list must not call unguarded toISOString() on s.until"
        );
        assert!(
            !js.contains("new Date(c.ts_epoch*1000).toISOString()"),
            "task comments must not call unguarded toISOString() on c.ts_epoch"
        );
        assert!(
            js.contains("Number.isFinite(") && js.contains("Number.isNaN("),
            "iso helper must reject non-finite and invalid dates before toISOString()"
        );
        assert!(
            js.contains("iso(s.until)") && js.contains("iso(c.ts_epoch)"),
            "both furlough until and task ts_epoch must format through iso()"
        );
    }

    #[test]
    fn door_and_forms_pages_handle_non_ok_and_non_json_fetch_responses() {
        for (name, page) in [("DOOR_PAGE", DOOR_PAGE), ("FORMS_PAGE", FORMS_PAGE)] {
            let js = script_body(page);
            assert!(
                !js.contains(".then(r=>r.json())"),
                "{name} must not chain unguarded .then(r=>r.json())"
            );
            assert!(
                !js.contains("(await fetch("),
                "{name} must not bypass safe fetch helper with raw (await fetch(...)).json()"
            );
            assert!(
                js.contains("!r.ok") && js.contains("JSON.parse("),
                "{name} must check !r.ok and parse JSON safely"
            );
            assert!(
                js.contains("said.textContent") && js.contains("said.className=\"bad\""),
                "{name} must report errors into #said with .bad styling"
            );
        }
    }

    #[test]
    fn forms_page_guards_codex_reset_home_href_on_empty_console() {
        let js = script_body(FORMS_PAGE);
        assert!(
            !js.contains("home.href=Q.has(\"codex-reset\")?CONSOLE+\"quota\":CONSOLE||\"\""),
            "FORMS_PAGE must not produce relative \"quota\" href when CONSOLE is empty"
        );
        assert!(
            js.contains("home.href=CONSOLE?(Q.has(\"codex-reset\")?CONSOLE+\"quota\":CONSOLE):\"\""),
            "FORMS_PAGE must guard home.href on non-empty CONSOLE before appending \"quota\""
        );
    }

    #[test]
    fn forms_page_does_not_render_boolean_unavailable_flag_as_homes_error_text() {
        let js = script_body(FORMS_PAGE);
        assert!(
            !js.contains("(a&&(a.error||a.unavailable))||\"The homes did not read.\""),
            "FORMS_PAGE must not pass boolean a.unavailable directly as error text"
        );
        assert!(
            js.contains("typeof a.unavailable===\"string\"?a.unavailable:a.why"),
            "FORMS_PAGE must only display string unavailable/why values and fall back on boolean unavailable"
        );
    }
}
