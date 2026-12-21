// What the web viewer shows across a reconnect, a replacement and window turns: the real viewer
// (index.html, viewer.js, as the app window: ?open=) and the real bundled noVNC against a
// synthetic RFB server on 127.0.0.1 (solid Raw frames, DesktopSize). The visible canvas is
// compared pixel by pixel with the session that owns the window:
//  - drop: the server resizes, then drops; the app's own reconnect gets a session of another
//    size and colour, and nothing else happens until every timer the drop could have set is past;
//  - replace: a quality change opens a new connection while the old one streams, and the old
//    socket ignores the close and keeps writing its colour for a while before it closes;
//  - turn: the window turns (portrait/landscape) while frames stream, the colour changes and
//    the server resizes.
// `served` counts the replies the server wrote to a session, not what the page drew: each check
// waits for more replies after the event, then reads the canvas itself. The page's own sockets
// are counted in the browser too (messages delivered to the page, before and after its close()).
// No real host, account or network. ENGINE=webkit runs it in WebKit (as the Mac app's WKWebView).
// SELFTEST_WRONG=drop|replace|turn reads that scenario's last check against the old colour: the
// run must fail there (exit 1), after the earlier checks passed; exit 2 means it failed elsewhere.
//   PLAYWRIGHT=/path/to/playwright/index.mjs [ENGINE=webkit] node scripts/viewer-reconnect-pixels-e2e.mjs
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {fileURLToPath,pathToFileURL} from 'node:url';
const root=path.resolve(path.dirname(fileURLToPath(import.meta.url)),'..');
const pw=await import(process.env.PLAYWRIGHT?pathToFileURL(process.env.PLAYWRIGHT).href:'playwright');
const engine=process.env.ENGINE==='webkit'?'webkit':'chromium';
const executable=engine==='webkit'?process.env.WEBKIT:process.env.CHROMIUM;
const WRONG=process.env.SELFTEST_WRONG||'';
if(WRONG&&!['drop','replace','turn'].includes(WRONG))throw new Error('SELFTEST_WRONG: drop, replace or turn');
// The app window's timers, read from viewer.js: the wait after a disconnect before it counts as a
// drop, and the retry delay (tries * step, at most cap; the first retry after a drop is tries = 1).
const viewerJs=fs.readFileSync(path.join(root,'web/viewer/viewer.js'),'utf8');
const dropMs=Number(viewerJs.match(/if \(APP\) return setTimeout\(\(\) => \{[\s\S]*?\}, (\d+)\);/)?.[1]);
const [retryStep,retryCap]=(viewerJs.match(/Math\.min\(S\.tries \* (\d+), (\d+)\)\);/)||[]).slice(1).map(Number);
assert.ok(dropMs>0&&retryStep>0&&retryCap>=retryStep,'viewer.js drop and retry timers found');
const firstRetryMs=Math.min(retryStep,retryCap);
// Timer slack for the "nothing more happens" windows: waiting longer only makes them stricter.
const SLACK=300;
// until()'s limit; the lingering old link is held through at most two such waits before its check.
const UNTIL_MS=10000,LINGER_HOLD_MS=2*UNTIL_MS,LINGER_BACKLOG=8<<20;
const host={id:'pixels-fixture',label:'Studio',name:'Studio',kind:'vnc',os:'mac',hp:{on:false},opts:{}};
const GREEN=[30,200,90],PINK=[200,40,160],BLUE=[20,90,220];
const peers=[],sockets=new Set(),serverErrors=[];
let plan=()=>({w:64,h:48,colour:GREEN});
const server=http.createServer((req,res)=>{
 const url=new URL(req.url,'http://localhost');
 const json=v=>{res.setHeader('Content-Type','application/json');res.end(JSON.stringify(v));};
 if(url.pathname==='/api/me')return json({local:true});
 if(url.pathname==='/api/hosts')return json([host]);
 if(url.pathname==='/api/accounts')return json([]);
 if(url.pathname.startsWith('/api/'))return json({ok:true});
 const name=url.pathname==='/'?'index.html':url.pathname.slice(1);
 const loc=/^(i18n\.js|locales\/[\w.-]+\.js)$/.test(name);
 if(!['index.html','viewer.js','viewer.css','monitors.js','interaction.js','novnc.min.js','manifest.webmanifest'].includes(name)&&!loc){res.writeHead(404);return res.end();}
 res.setHeader('Content-Type',name.endsWith('.js')?'text/javascript':name.endsWith('.css')?'text/css':'text/html');res.end(fs.readFileSync(path.join(root,loc?'web':'web/viewer',name)));
});
server.on('connection',s=>{sockets.add(s);s.on('close',()=>sockets.delete(s));});
function frame(bytes){let h;if(bytes.length<126)h=Buffer.from([0x82,bytes.length]);else if(bytes.length<65536){h=Buffer.alloc(4);h[0]=0x82;h[1]=126;h.writeUInt16BE(bytes.length,2);}else{h=Buffer.alloc(10);h[0]=0x82;h[1]=127;h.writeBigUInt64BE(BigInt(bytes.length),2);}return Buffer.concat([h,bytes]);}
const u16=n=>{const b=Buffer.alloc(2);b.writeUInt16BE(n);return b;};
const u32=n=>{const b=Buffer.alloc(4);b.writeUInt32BE(n>>>0);return b;};
const rect=(x,y,w,h,e,d=Buffer.alloc(0))=>Buffer.concat([u16(x),u16(y),u16(w),u16(h),u32(e),d]);
const update=rects=>Buffer.concat([Buffer.from([0,0]),u16(rects.length),...rects]);
// noVNC asks for 32-bit pixels with red in the low byte: R, G, B, unused.
const solid=(w,h,[r,g,b])=>{const d=Buffer.alloc(w*h*4);for(let i=0;i<d.length;i+=4){d[i]=r;d[i+1]=g;d[i+2]=b;}return d;};
server.on('upgrade',(req,socket)=>{
 const accept=createHash('sha1').update(req.headers['sec-websocket-key']+'258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
 socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: '+accept+'\r\nSec-WebSocket-Protocol: binary\r\n\r\n');
 const p=plan(peers.length);
 // served: replies written; wroteAfterClose: frames written after the page's close frame arrived.
 const peer={...p,lingerHeld:!!p.lingerFrames,lingerTimer:null,at:Date.now(),open:true,closedBy:null,closedAt:0,served:0,wroteAfterClose:0,send:d=>{if(peer.open&&!socket.destroyed)socket.write(frame(d));}};
 peer.picture=()=>peer.send(update([rect(0,0,peer.w,peer.h,0,solid(peer.w,peer.h,peer.colour))]));
 peer.resize=(w,h)=>{peer.w=w;peer.h=h;peer.send(update([rect(0,0,w,h,-223),rect(0,0,w,h,0,solid(w,h,peer.colour))]));};
 const closed=by=>{peer.open=false;peer.closedBy=by;peer.closedAt=Date.now();};
 peer.drop=()=>{closed('server');socket.destroy();};
 peer.releaseLinger=()=>{peer.lingerHeld=false;};
 // A broken exchange is recorded and the socket closed; the run fails after its normal cleanup.
 const fail=why=>{serverErrors.push(`session ${peers.indexOf(peer)}: ${why}`);if(peer.open)closed('fixture error');socket.destroy();};
 peers.push(peer);
 peer.send(Buffer.from('RFB 003.008\n'));
 let wire=Buffer.alloc(0),input=Buffer.alloc(0),phase=0;
 const consume=()=>{for(;;){
  if(phase===0){if(input.length<12)return;input=input.subarray(12);phase=1;peer.send(Buffer.from([1,1]));}
  else if(phase===1){if(input.length<1)return;input=input.subarray(1);phase=2;peer.send(u32(0));}
  else if(phase===2){if(input.length<1)return;input=input.subarray(1);phase=3;const n=Buffer.from('fixture');peer.send(Buffer.concat([u16(peer.w),u16(peer.h),Buffer.from([32,24,0,1,0,255,0,255,0,255,16,8,0,0,0,0]),u32(n.length),n]));}
  else{
   if(!input.length)return;const t=input[0];let n=({0:20,3:10,4:8,5:6,150:10,248:9})[t];
   if(t===2){if(input.length<4)return;n=4+input.readUInt16BE(2)*4;}
   if(t===6){if(input.length<8)return;n=8+Math.abs(input.readInt32BE(4));}
   if(t===248){if(input.length<9)return;n=9+input[8];}
   if(t===255){if(input.length<4)return;n=4;}
   if(!n)return fail('unexpected client message '+t);
   if(input.length<n)return;input=input.subarray(n);
   // Every request answered with the whole picture: a steady stream of updates.
   if(t===3)setImmediate(()=>{if(peer.open){peer.picture();peer.served++;}});
  }
 }};
 socket.on('data',chunk=>{if(!peer.open)return;wire=Buffer.concat([wire,chunk]);while(wire.length>=2){const op=wire[0]&15;let n=wire[1]&127,at=2;if(n===126){if(wire.length<4)return;n=wire.readUInt16BE(2);at=4;}else if(n===127){if(wire.length<10)return;n=Number(wire.readBigUInt64BE(2));at=10;}if(wire.length<at+4+n)return;const mask=wire.subarray(at,at+4),pl=Buffer.from(wire.subarray(at+4,at+4+n));for(let i=0;i<n;i++)pl[i]^=mask[i&3];wire=wire.subarray(at+4+n);
  if(op===8){
   // A slow old link: it ignores the close and keeps writing its own picture for a while.
   // It writes at least lingerFrames frames, and on until the check that reads the canvas while it
   // writes has run (releaseLinger), so a slow runner cannot see it closed before that check. Bounded:
   // held past LINGER_HOLD_MS is a fixture error (the run fails), and it stops adding to a backlog the
   // page does not read; its timer goes with the socket.
   if(peer.lingerFrames){let left=peer.lingerFrames;peer.lingering=true;const since=Date.now();const go=()=>{peer.lingerTimer=null;if(socket.destroyed)return;
    if(left>0||peer.lingerHeld){
     if(peer.lingerHeld&&Date.now()-since>LINGER_HOLD_MS)return fail(`old link held ${LINGER_HOLD_MS} ms without the check's release`);
     if(socket.writableLength<LINGER_BACKLOG){socket.write(frame(update([rect(0,0,peer.w,peer.h,0,solid(peer.w,peer.h,peer.colour))])));peer.wroteAfterClose++;left--;}
     peer.lingerTimer=setTimeout(go,10);}
    else{closed('client, late');socket.end();}};return go();}
   closed('client');socket.end();return;
  }
  if(op===2||op===0){input=Buffer.concat([input,pl]);consume();if(!peer.open)return;}}});
 socket.on('close',()=>{clearTimeout(peer.lingerTimer);peer.lingerTimer=null;if(peer.open)closed('peer');});
 socket.on('error',()=>{});
});
await new Promise(r=>server.listen(0,'127.0.0.1',r));
const pause=ms=>new Promise(r=>setTimeout(r,ms));
const until=async(what,ok,ms=UNTIL_MS)=>{const end=Date.now()+ms;for(;;){if(serverErrors.length)throw new Error('fixture: '+serverErrors.join('; '));if(await ok())return;if(Date.now()>end)throw new Error('timed out: '+what);await pause(20);}};
// After an event: the server has written `more` further replies (requests kept coming).
const servedMore=async(peer,more,what)=>{const from=peer.served;await until(what,()=>peer.served>=from+more);};
let browser,page;const errors=[];
const look=()=>page.evaluate(()=>{const cs=[...document.querySelectorAll('#screen canvas')],c=cs[0];if(!c||!c.width)return{canvases:cs.length};const d=c.getContext('2d').getImageData(0,0,c.width,c.height).data,count={};for(let i=0;i<d.length;i+=4){const k=d[i]+','+d[i+1]+','+d[i+2];count[k]=(count[k]||0)+1;}return{canvases:cs.length,w:c.width,h:c.height,count};});
async function shows(what,{w,h,colour,not}){
 const v=await look();
 assert.equal(v.canvases,1,what+': one canvas');
 assert.deepEqual([v.w,v.h],[w,h],what+': the owner\'s size');
 assert.equal(v.count[colour.join(',')]||0,w*h,what+': every pixel the owner\'s colour '+JSON.stringify(v.count));
 assert.equal(v.count[not.join(',')]||0,0,what+': no pixel of the old session');
}
// A scenario's last check; with SELFTEST_WRONG naming the scenario it reads the old colour instead.
let designated='';
async function lastCheck(scenario,what,{owner,old,...size}){
 if(WRONG!==scenario)return shows(what,{...size,colour:owner,not:old});
 designated=scenario+' / '+what;
 return shows(what,{...size,colour:old,not:owner});
}
async function viewer(){
 const ctx=await browser.newContext({locale:'en-US',viewport:{width:900,height:640},serviceWorkers:'block'});
 await ctx.route('**/*',r=>new URL(r.request().url()).hostname==='127.0.0.1'?r.continue():r.abort());
 await ctx.addInitScript(()=>{
  window.ipcEvents=[];window.ipc={postMessage:m=>{try{window.ipcEvents.push(JSON.parse(m).ev);}catch(_){}}};
  // The page's sockets as the browser delivers them: real WebSocket objects (noVNC checks
  // their prototype), with listeners that count messages before and after close().
  const WS=window.WebSocket;window.wsLog=[];
  const Counted=function(url,protocols){
   const ws=new WS(url,protocols),rec={received:0,afterCloseCall:0,closeCalled:false,closeEvent:null};
   window.wsLog.push(rec);
   ws.addEventListener('message',()=>{rec.received++;if(rec.closeCalled)rec.afterCloseCall++;});
   ws.addEventListener('close',e=>{rec.closeEvent={code:e.code,wasClean:e.wasClean,afterCloseCall:rec.afterCloseCall};});
   ws.close=function(...a){rec.closeCalled=true;rec.receivedAtCloseCall=rec.received;return WS.prototype.close.apply(this,a);};
   return ws;
  };
  Counted.prototype=WS.prototype;
  for(const k of ['CONNECTING','OPEN','CLOSING','CLOSED'])Counted[k]=WS[k];
  window.WebSocket=Counted;
 });
 page=await ctx.newPage();
 page.on('pageerror',e=>errors.push(e.message));
 await page.goto(`http://127.0.0.1:${server.address().port}/?open=${host.id}`);
 await until('first picture',()=>peers[0]?.served>=3);
 return ctx;
}
const events=()=>page.evaluate(()=>window.ipcEvents.filter(e=>!e.startsWith('monitor')));
const sessionEvents=async()=>(await events()).filter(e=>['connected','reconnecting','reconnected','error'].includes(e));
const wsLog=()=>page.evaluate(()=>window.wsLog);
const report=[];
try{
 browser=await pw[engine].launch({...(executable?{executablePath:executable}:{}),headless:true});
 // drop: resized, then dropped; the reconnect gets a session of another size and colour.
 peers.length=0;plan=i=>i===0?{w:64,h:48,colour:GREEN}:{w:72,h:40,colour:PINK};
 let ctx=await viewer();
 await shows('first picture',{w:64,h:48,colour:GREEN,not:PINK});
 peers[0].resize(96,64);await servedMore(peers[0],2,'resized picture');
 await shows('after the server resize',{w:96,h:64,colour:GREEN,not:PINK});
 const dropAt=Date.now();peers[0].drop();
 await until('reconnect',()=>peers[1]?.served>=3,firstRetryMs+5000);
 const retryAfter=peers[1].at-dropAt;
 assert.ok(retryAfter>=firstRetryMs,`the reconnect waits the retry delay (${retryAfter} ms, delay ${firstRetryMs} ms)`);
 await shows('after the reconnect',{w:72,h:40,colour:PINK,not:GREEN});
 await until('reconnected event',async()=>(await events()).includes('reconnected'));
 // Every timer the drop could have set (drop wait, then a retry of at most one delay) has fired
 // by now plus one more delay: no second connection, no further event, the same picture.
 const quietUntil=peers[1].at+dropMs+firstRetryMs+SLACK;
 await servedMore(peers[1],20,'replies after the reconnect');
 await pause(Math.max(0,quietUntil-Date.now()));
 assert.deepEqual(await sessionEvents(),['connected','reconnecting','reconnected'],'one drop, one reconnect');
 assert.equal(peers.length,2,'no further connection');assert.equal((await wsLog()).length,2,'the page opened two sockets');
 assert.ok(peers[1].open,'the new session stays open');
 const servedAtEnd=peers[1].served;await servedMore(peers[1],3,'still drawing after the retry window');
 await lastCheck('drop','after the retry window',{w:72,h:40,owner:PINK,old:GREEN});
 report.push(`drop: reconnect ${retryAfter} ms after the drop (delay ${firstRetryMs} + drop wait ${dropMs}), quiet ${quietUntil-peers[1].at} ms after it, ${servedAtEnd} replies`);
 await ctx.close();
 // replace: a new connection while the old one streams; the old socket lingers past the close.
 peers.length=0;plan=i=>i===0?{w:64,h:48,colour:GREEN,lingerFrames:100}:{w:64,h:48,colour:BLUE};
 ctx=await viewer();
 await page.evaluate(id=>window.itdaHp({id,quality:true,ok:true}),host.id);
 await until('replacement',()=>peers[1]?.served>=3);
 await until('old link writing after the close',()=>peers[0].wroteAfterClose>=10);
 await shows('while the old link still writes',{w:64,h:48,colour:BLUE,not:GREEN});
 assert.equal(peers[0].closedBy,null,'that check ran while the old link still wrote');
 peers[0].releaseLinger();
 await until('old link closed late',()=>peers[0].closedBy==='client, late');
 const oldWs=()=>wsLog().then(l=>l[0]);
 await until('the page sees the old socket close',async()=>(await oldWs()).closeEvent);
 // The old link's close is past; its drop wait (and the event a drop would post) has run too.
 await pause(Math.max(0,peers[0].closedAt+dropMs+SLACK-Date.now()));
 await servedMore(peers[1],20,'replies after the old link closed');
 await lastCheck('replace','after the old link closed',{w:64,h:48,owner:BLUE,old:GREEN});
 assert.equal(peers.length,2,'no further connection');assert.equal((await wsLog()).length,2,'the page opened two sockets');
 assert.ok(peers[1].open,'the new session stays open');
 // A replacement reports its own connected (S.tries is 0), and nothing about a drop.
 assert.deepEqual(await sessionEvents(),['connected','connected'],'no drop, error or reconnect reported');
 const o=await oldWs();
 assert.ok(o.closeCalled,'the viewer closed the old socket');
 report.push(`replace: old link wrote ${peers[0].wroteAfterClose} frames after the close frame; the page received ${o.received} messages on it, ${o.afterCloseCall} of them after close() (close event code ${o.closeEvent.code})`);
 await ctx.close();
 // turn: portrait/landscape while frames stream, a colour change and a server resize.
 peers.length=0;plan=()=>({w:64,h:48,colour:GREEN});
 ctx=await viewer();
 const p=peers[0];
 for(const [i,[w,h]] of [[640,900],[900,640],[480,800],[900,640]].entries()){
  await page.setViewportSize({width:w,height:h});
  if(i===1)p.colour=BLUE;
  if(i===2)p.resize(80,60);
  await servedMore(p,3,'replies after turn '+i);
 }
 await servedMore(p,20,'replies after the last turn');
 await lastCheck('turn','after the turns',{w:80,h:60,owner:BLUE,old:GREEN});
 assert.equal(peers.length,1,'turning opens no connection');assert.equal((await wsLog()).length,1,'the page opened one socket');
 assert.ok(p.open,'the session stays open');
 await ctx.close();
 assert.deepEqual(serverErrors,[],'fixture errors');
 assert.deepEqual(errors,[],'page errors');
 if(WRONG){console.error(`SELFTEST_WRONG=${WRONG}: no check failed`);process.exitCode=3;}
 else{for(const r of report)console.log(r);console.log(`viewer reconnect pixels (${engine}): drop/reconnect, replacement with a lingering old link, turns: ok`);}
}catch(e){
 const msg=String(e.message||e);
 if(WRONG&&designated&&msg.startsWith(designated.split(' / ')[1]+':')){console.error(`SELFTEST_WRONG=${WRONG}: failed at the designated check (${designated}): ${msg.split('\n')[0]}`);process.exitCode=1;}
 else{console.error(msg);console.error(peers.map(p=>({w:p.w,h:p.h,colour:p.colour,open:p.open,closedBy:p.closedBy,served:p.served,wroteAfterClose:p.wroteAfterClose})));if(serverErrors.length)console.error('fixture errors',serverErrors);process.exitCode=WRONG?2:1;}
}
finally{for(const p of peers)clearTimeout(p.lingerTimer);if(browser)await browser.close();for(const s of sockets)s.destroy();await new Promise(r=>server.close(r));}
