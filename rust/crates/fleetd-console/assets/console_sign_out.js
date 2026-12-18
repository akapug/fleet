// The way out, on the pages that say who is signed in. One press ends this browser's session and draws the page again.
document.addEventListener("click",async e=>{
  const b=e.target;
  if(b.id!=="owner-sign-out"||b.disabled)return;
  b.disabled=true;
  try{
    if((await fetch("/api/owner/signout",{method:"POST",headers:{"Content-Type":"application/json","X-Fleet-Page":document.body.dataset.key},body:"{}"})).ok)return location.reload();
  }catch{}
  b.textContent="Sign-out failed. Retry";
  b.disabled=false;
});
