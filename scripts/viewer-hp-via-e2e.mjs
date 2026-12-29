// The same Mac saved twice, by its LAN address without high-performance sharing and by its
// Tailscale name with it: the gateway may use the alternate transport, while the viewer
// addresses the selected profile for mode checks and keeps its settings and identity.
// A Mac whose screen shows another account (fast user switching) is named in the message.
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
import {fileURLToPath,pathToFileURL} from 'node:url';
const root=path.resolve(path.dirname(fileURLToPath(import.meta.url)),'..');
const pw=await import(process.env.PLAYWRIGHT?pathToFileURL(process.env.PLAYWRIGHT).href:'playwright');
const hosts=[
 {id:'lan',label:'Studio (LAN)',host:'192.168.1.20',os:'mac',kind:'vnc',has_pw:true,hp:{on:false,native:false},hp_via:true,opts:{audio:false,clipboard:false,view_only:true,actual:true}},
 {id:'tail',label:'Studio',host:'studio.tail',os:'mac',kind:'vnc',has_pw:true,hp:{on:true,native:false},hp_via:false,opts:{audio:true,clipboard:true,view_only:false,actual:false}},
 {id:'shared',label:'Shared',host:'shared.local',os:'mac',kind:'vnc',has_pw:true,hp:{on:true,native:false},hp_via:false},
];
const modes=[];
const server=http.createServer((req,res)=>{
 const url=new URL(req.url,'http://localhost');
 if(url.pathname.startsWith('/api/')){
  res.setHeader('Content-Type','application/json');
  if(url.pathname.startsWith('/api/mode/')){const id=url.pathname.slice(10);modes.push(id);return res.end(JSON.stringify(id==='shared'?{hp:false,locked:true,other_user:true,other_user_name:'june',reason:'x'}:{hp:true}));}
  if(url.pathname.startsWith('/api/hp-ready/'))return res.end(JSON.stringify({ready:false}));
  return res.end(JSON.stringify(url.pathname==='/api/hosts'?hosts:url.pathname==='/api/accounts'?[]:{local:true,ok:true}));
 }
 if(url.pathname==='/novnc.min.js'){
  res.setHeader('Content-Type','text/javascript');
  return res.end(`window.RFB=class extends EventTarget {
   constructor(){super();window.fixtureSessions=(window.fixtureSessions||0)+1;window.fixtureRfb=this;this._fbWidth=640;this._fbHeight=480;this._rfbConnectionState='connected';this._display={_backbuffer:document.createElement('canvas'),itdaFrame:1};if(!new URLSearchParams(location.search).has('hold'))setTimeout(()=>this.dispatchEvent(new Event('connect')),0);}
   focus(){} itdaViewport(){} itdaAudio(on){window.fixtureAudio=on;} disconnect(){this._rfbConnectionState='disconnected';this.dispatchEvent(new Event('disconnect'));}
  };`);
 }
 const name=url.pathname==='/'?'index.html':url.pathname.slice(1),file=path.resolve(root,/^(i18n\.js|locales\/[\w.-]+\.js)$/.test(name)?'web':'web/viewer',name);
 if(!file.startsWith(path.join(root,'web')+path.sep)||!fs.existsSync(file)||!fs.statSync(file).isFile()){res.writeHead(404);return res.end();}
 res.setHeader('Content-Type',name.endsWith('.js')?'text/javascript':name.endsWith('.css')?'text/css':'text/html');res.end(fs.readFileSync(file));
});
await new Promise(r=>server.listen(0,'127.0.0.1',r));
const browser=await pw.chromium.launch({headless:true,...(process.env.CHROMIUM?{executablePath:process.env.CHROMIUM}:{})});
const assert=(v,m)=>{if(!v)throw Error(m);};
try{
 const p=await browser.newPage({locale:'ko-KR'}),errors=[];p.on('pageerror',e=>errors.push(e.message));
 await p.addInitScript(()=>{
  window.ipcEvents=[];window.ipc={postMessage:m=>ipcEvents.push(JSON.parse(m))};
  window.WebSocket=class extends EventTarget {constructor(url){super();this.url=url;window.fixtureWs=this;}close(){}send(){}};
 });
 await p.goto(`http://127.0.0.1:${server.address().port}/?open=lan`);
 await p.waitForFunction(()=>window.fixtureWs);
 const ws=await p.evaluate(()=>fixtureWs.url);
 assert(ws.includes('/ws/lan?'),'viewer should request the selected profile: '+ws);
 assert(await p.title()==='Studio (LAN)','wrong window title: '+await p.title());
 assert(await p.evaluate(()=>fixtureRfb.viewOnly && !fixtureRfb.scaleViewport && !window.fixtureAudio),'alternate settings replaced the selected profile settings');
 await p.evaluate(()=>fixtureRfb.dispatchEvent(Object.assign(new Event('clipboard'),{detail:{text:'fixture'}})));
 assert(await p.evaluate(()=>ipcEvents.every(e=>e.ev!=='clip')),'disabled clipboard forwarded content');
 await p.waitForFunction(()=>performance.getEntriesByType('resource').some(e=>e.name.includes('/api/mode/lan?')));
 await p.locator('[data-t=hp-info]').filter({hasText:'고성능'}).waitFor({state:'attached'});
 assert(modes.length>0&&modes.every(m=>m==='lan'),'mode asked of the wrong profile: '+modes);
 // The picture's settings are in the toolbar's menu: open it first, as a person does.
 const press=async l=>{if(!await l.isVisible())await l.page().locator('[data-t=more]').click();await l.click();};
 const named=await browser.newPage({locale:'ko-KR'});named.on('pageerror',e=>errors.push(e.message));
 await named.addInitScript(()=>{window.ipc={postMessage:()=>{}};window.WebSocket=class extends EventTarget {constructor(url){super();this.url=url;}close(){}send(){}};});
 await named.goto(`http://127.0.0.1:${server.address().port}/?open=shared`);
 await named.waitForFunction(()=>[...document.querySelectorAll('.toast')].some(t=>t.textContent.includes('june')),null,{timeout:10000});
 await press(named.locator('[data-t=hp-info]'));
 const detail = await named.locator('#sheet[data-kind=hp-info]').innerText();
 assert(detail.includes('june') && detail.includes('화면으로 돌아오면'),'persistent other-account state did not say who and when it switches');
 // The menu opens and closes; Files and Disconnect ask the app.
 const bar=p.locator('#tools'),menu=p.locator('#tools .more');
 const show=async()=>{await p.mouse.move(300,500);await p.locator('#toolsGrip').hover();await p.waitForFunction(()=>!document.querySelector('#tools').classList.contains('dim'));};
 await show();await bar.locator('[data-t=more]').click();await menu.waitFor();
 await p.keyboard.press('Escape');await menu.waitFor({state:'hidden'});
 await bar.locator('[data-t=more]').click();await menu.waitFor();await p.mouse.click(200,500);await menu.waitFor({state:'hidden'});
 // Closing the menu or a sheet late, away from the bar, still lets the bar go.
 const goes=why=>p.waitForFunction(()=>document.querySelector('#tools').classList.contains('dim'),null,{timeout:5000}).catch(()=>{throw Error('the bar stayed after '+why);});
 await show();await bar.locator('[data-t=more]').click();await p.mouse.move(200,500);await p.waitForTimeout(1300);await p.keyboard.press('Escape');await goes('the menu closed');
 // The mode's details open from the menu by keyboard; focus stays on the bar.
 await show();await bar.locator('[data-t=more]').click();await menu.locator('[data-t=hp-info]').press('Enter');
 await p.locator('#sheet[data-kind=hp-info]').waitFor();
 assert(await p.evaluate(()=>document.activeElement?.dataset.t)==='more','opening the mode details lost the keyboard focus');
 await p.mouse.move(200,500);await p.waitForTimeout(1300);
 await p.evaluate(()=>{document.activeElement.blur();document.querySelector('#sheet').hidden=true;});await goes('a sheet closed');
 await show();await bar.locator('[data-t=files]').click();await bar.locator('[data-t=end]').click();
 assert(await p.evaluate(()=>['files','close'].every(ev=>ipcEvents.some(m=>m.ev===ev))),'Files or Disconnect did not reach the app');
 assert(errors.length===0,errors.join('\n'));
 console.log('PASS: high-performance alias preserves profile identity, settings and diagnostic IDs; another account at the screen is named');
}finally{await browser.close();await new Promise(r=>server.close(r));}
