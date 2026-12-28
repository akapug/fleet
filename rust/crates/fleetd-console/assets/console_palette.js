// Native dialog owns Escape, Tab containment and focus restoration. What finds a view or a switch in it is console_find.js,
// asked for when he first opens it. Enter waits for it; where it does not come, the words go to the Map. No timer is added.
{
const d=document.querySelector("#palette"),f=d.querySelector("form"),o=()=>d.open?d.close():(d.showModal(),m=import("/console_find.js").catch(()=>0));
let m;
f.onsubmit=e=>{if(e.submitter?.formMethod==="dialog")return;e.preventDefault();m.then(m=>m?m.go():f.submit()).catch(()=>f.submit())};
document.querySelector("#palette-open").onclick=o;
document.addEventListener("keydown",e=>{if((e.ctrlKey||e.metaKey)&&/^k$/i.test(e.key)){e.preventDefault();o()}});
}
