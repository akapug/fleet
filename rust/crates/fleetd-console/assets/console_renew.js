function renew({body:{dataset:n}}){
  const was=doc.body.dataset.rel;
  return was&&n.rel&&n.rel!==was&&![...F()].some(f=>!f.options&&f.value!==f.defaultValue)&&!all("dialog[open],main details[open] form:not(#write),:focus:is(textarea,input,select)")[0]&&doc.dispatchEvent(new Event("fleet:renew",{cancelable:true}));
}
const content=swap;
swap=p=>renew(p)?location.reload():content(p);
