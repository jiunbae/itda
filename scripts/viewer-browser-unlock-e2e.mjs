// A browser viewer (no app) on Screen Sharing because the Mac was locked switches to
// high-performance once it's unlocked, as the app window does. Real viewer UI; RFB and
// WebSocket are fixtures.
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
import {fileURLToPath,pathToFileURL} from 'node:url';
const root=path.resolve(path.dirname(fileURLToPath(import.meta.url)),'..');
const pw=await import(process.env.PLAYWRIGHT?pathToFileURL(process.env.PLAYWRIGHT).href:'playwright');
const host={id:'imac',label:'iMac',host:'imac.local',os:'mac',kind:'vnc',hp:{on:true,native:false},has_pw:true};
let mode={hp:false,setup:false,locked:true,reason:'화면이 잠겨 있어 고성능 모드로 보여 줄 수 없습니다'},ready=false,readyAsked=0,modeAsked=0;
let holdReady=false,heldResponse,holdMode=false,failMode=false,modeAborted=0;
const server=http.createServer((req,res)=>{
 const url=new URL(req.url,'http://localhost');
 if(url.pathname.startsWith('/api/')){
  res.setHeader('Content-Type','application/json');
  if(url.pathname.startsWith('/api/hp-ready/')){
   readyAsked++;
   if(holdReady){heldResponse=res;return;}
   return res.end(JSON.stringify({ready}));
  }
  if(url.pathname.startsWith('/api/mode/')){
   modeAsked++;
   if(modeAsked===1||failMode){res.writeHead(503);return res.end('{}');}
   if(holdMode){res.on('close',()=>{if(!res.writableEnded)modeAborted++;});return;}
   return res.end(JSON.stringify(mode));
  }
  return res.end(JSON.stringify(url.pathname==='/api/hosts'?[host]:url.pathname==='/api/accounts'?[]:{ok:true}));
 }
 if(url.pathname==='/novnc.min.js'){
  res.setHeader('Content-Type','text/javascript');
  return res.end(`window.RFB=class extends EventTarget {
   constructor(){super();this._fbWidth=640;this._fbHeight=480;this._rfbConnectionState='connected';this._display={_backbuffer:document.createElement('canvas'),itdaFrame:1};setTimeout(()=>this.dispatchEvent(new Event('connect')),0);}
   focus(){} itdaViewport(){} disconnect(){this._rfbConnectionState='disconnected';this.dispatchEvent(new Event('disconnect'));}
  };`);
 }
 const name=url.pathname==='/'?'index.html':url.pathname.slice(1),file=path.resolve(root,/^(i18n\.js|locales\/[\w.-]+\.js)$/.test(name)?'web':'web/viewer',name);
 if(!file.startsWith(path.join(root,'web')+path.sep)||!fs.existsSync(file)||!fs.statSync(file).isFile()){res.writeHead(404);return res.end();}
 res.setHeader('Content-Type',name.endsWith('.js')?'text/javascript':name.endsWith('.css')?'text/css':'text/html');res.end(fs.readFileSync(file));
});
await new Promise(r=>server.listen(0,'127.0.0.1',r));
const browser=process.env.ENGINE==='webkit' ? await pw.webkit.launch({headless:true})
 : await pw.chromium.launch({headless:true,...(process.env.CHROMIUM?{executablePath:process.env.CHROMIUM}:{})});
const assert=(v,m)=>{if(!v)throw Error(m);};
try{
 const p=await browser.newPage({locale:'ko-KR'}),errors=[];p.on('pageerror',e=>errors.push(e.message));
 await p.addInitScript(()=>{
  window.wsUrls=[];
  window.WebSocket=class extends EventTarget {constructor(url){super();this.url=url;wsUrls.push(url);}close(){}send(){}};
  let hidden=false;
  Object.defineProperty(document,'hidden',{get:()=>hidden});
  window.setFixtureHidden=value=>{hidden=value;document.dispatchEvent(new Event('visibilitychange'));};
 });
 await p.clock.install();
 await p.goto(`http://127.0.0.1:${server.address().port}/`);
 assert(!(await p.evaluate(()=>!!window.ipc)),'fixture is not a browser viewer');
 const openHost=p.locator('.host[data-id=imac] .open');
 await openHost.click();
 await p.waitForFunction(()=>wsUrls.length===1);
 for(let i=0;i<50&&modeAsked<2;i++)await p.clock.runFor(100);
 assert(modeAsked===2,'a transient error prevented the browser from reading this connection mode');
 assert(await p.evaluate(()=>wsUrls.length)===1,'retrying the mode lookup reconnected the viewer');
 // Still locked: it keeps asking, without reconnecting.
 for(let i=0;i<50&&readyAsked<1;i++)await p.clock.runFor(100);
 assert(readyAsked>=1,'never asked whether the Mac was unlocked');
 assert(await p.evaluate(()=>wsUrls.length)===1,'reconnected while still locked');
 // While the tab is hidden, the Screen Sharing socket stays open without SSH checks.
 await p.evaluate(()=>setFixtureHidden(true));
 const beforeHidden=readyAsked;
 await p.clock.runFor(35000);
 assert(readyAsked===beforeHidden,'asked for SSH readiness while hidden');
 assert(await p.evaluate(()=>wsUrls.length)===1,'reconnected while hidden');

 // A visible monitor counts even while the owner is hidden. If the last monitor
 // disappears while a check is pending, wait for visibility before switching.
 holdReady=true;
 await p.evaluate(()=>ItdaMonitorOwner.seen('fixture-monitor',true));
 for(let i=0;i<10&&!heldResponse;i++)await p.clock.runFor(20);
 assert(heldResponse&&readyAsked===beforeHidden+1,'did not check readiness for the visible monitor');
 await p.evaluate(()=>ItdaMonitorOwner.seen('fixture-monitor',false));
 ready=true;mode={hp:true};holdReady=false;
 const waiting=p.waitForResponse(r=>new URL(r.url()).pathname==='/api/hp-ready/imac');
 heldResponse.end(JSON.stringify({ready}));heldResponse=undefined;
 const response=await waiting;
 assert(await response.finished()===null,'ready response did not reach the hidden viewer');
 await p.clock.runFor(35000);
 assert(readyAsked===beforeHidden+1,'repeated a hidden SSH readiness check');
 assert(await p.evaluate(()=>wsUrls.length)===1,'an in-flight readiness response reconnected a hidden viewer');
 await p.evaluate(()=>setFixtureHidden(false));
 for(let i=0;i<100&&(await p.evaluate(()=>wsUrls.length))<2;i++)await p.clock.runFor(200);
 assert(await p.evaluate(()=>wsUrls.length)===2,'did not switch to high-performance after unlocking');
 assert(readyAsked===beforeHidden+2,'did not confirm readiness exactly once before switching');
 assert(!(await p.evaluate(()=>wsUrls[1])).includes('nohp'),'switched back without high-performance');
 await p.clock.runFor(35000);
 assert(readyAsked===beforeHidden+2,'still checked SSH readiness after the switch');

 // The mode lookup has a deadline, and leaving aborts it without a late retry.
 const back=p.locator('#tools [data-t="back"]');
 for(const timeout of [true,false]){
  // (The idle toolbar is away; the grip at the top edge brings it back.)
  await p.locator('#toolsGrip').hover(); await p.clock.runFor(200);
  await back.click();
  await openHost.waitFor();
  const asked=modeAsked,aborted=modeAborted;
  holdMode=true;
  await openHost.click();
  for(let i=0;i<40&&modeAsked===asked;i++)await p.clock.runFor(50);
  assert(modeAsked===asked+1,'the new viewer did not start its mode lookup');
  if(timeout)await p.clock.runFor(8100);
  else await back.click();
  for(let i=0;i<40&&modeAborted===aborted;i++)await p.clock.runFor(10);
  assert(modeAborted===aborted+1,timeout?'mode lookup ignored its deadline':'leaving did not abort the mode lookup');
  holdMode=false;
  await p.clock.runFor(2000);
  for(let i=0;i<40&&timeout&&modeAsked<asked+2;i++)await p.clock.runFor(20);
  assert(modeAsked===asked+(timeout?2:1),timeout?'timed-out lookup did not retry once':'closed viewer retried a mode lookup');
 }
 const beforeFailure=modeAsked,previousConnections=await p.evaluate(()=>wsUrls.length);
 failMode=true;
 await openHost.click();
 for(let i=0;i<50&&modeAsked<beforeFailure+2;i++)await p.clock.runFor(100);
 await p.clock.runFor(35000);
 assert(modeAsked===beforeFailure+2,'persistent mode failure did not stop after one retry');
 assert(await p.evaluate(()=>wsUrls.length)===previousConnections+1,'persistent mode failure reopened the screen');
 assert(!errors.length,'page errors: '+errors.join('; '));
 console.log('viewer-browser-unlock e2e: ok');
}finally{await browser.close();server.close();}
