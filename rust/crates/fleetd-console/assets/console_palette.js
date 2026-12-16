// Native dialog owns Escape, Tab containment and focus restoration. Results are ordinary links from the Page registry.
// Input filters those links only; address searches submit the existing Map GET form. No fetch or timer is added.
{
const d=document.querySelector("#palette"),q=d.querySelector("input"),a=[...d.querySelectorAll("a")];
let r=[q,...a];
const o=()=>d.open?d.close():d.showModal();
document.querySelector("#palette-open").onclick=o;
document.addEventListener("keydown",e=>{
if((e.ctrlKey||e.metaKey)&&/^k$/i.test(e.key)){e.preventDefault();o()}
if(d.open&&/^Arrow(Down|Up)$/.test(e.key)){e.preventDefault();r[(r.indexOf(document.activeElement)+(e.key[5]==="D"?1:r.length-1))%r.length].focus()}
});
q.oninput=()=>r=[q,...a.filter(a=>!(a.hidden=!a.text.toLowerCase().includes(q.value.toLowerCase())))]
}
