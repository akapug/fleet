//! The one page the owner door still draws: signing this browser out of it, which is its own session's business.

/// Stands in the console's own frame (crate::render::door_shell). `@@SLOT0@@` is the console's address.
pub(crate) const SIGN_OUT_PAGE: &str = r##"<section class="asked-form"><form class="press" id="out"><h2>Sign out of this browser</h2>
<p class="sub">It can only read until you sign in again.</p><button>Sign out</button> <a class="lone" href="/">Stay signed in</a><output role="status"></output></form></section>
<script>
const f=document.getElementById("out"),said=f.querySelector("output"),CONSOLE=@@SLOT0@@;
f.onsubmit=async e=>{e.preventDefault();const b=f.querySelector("button");b.disabled=true;b.textContent="Signing out…";
 let why="No answer from fleet. Try again.";
 try{const r=await fetch(location.origin+"/api/owner/signout",{method:"POST",credentials:"same-origin",headers:{"Content-Type":"application/json"},body:"{}"});
  if(r.ok){location.replace(CONSOLE||"/");return}
  why=(await r.json().catch(()=>({}))).error||why}catch{}
 said.textContent=why;said.className="bad";b.disabled=false;b.textContent="Sign out"};
</script>"##;
