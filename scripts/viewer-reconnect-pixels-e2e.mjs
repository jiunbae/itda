// What the web viewer shows across a reconnect, a replacement and window turns: the real viewer
// (index.html, viewer.js, as the app window: ?open=) and the real bundled noVNC against a
// synthetic RFB server on 127.0.0.1 (solid Raw frames, DesktopSize). The visible canvas is
// compared pixel by pixel with the session that owns the window:
//  - drop: the server resizes, then drops; the app's own reconnect gets a session of another
//    size and colour;
//  - replace: a quality change opens a new connection while the old one streams, and the old
//    socket ignores the close and keeps sending its colour for a while;
//  - turn: the window turns (portrait/landscape) while frames stream, the colour changes and
//    the server resizes.
// Each check waits for the new owner to have answered more requests after the event, then
// wants one canvas, the owner's size, every pixel the owner's colour and none the old one's.
// No real host, account or network. ENGINE=webkit runs it in WebKit (as the Mac app's WKWebView).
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
const host={id:'pixels-fixture',label:'Studio',name:'Studio',kind:'vnc',os:'mac',hp:{on:false},opts:{}};
const GREEN=[30,200,90],PINK=[200,40,160],BLUE=[20,90,220];
const peers=[],sockets=new Set();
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
 const peer={...p,open:true,closedBy:null,answered:0,stale:0,send:d=>{if(peer.open&&!socket.destroyed)socket.write(frame(d));}};
 peer.picture=()=>peer.send(update([rect(0,0,peer.w,peer.h,0,solid(peer.w,peer.h,peer.colour))]));
 peer.resize=(w,h)=>{peer.w=w;peer.h=h;peer.send(update([rect(0,0,w,h,-223),rect(0,0,w,h,0,solid(w,h,peer.colour))]));};
 peer.drop=()=>{peer.open=false;peer.closedBy='server';socket.destroy();};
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
   if(!n)throw new Error('unexpected client message '+t);
   if(input.length<n)return;input=input.subarray(n);
   // Every request answered with the whole picture: a steady stream of updates.
   if(t===3)setImmediate(()=>{if(peer.open){peer.picture();peer.answered++;}});
  }
 }};
 socket.on('data',chunk=>{wire=Buffer.concat([wire,chunk]);while(wire.length>=2){const op=wire[0]&15;let n=wire[1]&127,at=2;if(n===126){if(wire.length<4)return;n=wire.readUInt16BE(2);at=4;}else if(n===127){if(wire.length<10)return;n=Number(wire.readBigUInt64BE(2));at=10;}if(wire.length<at+4+n)return;const mask=wire.subarray(at,at+4),pl=Buffer.from(wire.subarray(at+4,at+4+n));for(let i=0;i<n;i++)pl[i]^=mask[i&3];wire=wire.subarray(at+4+n);
  if(op===8){
   // A slow old link: it ignores the close and keeps sending its own picture for a while.
   if(peer.lingerFrames){let left=peer.lingerFrames;const go=()=>{if(left-->0&&!socket.destroyed){socket.write(frame(update([rect(0,0,peer.w,peer.h,0,solid(peer.w,peer.h,peer.colour))])));peer.stale++;setTimeout(go,10);}else{peer.open=false;peer.closedBy='client, late';socket.end();}};return go();}
   peer.open=false;peer.closedBy='client';socket.end();return;
  }
  if(op===2||op===0){input=Buffer.concat([input,pl]);consume();}}});
 socket.on('close',()=>{if(peer.open){peer.open=false;peer.closedBy='peer';}});
 socket.on('error',()=>{});
});
await new Promise(r=>server.listen(0,'127.0.0.1',r));
const until=async(what,ok,ms=10000)=>{const end=Date.now()+ms;while(!(await ok())){if(Date.now()>end)throw new Error('timed out: '+what);await new Promise(r=>setTimeout(r,20));}};
// After an event: the owner has answered `more` further requests (the viewer kept drawing).
const answeredMore=async(peer,more,what)=>{const from=peer.answered;await until(what,()=>peer.answered>=from+more);};
let browser,page;const errors=[];
const look=()=>page.evaluate(()=>{const cs=[...document.querySelectorAll('#screen canvas')],c=cs[0];if(!c||!c.width)return{canvases:cs.length};const d=c.getContext('2d').getImageData(0,0,c.width,c.height).data,count={};for(let i=0;i<d.length;i+=4){const k=d[i]+','+d[i+1]+','+d[i+2];count[k]=(count[k]||0)+1;}return{canvases:cs.length,w:c.width,h:c.height,count};});
async function shows(what,{w,h,colour,not}){
 const v=await look();
 assert.equal(v.canvases,1,what+': one canvas');
 assert.deepEqual([v.w,v.h],[w,h],what+': the owner\'s size');
 assert.equal(v.count[colour.join(',')]||0,w*h,what+': every pixel the owner\'s colour '+JSON.stringify(v.count));
 assert.equal(v.count[not.join(',')]||0,0,what+': no pixel of the old session');
}
// SELFTEST_WRONG=1: the same checks against the old session's colour must fail.
const wrong=process.env.SELFTEST_WRONG==='1';
const expect=(owner,old)=>wrong?{colour:old,not:owner}:{colour:owner,not:old};
async function viewer(){
 const ctx=await browser.newContext({locale:'en-US',viewport:{width:900,height:640},serviceWorkers:'block'});
 await ctx.route('**/*',r=>new URL(r.request().url()).hostname==='127.0.0.1'?r.continue():r.abort());
 await ctx.addInitScript(()=>{window.ipcEvents=[];window.ipc={postMessage:m=>{try{window.ipcEvents.push(JSON.parse(m).ev);}catch(_){}}};});
 page=await ctx.newPage();
 page.on('pageerror',e=>errors.push(e.message));
 await page.goto(`http://127.0.0.1:${server.address().port}/?open=${host.id}`);
 await until('first picture',()=>peers[0]?.answered>=3);
 return ctx;
}
const events=()=>page.evaluate(()=>window.ipcEvents.filter(e=>!e.startsWith('monitor')));
try{
 browser=await pw[engine].launch({...(executable?{executablePath:executable}:{}),headless:true});
 // drop: resized, then dropped; the reconnect gets a session of another size and colour.
 peers.length=0;plan=i=>i===0?{w:64,h:48,colour:GREEN}:{w:72,h:40,colour:PINK};
 let ctx=await viewer();
 await shows('first picture',{w:64,h:48,...expect(GREEN,PINK)});
 peers[0].resize(96,64);await answeredMore(peers[0],2,'resized picture');peers[0].drop();
 await until('reconnect',()=>peers[1]?.answered>=3);
 await shows('after the reconnect',{w:72,h:40,...expect(PINK,GREEN)});
 await until('reconnected event',async()=>(await events()).includes('reconnected'));
 await answeredMore(peers[1],20,'drawing after the reconnect');
 await shows('after the dropped session\'s timers',{w:72,h:40,...expect(PINK,GREEN)});
 assert.equal(peers.length,2,'no further connection');assert.ok(peers[1].open,'the new session stays open');
 await ctx.close();
 // replace: a new connection while the old one streams; the old socket lingers.
 peers.length=0;plan=i=>i===0?{w:64,h:48,colour:GREEN,lingerFrames:100}:{w:64,h:48,colour:BLUE};
 ctx=await viewer();
 await page.evaluate(id=>window.itdaHp({id,quality:true,ok:true}),host.id);
 await until('replacement',()=>peers[1]?.answered>=3);
 await until('old link still sending',()=>peers[0].stale>=10);
 await shows('while the old link still sends',{w:64,h:48,...expect(BLUE,GREEN)});
 await until('old link closed',()=>peers[0].closedBy==='client, late');
 await answeredMore(peers[1],20,'drawing after the old link closed');
 await shows('after the old link closed',{w:64,h:48,...expect(BLUE,GREEN)});
 assert.equal(peers.length,2,'no further connection');assert.ok(peers[1].open,'the new session stays open');
 assert.deepEqual((await events()).filter(e=>e==='reconnecting'||e==='error'),[],'no drop reported');
 await ctx.close();
 // turn: portrait/landscape while frames stream, a colour change and a server resize.
 peers.length=0;plan=()=>({w:64,h:48,colour:GREEN});
 ctx=await viewer();
 const p=peers[0];
 for(const [i,[w,h]] of [[640,900],[900,640],[480,800],[900,640]].entries()){
  await page.setViewportSize({width:w,height:h});
  if(i===1)p.colour=BLUE;
  if(i===2)p.resize(80,60);
  await answeredMore(p,3,'drawing after turn '+i);
 }
 await answeredMore(p,20,'drawing after the last turn');
 await shows('after the turns',{w:80,h:60,...expect(BLUE,GREEN)});
 assert.equal(peers.length,1,'turning opens no connection');assert.ok(p.open,'the session stays open');
 await ctx.close();
 assert.deepEqual(errors,[],'page errors');
 console.log(`viewer reconnect pixels (${engine}): drop/reconnect, replacement with a lingering old link, turns: ok`);
}catch(e){console.error(e.message||e);console.error(peers.map(p=>({w:p.w,h:p.h,colour:p.colour,open:p.open,closedBy:p.closedBy,answered:p.answered,stale:p.stale})));process.exitCode=1;}
finally{if(browser)await browser.close();for(const s of sockets)s.destroy();await new Promise(r=>server.close(r));}
