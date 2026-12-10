// The app viewer's connection trace (trace=1): a Remote Desktop that closes asking to confirm
// its key reports every step to the app (open → close → drop → timer → card → painted), and
// stays silent without trace=1. A noVNC that finishes loading late (its H.264 check, on the
// first viewer after a Mac starts) holds the connection until it's there, and the key card
// still comes. Deterministic fixtures: no gateway, no remote host.
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
import {fileURLToPath,pathToFileURL} from 'node:url';
const root=path.resolve(path.dirname(fileURLToPath(import.meta.url)),'..');
const pw=await import(process.env.PLAYWRIGHT?pathToFileURL(process.env.PLAYWRIGHT).href:'playwright');
const host={id:'pc',label:'PC',host:'pc.example',user:'alex',os:'windows',kind:'rdp',has_pw:true};
const key='ab'.repeat(32);
const server=http.createServer((req,res)=>{
 const url=new URL(req.url,'http://localhost');
 if(url.pathname.startsWith('/api/')){
  res.setHeader('Content-Type','application/json');
  return res.end(JSON.stringify(url.pathname==='/api/hosts'?[host]:url.pathname==='/api/accounts'?[]:{local:true,ok:true}));
 }
 if(url.pathname==='/novnc.min.js'){
  res.setHeader('Content-Type','text/javascript');
  // Like noVNC: the socket's close ends a connection still logging in with 'disconnect'.
  // (late: defined only after 1.5 s, like noVNC still running its H.264 check.)
  return res.end(`{const define=()=>{window.RFB=class extends EventTarget {
   constructor(target,ws){super();this._display={};ws.addEventListener('close',()=>this.dispatchEvent(new Event('disconnect')));}
   focus(){} disconnect(){}
  };window.ItdaKeyboard=class{};};const q=new URLSearchParams(location.search);
  q.has('stuck')?(window.defineRfb=define):q.has('late')?setTimeout(define,1500):define();}`);
 }
 const name=url.pathname==='/'?'index.html':url.pathname.slice(1),file=path.resolve(root,/^(i18n\.js|locales\/[\w.-]+\.js)$/.test(name)?'web':'web/viewer',name);
 if(!file.startsWith(path.join(root,'web')+path.sep)||!fs.existsSync(file)||!fs.statSync(file).isFile()){res.writeHead(404);return res.end();}
 res.setHeader('Content-Type',name.endsWith('.js')?'text/javascript':name.endsWith('.css')?'text/css':'text/html');res.end(fs.readFileSync(file));
});
await new Promise(r=>server.listen(0,'127.0.0.1',r));
const browser=await pw.chromium.launch({headless:true,...(process.env.CHROMIUM?{executablePath:process.env.CHROMIUM}:{})});
const assert=(v,m)=>{if(!v)throw Error(m);};
const run=async(trace,late=false)=>{
 const p=await browser.newPage({locale:'en-US'}),errors=[];p.on('pageerror',e=>errors.push(e.message));
 await p.addInitScript(()=>{
  window.ipcEvents=[];window.ipc={postMessage:m=>ipcEvents.push(JSON.parse(m))};
  window.WebSocket=class extends EventTarget {constructor(url){super();this.url=url;window.fixtureWs=this;}close(){}send(){}};
 });
 await p.goto(`http://127.0.0.1:${server.address().port}/?open=pc${trace?'&trace=1':''}${late?'&late=1':''}`);
 if(late){
  await p.waitForTimeout(300);
  assert(await p.evaluate(()=>!window.fixtureWs),'connected before noVNC was there');
  assert(await p.locator('#status .spin').count()===1,'no "Connecting…" while waiting for noVNC');
 }
 await p.waitForFunction(()=>window.fixtureWs);
 await p.evaluate(()=>fixtureWs.dispatchEvent(new Event('open')));
 await p.evaluate((key)=>{const e=new Event('close');Object.assign(e,{code:4035,reason:key,wasClean:true});fixtureWs.dispatchEvent(e);},key);
 await p.waitForSelector('[data-a=confirm-rdp-key]');
 await p.waitForFunction(()=>ipcEvents.some(m=>m.ev==='trace'&&m.text.startsWith('life status painted error 4035'))||!new URLSearchParams(location.search).has('trace'));
 const lines=await p.evaluate(()=>ipcEvents.filter(m=>m.ev==='trace').map(m=>m.text));
 assert(!errors.length,`page errors: ${errors.join('; ')}`);
 await p.close();
 return lines;
};
try{
 const lines=await run(true);
 const order=['life open rdp ','life ws open ','life ws close 4035 reason=64B clean=true ','life rfb disconnect current=true ','life drop timer ','life status error 4035 ','life status painted error 4035 '];
 let at=-1;
 for(const step of order){
  const i=lines.findIndex((l,n)=>n>at&&l.startsWith(step));
  assert(i>at,`missing or out of order: "${step.trim()}" in\n${lines.join('\n')}`);
  at=i;
 }
 assert(lines.every(l=>/ gen=\d+ t=\d+ vis=\w+$/.test(l)),`unexpected trace format:\n${lines.join('\n')}`);
 assert(!lines.some(l=>l.includes(key)),'the trace carried the key itself');
 const late=await run(true,true);
 at=-1;
 for(const step of ['life waiting for novnc ','life novnc ready after ','life open rdp ','life ws close 4035 ','life status painted error 4035 ']){
  const i=late.findIndex((l,n)=>n>at&&l.startsWith(step));
  assert(i>at,`late noVNC: missing or out of order: "${step.trim()}" in\n${late.join('\n')}`);
  at=i;
 }
 // noVNC still not there after 20 s: the window says so, and connects once it is.
 {
  const p=await browser.newPage({locale:'en-US'});
  await p.addInitScript(()=>{
   window.ipcEvents=[];window.ipc={postMessage:m=>ipcEvents.push(JSON.parse(m))};
   window.WebSocket=class extends EventTarget {constructor(url){super();this.url=url;window.fixtureWs=this;}close(){}send(){}};
  });
  await p.clock.install();
  await p.goto(`http://127.0.0.1:${server.address().port}/?open=pc&trace=1&stuck=1`);
  await p.clock.runFor(1000);
  assert(await p.locator('#status .spin').count()===1,'stuck noVNC: no "Connecting…"');
  await p.clock.runFor(20000);
  await p.waitForFunction(()=>document.querySelector('#status h2')?.textContent.includes("hasn't finished loading"));
  assert(await p.evaluate(()=>!window.fixtureWs),'stuck noVNC: connected without it');
  await p.evaluate(()=>defineRfb());
  await p.clock.runFor(100);
  await p.waitForFunction(()=>window.fixtureWs);
  assert(await p.locator('#status .spin').count()===1,'late noVNC: the connection did not go on');
  await p.close();
 }
 const quiet=await run(false);
 assert(quiet.length===0,`traced without trace=1: ${quiet.join('; ')}`);
 console.log('viewer connect trace e2e: ok');
}finally{await browser.close();server.close();}
