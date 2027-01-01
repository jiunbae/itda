// Actual viewer UI with deterministic transport/IPC fixtures: no remote host, native input
// or performance measurement. Session identity verifies diagnostics never reconnect.
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
import {fileURLToPath,pathToFileURL} from 'node:url';
const root=path.resolve(path.dirname(fileURLToPath(import.meta.url)),'..');
const pw=await import(process.env.PLAYWRIGHT?pathToFileURL(process.env.PLAYWRIGHT).href:'playwright');
const host={id:'studio',label:'Studio',host:'studio.local',os:'mac',kind:'vnc',hp:{on:true,native:false}};
let mode={hp:true},httpStatus=500,hpReady=false,readyRequests=0;
const requests=[];
const server=http.createServer((req,res)=>{
 const url=new URL(req.url,'http://localhost');
 if(url.pathname.startsWith('/api/')){
  res.setHeader('Content-Type','application/json');
  if(url.pathname.startsWith('/api/hp-ready/')){readyRequests++;return res.end(JSON.stringify({ready:hpReady}));}
  if(url.pathname.startsWith('/api/mode/')){requests.push(url.searchParams.get('attempt'));res.writeHead(httpStatus);return res.end(JSON.stringify(mode));}
  return res.end(JSON.stringify(url.pathname==='/api/hosts'?[host]:url.pathname==='/api/accounts'?[]:{local:true,ok:true}));
 }
 if(url.pathname==='/novnc.min.js'){
  res.setHeader('Content-Type','text/javascript');
  return res.end(`window.RFB=class extends EventTarget {
   constructor(){super();window.fixtureSessions=(window.fixtureSessions||0)+1;window.fixtureRfb=this;this._fbWidth=640;this._fbHeight=480;this._rfbConnectionState='connected';this._display={_backbuffer:document.createElement('canvas'),itdaFrame:1};if(!new URLSearchParams(location.search).has('hold'))setTimeout(()=>this.dispatchEvent(new Event('connect')),0);}
   clipboardPasteFrom(text){(this.pastes??=[]).push(text);}
   focus(){} itdaViewport(){} disconnect(){this._rfbConnectionState='disconnected';this.dispatchEvent(new Event('disconnect'));}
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
  window.ItdaHpSetup = { begin() {}, close() {}, message() {} };
  window.WebSocket=class extends EventTarget {constructor(url){super();this.url=url;window.fixtureWs=this;}close(){}send(){}};
 });
 await p.clock.install();
 await p.goto(`http://127.0.0.1:${server.address().port}/?open=studio`);
 // The picture's settings are in the toolbar's menu: open it first, as a person does.
 const press=async l=>{if(!await l.isVisible()){if(await p.locator('#tools.dim').count()){await p.locator('#toolsGrip').hover();await p.clock.runFor(200);}await p.locator('[data-t=more]').click();}await l.click();};
 const hp=p.locator('[data-t=hp]'),quality=p.locator('[data-t=hp-quality]');
 await p.waitForFunction(()=>document.querySelector('[data-t=hp]')?.title.includes('확인하지 못함'));
 assert(!await hp.evaluate(b=>b.classList.contains('on')),'HTTP500 claimed active mode');
 const session=await p.evaluate(()=>fixtureSessions),attempt=requests[0];
 assert(await p.locator('[data-t=hp-disable]').count()===1,'unknown mode lacks explicit disable action');
 httpStatus=200;mode=null;await press(hp);
 await p.waitForFunction(()=>document.querySelector('[data-t=hp]')?.title.includes('확인하지 못함'));
 mode={hp:true};await press(hp);await quality.waitFor({state:'attached'});
 assert((await quality.getAttribute('title')).includes('확인 중'),'unknown capture mislabeled as fast/native');
 await p.clock.fastForward(13010);
 assert((await quality.getAttribute('title')).includes('확인하지 못함'),'missing IPC response never leaves checking state');
 await press(quality);
 let request=await p.evaluate(()=>ipcEvents.filter(m=>m.ev==='hp-status').at(-1).req);
 const sendStatus=(req,extra)=>p.evaluate(({req,extra})=>itdaHp({id:'studio',req,status:true,quality:'points',quality_active:true,capture_width:1440,capture_height:900,...extra}),{req,extra});
 await sendStatus('obsolete',{quality:'native'});
 assert((await quality.getAttribute('title')).includes('확인 중'),'stale status changed quality');
 for(let i=0;i<5;i++)await sendStatus(request,{quality_active:false,capture_width:0,capture_height:0});
 assert((await quality.getAttribute('title')).includes('확인하지 못함'),'exhausted capture status lacks recovery');
 await press(quality);
 const pendingCount=await p.evaluate(()=>ipcEvents.filter(m=>m.ev==='hp-status').length);
 await press(quality);
 assert(await p.evaluate(()=>ipcEvents.filter(m=>m.ev==='hp-status').length)===pendingCount,'checking clicks fan out status requests');
 const retry=await p.evaluate(()=>ipcEvents.filter(m=>m.ev==='hp-status').at(-1).req);
 assert(retry!==request,'quality retry did not invalidate old status replies');
 await sendStatus(request,{quality:'native'});
 assert((await quality.getAttribute('title')).includes('확인 중'),'old retry response was accepted');
 await p.evaluate(req=>itdaHp({id:'studio',req,status:true,error:'fixture SSH unavailable'}),retry);
 assert((await quality.getAttribute('title')).includes('확인하지 못함'),'SSH error did not immediately offer retry');
 await press(quality);
 const recovered=await p.evaluate(()=>ipcEvents.filter(m=>m.ev==='hp-status').at(-1).req);
 await sendStatus(recovered,{quality:'native',capture_width:2880,capture_height:1800});
 assert(await quality.evaluate(b=>b.classList.contains('on')),'verified native capture not active');
 assert(await p.evaluate(()=>fixtureSessions)===session&&requests.every(r=>r===attempt),'diagnostic retries reconnected session or changed attempt token');
 assert(!await p.evaluate(()=>ipcEvents.some(m=>m.ev==='hp-quality'||m.ev==='hp-off')),'unknown status retry modified saved settings');
 // Reconnect creates a new attempt; a delayed answer from the old one stays ignored.
 await press(hp);await p.waitForFunction(()=>fixtureSessions===2);
 await sendStatus(retry,{quality:'native'});
 assert(await quality.count()===0,'old connection status restored Retina control');
 const before=p.url();
 mode=null;await p.goto(before);
 await p.waitForFunction(()=>document.querySelector('[data-t=hp]')?.title.includes('확인하지 못함'));
 await press(p.locator('[data-t=hp-disable]'));
 assert(await p.evaluate(()=>ipcEvents.some(m=>m.ev==='hp-off')),'unknown mode cannot be disabled');
 mode={hp:true};
 await p.goto(before+'&hold=1');
 await hp.waitFor({state:'attached'});
 assert((await hp.getAttribute('title')).includes('사용 설정됨'),'preconnect label claims unknown/active transport');
 await press(hp);
 assert(await p.evaluate(()=>ipcEvents.some(m=>m.ev==='hp-off')),'cannot disable saved HP before connect completes');
 await p.goto(before);
 await quality.waitFor({state:'attached'});
 const dropped=await p.evaluate(()=>{fixtureRfb.dispatchEvent(new Event('disconnect'));const b=document.querySelector('[data-t=hp]'),label=b.title;b.click();return{label,off:ipcEvents.some(m=>m.ev==='hp-off')};});
 assert(dropped.label.includes('사용 설정됨')&&dropped.off,'disconnect left stale label or lost disable action');
 // The replacement that click opened connects; the dropped attempt's delayed callback must
 // then say nothing: no 'reconnecting' to the app, no reconnect overlay over the live session.
 const app=()=>p.evaluate(()=>({sessions:fixtureSessions,reconnecting:ipcEvents.filter(m=>m.ev==='reconnecting').length,errors:ipcEvents.filter(m=>m.ev==='error').length,status:document.querySelector('#status').hidden?'':document.querySelector('#status').textContent}));
 const raced=await app();
 await p.clock.runFor(200);
 {const now=await app();assert(now.reconnecting===raced.reconnecting&&now.errors===raced.errors&&!now.status,'a superseded drop reported over the live session: '+JSON.stringify(now));}
 await p.clock.runFor(12000);
 {const now=await app();assert(now.sessions===raced.sessions&&!now.status,'a superseded drop reopened: '+JSON.stringify(now));}
 // An ordinary drop still reconnects on its own.
 const base=await app();
 await p.evaluate(()=>fixtureRfb.dispatchEvent(new Event('disconnect')));
 await p.clock.runFor(100);
 {const now=await app();assert(now.reconnecting===base.reconnecting+1&&now.status.includes('다시 연결합니다'),'a drop did not start reconnecting: '+JSON.stringify(now));}
 await p.clock.runFor(2100);
 {const now=await app();assert(now.sessions===base.sessions+1&&!now.status,'the reconnect did not happen: '+JSON.stringify(now));}
 // The first drop has a retry scheduled, then a quality-change replacement connects.
 // Drop that replacement later: its own retry is due after the first timer. Counting
 // total sessions alone cannot distinguish which timer reopened the connection.
 await p.evaluate(()=>fixtureRfb.dispatchEvent(new Event('disconnect')));
 await p.clock.runFor(100);
 const pending=await app();
 await p.evaluate(()=>itdaHp({id:'studio',quality:false,ok:true}));
 await p.clock.runFor(100);
 const replaced=await app();
 assert(replaced.sessions===pending.sessions+1&&!replaced.status,'the replacement did not connect');
 await p.clock.runFor(700);
 await p.evaluate(()=>fixtureRfb.dispatchEvent(new Event('disconnect')));
 await p.clock.runFor(100);
 await p.clock.runFor(1200); // original retry due at +2050 ms; current retry at +2950 ms
 {const now=await app();assert(now.sessions===replaced.sessions,'a superseded retry opened before the current retry deadline: '+JSON.stringify(now));}
 await p.clock.runFor(900);
 {const now=await app();assert(now.sessions===replaced.sessions+1&&!now.status,'the current retry did not open once at its own deadline: '+JSON.stringify(now));}
 // A retired transport must not announce a connection while its replacement is waiting.
 await p.goto(before+'&hold=1');
 await p.waitForFunction(()=>window.fixtureRfb);
 await p.clock.runFor(450);
 const late=await p.evaluate(()=>{
  const retired=fixtureRfb;
  retired.dispatchEvent(new Event('desktopresize'));
  itdaHp({id:'studio',quality:false,ok:true});
  const active=fixtureRfb;
  active.itdaRelativeOk=true;
  Object.defineProperty(active,'itdaViewScale',{set(){active.scaleUpdates=(active.scaleUpdates||0)+1;}});
  const status=document.querySelector('#status'),toast=document.querySelector('#toast');
  const readyEvents=()=>ipcEvents.filter(m=>m.ev==='connected'||m.ev==='reconnected').length;
  const activeStatus=status.textContent,activeToast=toast.textContent,previous=readyEvents();
  const previousMonitors=ipcEvents.filter(m=>m.ev==='monitor-state').length;
  retired.dispatchEvent(new Event('connect'));
  retired.dispatchEvent(new Event('screens'));
  retired.dispatchEvent(new Event('desktopresize'));
  retired.dispatchEvent(new CustomEvent('pointermotion',{detail:{hidden:true}}));
  return {replaced:active!==retired,stillWaiting:!status.hidden&&status.textContent===activeStatus,
   notifications:readyEvents()-previous,unchangedToast:toast.textContent===activeToast,previousMonitors};
 });
 assert(late.replaced&&late.stillWaiting&&late.notifications===0&&late.unchangedToast,'a retired connection changed the current viewer: '+JSON.stringify(late));
 await p.clock.runFor(450);
 assert(await p.evaluate(n=>!fixtureRfb.scaleUpdates&&ipcEvents.filter(m=>m.ev==='monitor-state').length===n,late.previousMonitors),'retired connection scheduled a viewport or monitor update');
 await p.evaluate(()=>fixtureRfb.dispatchEvent(new Event('connect')));
 assert(await p.evaluate(()=>document.querySelector('#status').hidden&&ipcEvents.filter(m=>m.ev==='connected').length===1),'the current connection did not complete normally');
 await p.clock.runFor(450);
 assert(await p.evaluate(()=>fixtureRfb.scaleUpdates===1),'the current connection did not report viewport scale');
 // A quick View Only round trip must revoke text waiting for Extended Clipboard.
 await p.goto(before);await quality.waitFor({state:'attached'});
 await p.evaluate(()=>{
  itdaPaste('queued before View Only');
  const toggle=()=>document.querySelector('[data-t=viewonly]').click();
  toggle();toggle();
  fixtureRfb._clipboardServerCapabilitiesFormats={1:true};
 });
 await p.clock.runFor(200);
 assert(await p.evaluate(()=>!fixtureRfb.pastes?.length),'View Only left a deferred paste queued');
 // Text offered while read-only and connecting must not be accepted for a later handshake.
 await p.evaluate(()=>{
  const toggle=()=>document.querySelector('[data-t=viewonly]').click();
  fixtureRfb._rfbConnectionState='connecting';
  toggle();itdaPaste('offered during View Only');toggle();
  fixtureRfb._rfbConnectionState='connected';fixtureRfb.dispatchEvent(new Event('connect'));
 });
 assert(await p.evaluate(()=>!fixtureRfb.pastes?.length),'View Only accepted text before the connection was ready');
 await p.evaluate(()=>itdaPaste('new clipboard text'));
 assert(await p.evaluate(()=>fixtureRfb.pastes?.join()==='new clipboard text'),'fresh text did not reach the remote after View Only');
 // Text offered with sharing enabled still waits for Extended Clipboard.
 await p.evaluate(()=>{
  fixtureRfb._clipboardServerCapabilitiesFormats={};
  itdaPaste('한글 클립보드');
 });
 assert(await p.evaluate(()=>fixtureRfb.pastes.length===1),'text did not wait for Extended Clipboard');
 await p.evaluate(()=>{fixtureRfb._clipboardServerCapabilitiesFormats={1:true};});
 await p.clock.runFor(200);
 assert(await p.evaluate(()=>fixtureRfb.pastes.length===2&&fixtureRfb.pastes[1]==='한글 클립보드'),'authorized deferred text did not arrive exactly once');
 // An initial handshake followed by a legacy server still delivers allowed text.
 await p.goto(before+'&hold=1');
 await p.waitForFunction(()=>window.fixtureRfb);
 await p.evaluate(()=>{
  fixtureRfb._rfbConnectionState='connecting';
  itdaPaste('legacy clipboard');
  fixtureRfb._rfbConnectionState='connected';fixtureRfb.dispatchEvent(new Event('connect'));
 });
 await p.clock.runFor(1400);
 assert(await p.evaluate(()=>!fixtureRfb.pastes?.length),'legacy fallback skipped the capability wait');
 await p.clock.runFor(200);
 assert(await p.evaluate(()=>fixtureRfb.pastes?.join()==='legacy clipboard'),'preconnect text did not reach a legacy server exactly once');
 // The old transport can dispatch an event after a replacement takes ownership.
 await p.goto(before);await quality.waitFor({state:'attached'});
 const clips=await p.evaluate(()=>{
  const copy=(rfb,text)=>rfb.dispatchEvent(new CustomEvent('clipboard',{detail:{text}}));
  const retired=fixtureRfb;
  itdaHp({id:'studio',quality:false,ok:true});
  const active=fixtureRfb;
  copy(retired,'retired clipboard');
  copy(active,'active clipboard');
  document.querySelector('[data-t=viewonly]').click();
  copy(active,'view only clipboard');
  document.querySelector('[data-t=viewonly]').click();
  ItdaMonitorOwner.shutdown();
  copy(active,'closed clipboard');
  return {replaced:retired!==active,texts:ipcEvents.filter(m=>m.ev==='clip').map(m=>m.text)};
 });
 assert(clips.replaced,'fixture did not replace the transport');
 assert(clips.texts.length===1&&clips.texts[0]==='active clipboard','clipboard accepted from a retired, restricted or closed transport: '+JSON.stringify(clips.texts));
 // Native shutdown can arrive before the drop callback or after it schedules a retry.
 for(const delay of [0,100]){
  await p.goto(before);await quality.waitFor({state:'attached'});
  let closing=await app();
  if(delay){
   await p.evaluate(()=>fixtureRfb.dispatchEvent(new Event('disconnect')));
   await p.clock.runFor(delay);
   closing=await app();
   assert(closing.reconnecting===1,'fixture did not schedule a retry before shutdown');
   await p.evaluate(()=>ItdaMonitorOwner.shutdown());
  }else await p.evaluate(()=>{
   fixtureRfb.dispatchEvent(new Event('disconnect'));
   ItdaMonitorOwner.shutdown();
  });
  await p.clock.runFor(11000);
  const closed=await app();
  assert(closed.sessions===closing.sessions&&closed.errors===closing.errors&&closed.reconnecting===closing.reconnecting,'native shutdown left an active drop or reconnect callback: '+JSON.stringify(closed));
  const toast=p.locator('#toast');
  assert(await toast.isHidden(),'an unrelated toast remained before the late quality response');
  await p.evaluate(()=>itdaHp({id:'studio',quality:true,ok:true}));
  assert(await toast.isHidden(),'a quality response notified the closed viewer');
  assert((await app()).sessions===closing.sessions,'a quality response reopened the viewer after native shutdown');
 }
 // Screen Sharing stood in for a locked Mac: ask until it's unlocked, then switch once.
 mode={hp:false,locked:true,reason:'화면이 잠겨 있어 고성능 모드로 보여 줄 수 없습니다'};hpReady=false;readyRequests=0;
 await p.goto(before);
 await p.waitForFunction(()=>document.querySelector('[data-t=hp]')?.title.includes('연결되지 않음'));
 assert(await p.evaluate(()=>[...document.querySelectorAll('.toast')].some(t=>t.textContent.includes('자동으로 고성능 모드로 전환'))),'locked fallback did not say it will switch');
 const info = p.locator('[data-t=hp-info]');
 const panel = p.locator('#sheet[data-kind=hp-info]');
 await press(info);
 assert((await panel.innerText()).includes('로그인 화면') && (await panel.innerText()).includes('자동으로 고성능'), 'the persistent lock status did not explain automatic recovery');
 assert(await panel.locator('[data-a=hp-action]').count() === 0, 'lock state offered setup instead of waiting for the screen');
 const lockedSessions=await p.evaluate(()=>fixtureSessions);
 await p.clock.runFor(4100);await p.waitForTimeout(50);await p.clock.runFor(4100);await p.waitForTimeout(50);
 assert(readyRequests>=2&&await p.evaluate(()=>fixtureSessions)===lockedSessions,'still-locked checks reconnected or never asked: '+readyRequests);
 hpReady=true;mode={hp:true};
 await p.clock.runFor(4100);await p.waitForTimeout(100);
 assert(await p.evaluate(()=>fixtureSessions)===lockedSessions+1,'unlock did not switch to high-performance');
 await panel.locator('.hp-mode-name').filter({hasText:'고성능'}).waitFor();
 // A press meant as "try again" landing just after the switch must not turn it off.
 await press(hp);
 assert(!await p.evaluate(()=>ipcEvents.some(m=>m.ev==='hp-off')),'a press during the unlock switch turned high-performance off');
 const asked=readyRequests;await p.clock.runFor(20000);await p.waitForTimeout(50);
 assert(readyRequests===asked,'kept asking after switching: '+(readyRequests-asked));
 await press(hp);
 assert(await p.evaluate(()=>ipcEvents.some(m=>m.ev==='hp-off')),'after the switch settled the button no longer turns high-performance off');
 // The Mac locks during high-performance sharing: the gateway ends it with LOCKED_CLOSE. The
 // viewer reconnects at once (no drop/retry countdown), lands on Screen Sharing with the locked
 // message, and switches back once unlocked.
 hpReady=false;mode={hp:true};
 await p.goto(before);await quality.waitFor({state:'attached'});
 const lockDrop=()=>p.evaluate(()=>{fixtureWs.dispatchEvent(new CloseEvent('close',{code:4030,reason:'그 Mac의 화면이 잠겨 기본 화면 공유로 다시 연결합니다'}));fixtureRfb.dispatchEvent(new Event('disconnect'));});
 {
  const base=await app();
  mode={hp:false,locked:true,reason:'화면이 잠겨 있어 고성능 모드로 보여 줄 수 없습니다'};readyRequests=0;
  await lockDrop();
  await p.clock.runFor(100);await p.waitForTimeout(50);
  const now=await app();
  assert(now.sessions===base.sessions+1&&now.reconnecting===base.reconnecting&&now.errors===base.errors&&!now.status,'a lock during high-performance did not reconnect at once: '+JSON.stringify(now));
  assert(await p.evaluate(()=>[...document.querySelectorAll('.toast')].some(t=>t.textContent.includes('잠겨'))),'a lock during high-performance said nothing');
  await p.waitForFunction(()=>document.querySelector('[data-t=hp]')?.title.includes('연결되지 않음'));
  assert(await p.evaluate(()=>[...document.querySelectorAll('.toast')].some(t=>t.textContent.includes('자동으로 고성능 모드로 전환'))),'the reconnect after a lock did not say it will switch back');
  const locked=await p.evaluate(()=>fixtureSessions);
  hpReady=true;mode={hp:true};
  await p.clock.runFor(4100);await p.waitForTimeout(100);
  assert(await p.evaluate(()=>fixtureSessions)===locked+1&&readyRequests>=1,'unlock after a lock during high-performance did not switch back');
  // A second lock close soon after is handled as an ordinary drop (no reconnect loop).
  const again=await app();
  await lockDrop();
  await p.clock.runFor(100);
  const dropped=await app();
  assert(dropped.reconnecting===again.reconnecting+1&&dropped.sessions===again.sessions,'a repeated lock close looped instead of the usual drop handling: '+JSON.stringify(dropped));
  await p.clock.runFor(2100);
 }
 // Another user's session can last much longer than a lock. Keep the fallback connected
 // and check every 30 seconds from the start.
 hpReady=false;mode={hp:true};
 await p.clock.runFor(16000);
 await p.goto(before);await quality.waitFor({state:'attached'});
 {
  const base=await app();
  mode={hp:false,locked:true,other_user:true,reason:'다른 사용자가 이 Mac 화면을 쓰고 있어 고성능 모드로 보여 줄 수 없습니다'};readyRequests=0;
  await p.evaluate(()=>{fixtureWs.dispatchEvent(new CloseEvent('close',{code:4030,reason:'다른 사용자가 그 Mac 화면을 쓰기 시작해 기본 화면 공유로 다시 연결합니다'}));fixtureRfb.dispatchEvent(new Event('disconnect'));});
  await p.clock.runFor(100);await p.waitForTimeout(50);
  const now=await app();
  assert(now.sessions===base.sessions+1&&now.reconnecting===base.reconnecting&&!now.status,'another user taking the screen did not reconnect at once: '+JSON.stringify(now));
  const toasts=()=>p.evaluate(()=>[...document.querySelectorAll('.toast')].map(t=>t.textContent).join('|'));
  await p.waitForFunction(()=>document.querySelector('[data-t=hp]')?.title.includes('연결되지 않음'));
  const said=await toasts();
  assert(said.includes('다른 사용자가')&&said.includes('화면이 돌아오면')&&!said.includes('자동으로 고성능 모드로 전환'),'another user taking the screen was explained as a lock: '+said);
  const taken=await p.evaluate(()=>fixtureSessions);
  await p.clock.runFor(24000);await p.waitForTimeout(30);
  assert(readyRequests===0,'started SSH readiness checks while the other user was still active: '+readyRequests);
  await p.clock.runFor(7000);await p.waitForTimeout(80);
  assert(readyRequests===1,'did not check readiness around 30 seconds: '+readyRequests);
  for(let i=0;i<30;i++){await p.clock.runFor(31000);await p.waitForTimeout(10);}
  assert(readyRequests>=25&&readyRequests<=32,'readiness checks drifted from the 30-second interval: '+readyRequests);
  assert(await p.evaluate(()=>fixtureSessions)===taken,'readiness checks reopened the fallback session');
  hpReady=true;mode={hp:true};
  for(let i=0;i<3;i++){await p.clock.runFor(15000);await p.waitForTimeout(20);}
  assert(await p.evaluate(()=>fixtureSessions)===taken+1,'did not switch back once the screen came back after 15 minutes');
  assert((await toasts()).includes('화면이 돌아와'),'the switch back did not say why');
 }
 // Connection causes select recovery actions without guessing which permission is off.
 async function showMode(report) {
  mode = report;
  await p.goto(before);
  if (host.hp.on) await p.waitForFunction(() => !document.querySelector('[data-t=hp-info]')?.title.includes('확인 중') && !!document.querySelector('[data-t=hp-info]'));
  await press(info);
  await panel.waitFor();
 }
 host.hp.on = false;
 await showMode(null);
 assert((await panel.innerText()).includes('기본 화면 공유'),'the ordinary connection did not identify Screen Sharing');
 assert(await panel.locator('[data-a=hp-action]').isVisible(),'ordinary Screen Sharing cannot open the setup');
 host.hp.on = true;
 await showMode({hp:false,code:'srv.hpNoPassword',setup:true});
 assert((await panel.innerText()).includes('아직 설정되어 있지 않습니다'),'missing setup is indistinguishable from a connection failure');
 await panel.locator('[data-a=hp-action]').click();
 assert(await p.evaluate(() => ipcEvents.some(m=>m.ev==='hp-upgrade')),'not-configured state did not start setup');
 await showMode({hp:false,code:'srv.hpSshRefused'});
 assert((await panel.innerText()).includes('공유 → 원격 로그인'),'SSH refusal lacked the Remote Login remedy');
 const prior = await p.evaluate(() => fixtureSessions);
 await panel.locator('[data-a=hp-action]').click();
 await p.waitForFunction(n => fixtureSessions === n + 1, prior);
 assert(!await p.evaluate(() => ipcEvents.some(m=>m.ev==='hp-upgrade')),'Remote Login refusal restarted setup');
 await showMode({hp:false,code:'srv.hpScreenDenied'});
 const permissionReq = await p.evaluate(() => ipcEvents.filter(m=>m.ev==='hp-status').at(-1)?.req);
 await sendStatus(permissionReq,{screen:false,access:false,running:true,quality_active:false});
 assert((await panel.innerText()).includes('화면 기록 권한') && (await panel.innerText()).includes('손쉬운 사용 권한'),'remote permission diagnosis did not display both observed grants');
 await panel.locator('[data-a=hp-screen]').click();
 assert(await p.evaluate(() => ipcEvents.some(m=>m.ev==='hp-permissions' && m.permission==='screen')),'Screen Recording action did not open remote settings');
 await p.evaluate(()=>itdaHp({id:'studio',helper:true}));
 await panel.locator('[data-a=hp-access]').click();
 assert(await p.evaluate(() => ipcEvents.some(m=>m.ev==='hp-permissions' && m.permission==='access')),'Accessibility action did not open remote settings');

 await showMode({hp:true});
 assert((await info.locator('small').textContent()).includes('고성능') && (await info.locator('.tl').textContent())==='연결 모드' && !await p.locator('[data-t=more].note').count(),'the menu does not name the actual mode, or still marks a problem');
 let qualityReq = await p.evaluate(() => ipcEvents.filter(m=>m.ev==='hp-status').at(-1).req);
 await sendStatus(qualityReq,{quality:'native',quality_selected:'points',capture_width:2880,capture_height:1800});
 const values = () => panel.locator('dd').allTextContents();
 assert((await values())[0].includes('Retina') && (await values())[1].includes('빠르게'),'pending Fast conflated selected and active capture');
 assert((await panel.innerText()).includes('모두 연결을 끊고'),'pending change did not explain the last viewer');
 await panel.locator('[data-a=hp-quality]').click();
 assert(await p.evaluate(() => ipcEvents.some(m=>m.ev==='hp-quality' && m.native===true)),'pending Fast cannot be changed back to Retina');
 await p.evaluate(()=>itdaHp({id:'studio',quality:true,ok:true}));
 await panel.locator('.hp-mode-name').filter({hasText:'고성능'}).waitFor();
 qualityReq = await p.evaluate(() => ipcEvents.filter(m=>m.ev==='hp-status').at(-1).req);
 await sendStatus(qualityReq,{quality:'points',quality_selected:'native'});
 assert((await values())[0].includes('빠르게') && (await values())[1].includes('Retina'),'pending Retina conflated selected and active capture');
 await sendStatus(qualityReq,{quality:'native',quality_selected:'native',capture_width:2880,capture_height:1800});
 assert(!(await panel.innerText()).includes('모두 연결을 끊고'),'applied Retina still shows pending');
 // Across reconnects "current vs next" comes only from the new connection's status: a reply
 // to the old one can't fill it in, and a drop that reconnects starts from "checking".
 const oldReq = qualityReq;
 await panel.locator('[data-a=hp-quality]').click();
 const viaChange = await p.evaluate(() => fixtureSessions);
 await p.evaluate(()=>itdaHp({id:'studio',quality:false,ok:true}));
 await p.waitForFunction(n => fixtureSessions === n + 1, viaChange);
 await panel.locator('.hp-mode-name').filter({hasText:'고성능'}).waitFor();
 await sendStatus(oldReq,{quality:'points',quality_selected:'native'});
 assert(await panel.locator('dd').count() === 0,'a reply to the previous connection filled in current/next');
 qualityReq = await p.evaluate(() => ipcEvents.filter(m=>m.ev==='hp-status').at(-1).req);
 assert(qualityReq !== oldReq,'the reconnect reused the old status request');
 await sendStatus(qualityReq,{quality:'native',quality_selected:'points',capture_width:2880,capture_height:1800});
 assert((await values())[0].includes('Retina') && (await values())[1].includes('빠르게') && (await panel.innerText()).includes('모두 연결을 끊고'),'pending Fast after a reconnect');
 const beforeDrop = await p.evaluate(() => fixtureSessions);
 await p.evaluate(() => fixtureRfb.disconnect());
 for (let i = 0; i < 4 && await p.evaluate(n => fixtureSessions === n, beforeDrop); i++) { await p.clock.runFor(2100); await p.waitForTimeout(20); }
 assert(await p.evaluate(n => fixtureSessions === n + 1, beforeDrop),'the dropped connection did not reconnect');
 await sendStatus(qualityReq,{quality:'points',quality_selected:'points'});
 await press(info);
 await panel.waitFor();
 assert(await panel.locator('dd').count() === 0,'a dropped connection kept its old current/next');
 const afterDrop = await p.evaluate(() => ipcEvents.filter(m=>m.ev==='hp-status').at(-1).req);
 await sendStatus(afterDrop,{quality:'points',quality_selected:'points'});
 assert((await values())[0].includes('빠르게') && (await values())[1].includes('빠르게') && !(await panel.innerText()).includes('모두 연결을 끊고'),'applied Fast after a drop still shows pending');
 await p.evaluate(() => I18N.setPref('en'));
 assert((await panel.innerText()).includes('Current capture') && (await panel.innerText()).includes('Selected for next capture'), 'English quality detail lost the two values');
 assert(errors.length===0,errors.join('\n'));
 console.log('PASS: HTTP500 and null mode unknown/retry; locked fallback switches once unlocked; a lock during high-performance reconnects through Screen Sharing and back; active capture and stale status guards; diagnostic retries preserve the attempt; retired connections cannot change the viewer; clipboard sharing follows current transport and View Only; mode panel explains recovery, remote permissions and both pending quality directions');
}finally{await browser.close();await new Promise(r=>server.close(r));}
