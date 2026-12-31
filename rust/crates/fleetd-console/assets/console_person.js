// Beside Chat's own script on the page of somebody the owner let in (http/visitor.rs), whose page has none of the owner's: what
// console_chat.js asks before it draws, a form's press (crate::press), and the cards of his projects, drawn anew with the room.
function off(p){return !p?.querySelector("main")}
async function press(e,f,u){
  e.preventDefault();
  const by=e.submitter,m=await import(u).catch(()=>0);
  if(m)m.send(f,by);else f.querySelector("output").textContent="No answer from fleet. Try again.";
}
doc.addEventListener("fleet:chat-drawn",({detail:p})=>{
  const s="#asked",was=doc.querySelector(s),now=p.querySelector(s);
  if(was?.querySelector("[data-busy]"))return;
  if(was&&now)now.open=was.open;
  if(!now)was?.remove();else if(was)was.replaceWith(now);else doc.querySelector("main").prepend(now);
  settle();
});
