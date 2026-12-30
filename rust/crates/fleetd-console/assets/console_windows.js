// Imported on a press, to resume this tab, or to offer it the browser's approved window. Only the wait for an approval counts down; no network polling.
// The approval is kept in the browser, so closing the tab does not lose it. A tab writes with it only once it is in that
// tab's own store: from its own request, or by the press on "Use my approved window here". Agents open tabs in this browser too.
const byId=id=>document.getElementById(id), slot="fleet.approved.window";
const hub=byId("hub-window"), ask=byId("ask-window"), check=byId("check-window"), use=byId("use-window");
const kept=()=>{try{return localStorage.getItem(slot)}catch{return null}};
// An end time, or the word the server writes where only he ends it.
const signOut="sign-out", when=until=>until===signOut?"you sign out":new Date(until*1000).toLocaleString();
const lives=until=>until===signOut||+until>Date.now()/1000;
let token, timer, busy=false, failed="";

async function post(action,headers,data={}){
  const response=await fetch("/api/window/"+action,{method:"POST",mode:"same-origin",redirect:"error",
    headers:{"Content-Type":"application/json",...headers},body:JSON.stringify(data)});
  // Only a refusal that says what to do is shown in its own words.
  if(!response.ok)throw Object.assign(Error(),{said:response.status===409&&(await response.json().catch(()=>({}))).error});
  return response;
}

// Each choice keeps the ID shown beside it, never the newest request in the queue.
async function list(panel,action,id){
  const rows=panel.querySelector('[role="status"]'), page={"X-Fleet-Page":document.body.dataset.key};
  rows.textContent="Checking windows…";
  try{
    let refused="";
    if(action)await post(action,page,{id}).catch(e=>{if(!e.said)throw e;refused=e.said});
    const {pending,active}=await (await post("list",page)).json();
    rows.textContent=refused||(pending||active.length?"":"No windows waiting or approved.");
    function row(item,label,choices){
      const p=document.createElement("p");
      p.textContent=`${label} · ${item.address} · until ${when(item.until)} `;
      for(const choice of choices){
        const button=document.createElement("button");
        button.type="button";
        button.textContent=choice;
        button.onclick=()=>list(panel,choice.toLowerCase(),item.id);
        p.append(button);
      }
      rows.append(p);
    }
    if(pending)row(pending,"Code: "+pending.code,["Approve","Decline"]);
    for(const one of active)row(one,one.approved?"Approved "+when(one.approved):"Approved",["End"]);
  }catch{rows.textContent="Could not confirm window status. Refresh windows to check."}
}

function countdown(node,until,expired){
  clearTimeout(timer);
  function tick(){
    const left=Math.ceil(until-Date.now()/1000);
    if(!(left>0)){node.textContent="";expired();return}
    node.textContent=` ${Math.floor(left/60)} min ${left%60} s left`;
    timer=setTimeout(tick,1000);
  }
  tick();
}
// A browser timer holds 24.8 days and fires at once past that, so a longer wait is taken in pieces.
function endAt(until){
  clearTimeout(timer);
  if(until===signOut)return;
  const left=until*1000-Date.now();
  if(left>0)timer=setTimeout(endAt,Math.min(left,2**31-1),until);else forget();
}
// Only for an approval that has ended: its token leaves both stores. No answer is not an end.
function forget(wait){
  clearTimeout(timer);
  if(kept()===(token||sessionStorage.getItem(slot)))try{localStorage.removeItem(slot)}catch{}
  token=null;
  sessionStorage.removeItem(slot);
  sessionStorage.removeItem(slot+".label");
  if(win){
    delete document.body.dataset.key;
    document.querySelector("main").inert=true;
    // One unsigned navigation after revocation, never a reload to gain approval. A press waits until its words are read.
    setTimeout(()=>location.reload(),wait);
  }else{
    ask.hidden=false;
    check.hidden=use.hidden=true;
    hub.querySelector("p").textContent="Approval ended, expired or declined.";
  }
}
function waiting(until){
  ask.hidden=use.hidden=true;
  check.hidden=false;
  hub.querySelector("p").textContent=sessionStorage.getItem(slot+".label")||"Check approval to continue.";
  countdown(hub.querySelector(".remaining"),until,()=>{
    hub.querySelector("p").textContent="Time’s up. Check whether your device approved it.";
  });
}
function headers(){
  if(!token||token!==sessionStorage.getItem(slot)||!lives(byId("approved-window")?.dataset.until)){
    forget(5000);throw Object.assign(Error(),{said:"This window's approval has ended. Nothing was recorded."});
  }
  return {"X-Fleet-Window":token};
}
// An EventSource sends no header, so an approved window reads the same change stream with its token.
function follow(url){
  const stop=new AbortController(), heard={};let wait=5000;
  (async()=>{
    // A wait the stream told us lasts for this one ask: a stream that does not answer it (the console gone, a restart)
    // brings the long wait back, so a told 100 ms never turns into ten asks a second at a server that is not there.
    while(!stop.signal.aborted){
      let sent;
      try{sent=headers()}catch{return}
      try{
        const res=await fetch(url,{mode:"same-origin",redirect:"error",cache:"no-store",headers:sent,signal:stop.signal});
        if(!res.ok)return;
        const from=res.body.pipeThrough(new TextDecoderStream()).getReader();
        for(let text="",part;!(part=await from.read()).done;){
          const said=(text+part.value).split("\n\n");
          text=said.pop();
          for(const one of said){wait=+(/retry: (\d+)/.exec(one)?.[1]??wait);const [,name,data]=/event: (.*)\ndata: (.*)/.exec(one)||[];heard[name]?.({data})}
        }
      }catch{}
      // What this stream told us spends itself on the one ask that follows; the long wait stands ready for an ask the
      // console does not answer (gone, restarting), so a told 100 ms never becomes ten asks a second at nothing.
      const at=wait;wait=5000;
      await new Promise(go=>setTimeout(go,at));
    }
  })();
  return {addEventListener:(name,f)=>{heard[name]=f},close:()=>stop.abort()};
}
// Keep console.js's swap, including its draft and scroll restoration. Never run fetched scripts.
async function approvedPage(){
  const current=token;
  if(!current)return;
  try{
    const res=await fetch(location.href,{mode:"same-origin",redirect:"error",cache:"no-store",headers:{"X-Fleet-Window":current}});
    const page=new DOMParser().parseFromString(await res.text(),"text/html");
    if(token!==current)return;
    const main=page.querySelector("main"), line=main?.querySelector("#approved-window");
    if(!res.ok||!lives(line?.dataset.until)||main.dataset.page!==document.querySelector("main").dataset.page){
      if((await (await post("status",{"X-Fleet-Window":current})).json()).state==="ended")return forget();
      throw Error();
    }
    try{localStorage.setItem(slot,current)}catch{}
    const key=page.body.dataset.key, body=document.body.dataset;
    if(key)body.key=key;else delete body.key;
    if(page.body.hasAttribute("data-readonly"))body.readonly="1";else delete body.readonly;
    win={refresh:approvedPage,headers,follow};
    hub.closest(".signin")?.remove();
    swap(page);
    if(failed)unsure(failed);
    // The line says until when; nothing ticks in front of the reader. The time is checked again before every request.
    endAt(line.dataset.until);
    // Chat already has its read listeners. Its swapped handler installs writes once.
    if(key&&main.dataset.page==="on-you")await import("/console_decide.js");
  }catch{
    // The page asks again by itself: what the line says of his own press stays.
    if(!byId("approved-window")?.querySelector('[role="status"]').textContent)unsure();
  }
}

// The server did not answer, or could not look up the device that approved: the approval stands until it says otherwise.
function unsure(text="Could not confirm approval. Try again."){
  const line=byId("approved-window")?.querySelector('[role="status"]');
  (line||hub.querySelector("p")).textContent=text;
  if(!line)ask.hidden=check.hidden=false;
}

export async function open(b){
  if(b?.id==="copy-door"){
    try{await navigator.clipboard.writeText(b.previousElementSibling.textContent);b.textContent="Copied"}
    catch{b.textContent="Copy manually"}
    return;
  }
  if(b?.id==="owner-device-sign-in"){
    b.disabled=true;
    try{
      if((await fetch("/api/owner/device",{method:"POST",headers:{"Content-Type":"application/json","X-Fleet-Device":"sign-in"}})).ok)return location.reload();
    }catch{}
    b.textContent="Sign-in failed. Retry";
    b.disabled=false;
    return;
  }
  const panel=b?.closest("#device-windows");
  if(panel){if(panel.open)await list(panel);return}
  if(busy)return;
  busy=true;
  if(b){b.disabled=true;failed=""}
  try{
    token=sessionStorage.getItem(slot);
    if(!b&&!token&&kept()){
      ask.hidden=true;
      use.hidden=false;
      hub.querySelector("p").textContent="You approved a window in this browser. This tab only reads until you press the button.";
      return;
    }
    if(use&&b===use&&(token=kept()))sessionStorage.setItem(slot,token);
    if(ask&&b===ask){
      const result=await (await post("request",{"X-Fleet-Window":"request"})).json();
      if(!result.window||!result.code||!result.address)throw Error();
      sessionStorage.setItem(slot+".label",`Code ${result.code}. On your phone or laptop open ${result.address}/on-you, then Windows. Approve if the code and ${result.address} match, then press Check approval.`);
      sessionStorage.setItem(slot,result.window);
      token=result.window;
      waiting(result.until);
      return;
    }
    if(!token)return forget();
    if(b?.id==="end-window"){
      await post("end",headers());
      return forget();
    }
    ask.hidden=use.hidden=true;
    check.hidden=false;
    const result=await (await post("status",{"X-Fleet-Window":token})).json();
    if(result.state==="waiting")waiting(result.until);
    else if(result.state==="approved")await approvedPage();
    else forget();
  }catch{
    if(b===ask&&!token)hub.querySelector("p").textContent="Could not ask for approval. Try again.";
    // Until his next press, whatever the page reads of itself meanwhile.
    else if(b?.id==="end-window")unsure(failed="Could not sign out. Try again, or end it on your phone.");
    else unsure();
  }finally{busy=false;if(b)b.disabled=false}
}
