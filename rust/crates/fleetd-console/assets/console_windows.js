// Imported on a press or to resume this tab. Only the wait for an approval counts down; no network polling.
const byId=id=>document.getElementById(id), slot="fleet.approved.window";
const hub=byId("hub-window"), ask=byId("ask-window"), check=byId("check-window");
const when=until=>new Date(until*1000).toLocaleString();
let token, timer, busy=false;

async function post(action,headers,data={}){
  const response=await fetch("/api/window/"+action,{method:"POST",mode:"same-origin",redirect:"error",
    headers:{"Content-Type":"application/json",...headers},body:JSON.stringify(data)});
  if(!response.ok){
    if(response.status===403&&headers["X-Fleet-Window"]&&token)forget();
    throw Error();
  }
  return response;
}

// Each choice keeps the ID shown beside it, never the newest request in the queue.
async function list(panel,action,id){
  const rows=panel.querySelector('[role="status"]'), page={"X-Fleet-Page":document.body.dataset.key};
  rows.textContent="Checking windows…";
  try{
    if(action)await post(action,page,{id});
    const {pending,active}=await (await post("list",page)).json();
    rows.textContent=pending||active?"":"No windows waiting or approved.";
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
    if(active)row(active,"Approved",["End"]);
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
function forget(){
  clearTimeout(timer);
  token=null;
  sessionStorage.removeItem(slot);
  sessionStorage.removeItem(slot+".label");
  if(win){
    delete document.body.dataset.key;
    document.querySelector("main").inert=true;
    // One unsigned navigation after revocation, never a reload to gain approval.
    location.reload();
  }else{
    ask.hidden=false;
    check.hidden=true;
    hub.querySelector("p").textContent="Approval ended, expired or declined.";
  }
}
function waiting(until){
  ask.hidden=true;
  check.hidden=false;
  hub.querySelector("p").textContent=sessionStorage.getItem(slot+".label")||"Check approval to continue.";
  countdown(hub.querySelector(".remaining"),until,()=>{
    hub.querySelector("p").textContent="Time’s up. Check whether your device approved it.";
  });
}
function headers(){
  if(!token||token!==sessionStorage.getItem(slot)||!(+byId("approved-window")?.dataset.until>Date.now()/1000)){
    forget();throw Error();
  }
  return {"X-Fleet-Window":token};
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
    if(!res.ok||!(+line?.dataset.until>Date.now()/1000)||main.dataset.page!==document.querySelector("main").dataset.page)return forget();
    const key=page.body.dataset.key, body=document.body.dataset;
    if(key)body.key=key;else delete body.key;
    if(page.body.hasAttribute("data-readonly"))body.readonly="1";else delete body.readonly;
    win={refresh:approvedPage,headers};
    hub.closest(".signin")?.remove();
    swap(page);
    // The line says until when; nothing ticks in front of the reader. The time is checked again before every request.
    clearTimeout(timer);
    timer=setTimeout(forget,line.dataset.until*1000-Date.now());
    // Chat already has its read listeners. Its swapped handler installs writes once.
    if(key&&main.dataset.page==="on-you")await import("/console_decide.js");
  }catch{
    if(win)forget();else hub.querySelector("p").textContent="Could not load the approved page. Check again.";
  }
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
  if(b)b.disabled=true;
  try{
    token=sessionStorage.getItem(slot);
    if(b===ask&&!token){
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
    ask.hidden=true;
    check.hidden=false;
    const result=await (await post("status",{"X-Fleet-Window":token})).json();
    if(result.state==="waiting")waiting(result.until);
    else if(result.state==="approved")await approvedPage();
    else forget();
  }catch{
    const msg=byId("approved-window")?.querySelector('[role="status"]')||hub.querySelector("p");
    msg.textContent="Could not confirm approval. Try again.";
  }finally{busy=false;if(b)b.disabled=false}
}
