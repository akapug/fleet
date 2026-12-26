// Silero VAD v6.3 (github.com/snakers4/silero-vad), MIT License, Copyright (c) 2020-present Silero Team. Its 16 kHz net
// written out: no library, no wasm, one file of weights (console_voice_silero.bin). The MIT text stands in
// scripts/release-licenses/silero-vad-6.3.
// The weights: src/silero_vad/data/silero_vad_16k.safetensors of tag v6.3, sha256
// 64cf7fecff23d5f1c4053940a94290b21959efae78b32b6e535f69758591797d, as half-size floats in the order read below:
// conv1..4 weight and bias, lstm weight_ih, weight_hh, bias_ih + bias_hh, final_conv weight and bias. The first
// layer is left out: it is a plain Fourier transform under a Hann window, which is computed here.
// sileroVad(weights) answers with a listener; listener.push(Int16Array) takes any number of 16 kHz samples and
// answers how sure the net is (0 to 1) that the newest whole 32 ms hold speech; listener.reset() forgets what it heard.
function sileroVad(buf){
 const f16=h=>{const e=h>>10&31,m=h&1023,s=h&32768?-1:1;return e?s*2**(e-15)*(1+m/1024):s*2**-14*(m/1024)};
 const src=new Uint16Array(buf);let at=0;
 const take=n=>{const a=new Float32Array(n);for(let i=0;i<n;i++)a[i]=f16(src[at++]);return a};
 // In: channels, out: channels, stride. The kernel is 3 wide with one zero on either side.
 const convs=[[129,128,1],[128,64,2],[64,64,2],[64,128,1]].map(([i,o,s])=>({i,o,s,w:take(i*o*3),b:take(o)}));
 const N=128,wx=take(4*N*N),wh=take(4*N*N),wb=take(4*N),ow=take(N),ob=take(1)[0];
 if(at!==src.length)throw Error("the speech net's weights have the wrong size");
 const cos=new Float32Array(129*256),sin=new Float32Array(129*256);
 for(let k=0;k<129;k++)for(let n=0;n<256;n++){const w=.5-.5*Math.cos(2*Math.PI*n/256),p=2*Math.PI*k*n/256;cos[k*256+n]=w*Math.cos(p);sin[k*256+n]=-w*Math.sin(p)}
 const x=new Float32Array(640),spec=new Float32Array(129*4),g=new Float32Array(4*N);
 let h=new Float32Array(N),c=new Float32Array(N),fill=0,p=0;
 function conv(a,len,{i:I,o:O,s:S,w,b}){
  const n=Math.floor((len-1)/S)+1,y=new Float32Array(O*n);
  for(let o=0;o<O;o++)for(let t=0;t<n;t++){let v=b[o];const m=t*S;
   for(let i=0;i<I;i++){const k=(o*I+i)*3,q=i*len+m;v+=w[k+1]*a[q];if(m>0)v+=w[k]*a[q-1];if(m+1<len)v+=w[k+2]*a[q+1]}
   y[o*n+t]=v>0?v:0}
  return y}
 const sig=v=>1/(1+Math.exp(-v));
 function step(){
  for(let i=0;i<64;i++)x[576+i]=x[574-i];
  for(let k=0;k<129;k++)for(let t=0;t<4;t++){let r=0,m=0;const a=k*256,o=t*128;
   for(let n=0;n<256;n++){const v=x[o+n];r+=cos[a+n]*v;m+=sin[a+n]*v}
   spec[k*4+t]=Math.sqrt(r*r+m*m)}
  let y=spec,len=4;for(const l of convs){y=conv(y,len,l);len=y.length/l.o}
  for(let r=0;r<4*N;r++){let v=wb[r];const a=r*N;for(let i=0;i<N;i++)v+=wx[a+i]*y[i]+wh[a+i]*h[i];g[r]=v}
  let z=ob;
  for(let i=0;i<N;i++){c[i]=sig(g[N+i])*c[i]+sig(g[i])*Math.tanh(g[2*N+i]);h[i]=sig(g[3*N+i])*Math.tanh(c[i]);if(h[i]>0)z+=ow[i]*h[i]}
  p=sig(z);x.copyWithin(0,512,576)}
 return{push(pcm){for(let i=0;i<pcm.length;i++){x[64+fill++]=pcm[i]/32768;if(fill===512){step();fill=0}}return p},
  reset(){x.fill(0);h.fill(0);c.fill(0);fill=0;p=0}}}
globalThis.sileroVad=sileroVad; // the page imports this file when a call opens
