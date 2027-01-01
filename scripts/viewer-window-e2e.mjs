// Using a connection window with a mouse, a keyboard or a finger.
// Typing still reaches the remote computer after a toolbar or panel button, the panel's "Hold" keys go
// with the next typed key, and a press on the screen closes the panel.
// At actual size the window shows part of a larger remote screen: a mouse at an edge moves it and a
// mouse drag still reaches the remote computer; a finger drags it. Also right after connecting with
// "Start at actual size". The real bundled noVNC against a synthetic RFB server; no real host.
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {fileURLToPath,pathToFileURL} from 'node:url';
const root=path.resolve(path.dirname(fileURLToPath(import.meta.url)),'..');
const pw=await import(process.env.PLAYWRIGHT?pathToFileURL(process.env.PLAYWRIGHT).href:'playwright');
const host={id:'pan-fixture',label:'Wide',name:'Wide',kind:'vnc',os:'windows',opts:{clipboard:true}};
const W=1600,H=1000;
const peers=[],sockets=new Set();
const server=http.createServer((req,res)=>{
 const url=new URL(req.url,'http://localhost');
 const json=v=>{res.setHeader('Content-Type','application/json');res.end(JSON.stringify(v));};
 if(url.pathname==='/api/me')return json({local:true});
 if(url.pathname==='/api/hosts')return json([host]);
 const name=url.pathname==='/'?'index.html':url.pathname.slice(1);
 if(!['index.html','viewer.js','viewer.css','monitors.js','interaction.js','novnc.min.js','manifest.webmanifest'].includes(name)&&!/^(i18n\.js|locales\/[\w.-]+\.js)$/.test(name)){res.writeHead(404);return res.end();}
 res.setHeader('Content-Type',name.endsWith('.js')?'text/javascript':name.endsWith('.css')?'text/css':'text/html');res.end(fs.readFileSync(path.join(root,/^(i18n\.js|locales\/[\w.-]+\.js)$/.test(name)?'web':'web/viewer',name))+(name==='viewer.js'?'\nwindow.testRfb=()=>S.rfb;':''));
});
server.on('connection',s=>{sockets.add(s);s.on('close',()=>sockets.delete(s));});
function frame(bytes){let h;if(bytes.length<126)h=Buffer.from([0x82,bytes.length]);else if(bytes.length<65536){h=Buffer.alloc(4);h[0]=0x82;h[1]=126;h.writeUInt16BE(bytes.length,2);}else{h=Buffer.alloc(10);h[0]=0x82;h[1]=127;h.writeBigUInt64BE(BigInt(bytes.length),2);}return Buffer.concat([h,bytes]);}
const u16=n=>{const b=Buffer.alloc(2);b.writeUInt16BE(n);return b;};
const u32=n=>{const b=Buffer.alloc(4);b.writeUInt32BE(n>>>0);return b;};
const rect=(x,y,w,h,e,d=Buffer.alloc(0))=>Buffer.concat([u16(x),u16(y),u16(w),u16(h),u32(e),d]);
const update=rects=>Buffer.concat([Buffer.from([0,0]),u16(rects.length),...rects]);
const solid=(w,h,g)=>{const d=Buffer.alloc(w*h*4);for(let i=0;i<d.length;i+=4)d[i+1]=g;return d;};
server.on('upgrade',(req,socket)=>{
 const accept=createHash('sha1').update(req.headers['sec-websocket-key']+'258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
 socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: '+accept+'\r\nSec-WebSocket-Protocol: binary\r\n\r\n');
 const peer={encodings:[],keys:[],pointer:[],relative:[],requests:0,send:d=>socket.write(frame(d)),drop:()=>socket.destroy()};peers.push(peer);
 peer.send(Buffer.from('RFB 003.008\n'));
 let wire=Buffer.alloc(0),input=Buffer.alloc(0),phase=0;
 const consume=()=>{for(;;){
  if(phase===0){if(input.length<12)return;input=input.subarray(12);phase=1;peer.send(Buffer.from([1,1]));}
  else if(phase===1){if(input.length<1)return;input=input.subarray(1);phase=2;peer.send(u32(0));}
  else if(phase===2){if(input.length<1)return;input=input.subarray(1);phase=3;const name=Buffer.from('Pan fixture');peer.send(Buffer.concat([u16(W),u16(H),Buffer.from([32,24,0,1,0,255,0,255,0,255,16,8,0,0,0,0]),u32(name.length),name]));}
  else{
   if(!input.length)return;const t=input[0];let n=({0:20,3:10,4:8,5:6,150:10,248:9,0xea:6})[t];
   if(t===2){if(input.length<4)return;n=4+input.readUInt16BE(2)*4;}
   if(t===6){if(input.length<8)return;n=8+Math.abs(input.readInt32BE(4));}
   if(!n)throw Error('Unexpected RFB client message '+t);
   if(input.length<n)return;const m=input.subarray(0,n);input=input.subarray(n);
   if(t===2){const e=[];for(let i=4;i<n;i+=4)e.push(m.readInt32BE(i));peer.encodings.push(e);}
   if(t===3&&!peer.requests++)peer.send(update([rect(0,0,W,H,0,solid(W,H,40))]));
   if(t===4)peer.keys.push([m[1],m.readUInt32BE(4)]);
   if(t===5)peer.pointer.push([m[1],m.readUInt16BE(2),m.readUInt16BE(4)]);
   if(t===0xea)peer.relative.push([m[1],m.readInt16BE(2),m.readInt16BE(4)]);
  }
 }};
 socket.on('data',chunk=>{wire=Buffer.concat([wire,chunk]);while(wire.length>=2){const op=wire[0]&15;let n=wire[1]&127,at=2;if(n===126){if(wire.length<4)return;n=wire.readUInt16BE(2);at=4;}else if(n===127){if(wire.length<10)return;n=Number(wire.readBigUInt64BE(2));at=10;}const masked=!!(wire[1]&128),start=at+(masked?4:0);if(wire.length<start+n)return;const d=Buffer.from(wire.subarray(start,start+n));if(masked)for(let i=0;i<n;i++)d[i]^=wire[at+i%4];wire=wire.subarray(start+n);if(op===8)return socket.end();input=Buffer.concat([input,d]);consume();}});
 socket.on('error',()=>{});
});
await new Promise(r=>server.listen(0,'127.0.0.1',r));
const port=server.address().port;
const until=async(what,ok,ms=3000)=>{const end=Date.now()+ms;while(!ok()){if(Date.now()>end)throw Error('timed out: '+what);await new Promise(r=>setTimeout(r,10));}};
const at=page=>page.evaluate(()=>({...window.testRfb()._display._viewportLoc}));
// Until the view has stopped moving.
const settle=async page=>{let was='';for(let i=0;i<40;i++){await page.waitForTimeout(250);const now=JSON.stringify(await at(page));if(now===was)return;was=now;}};
let browser;
try{
 browser=await pw.chromium.launch({...(process.env.CHROMIUM?{executablePath:process.env.CHROMIUM}:{}),headless:true});
 const errors=[];
 const connect=async(options,opts)=>{
  host.opts=opts;const count=peers.length;
  const context=await browser.newContext(options);
  // The app's own window: ?open= connects at once.
  await context.addInitScript(()=>{window.ipc={postMessage(){}};});
  const page=await context.newPage();page.on('pageerror',e=>errors.push(e.message));
  await page.goto(`http://127.0.0.1:${port}/?open=pan-fixture`);
  await until('connected',()=>peers.length===count+1&&peers.at(-1).requests>0);
  await page.waitForFunction(()=>window.testRfb?.()?._fbWidth===1600&&document.querySelector('#screen canvas')?.width>0);
  return page;
 };
 for(const start of [true,false]){
  const page=await connect({viewport:{width:900,height:640}},{actual:start});const p=peers.at(-1);
  if(!start)await page.locator('[data-t="scale"]').evaluate(el=>el.click());
  await page.mouse.move(450,320);await page.waitForTimeout(200);
  assert.deepEqual([(await at(page)).x,(await at(page)).y],[0,0],'moved without reason');
  // A drag in the middle is the remote computer's.
  await page.mouse.down();await page.mouse.move(600,400,{steps:4});await page.mouse.up();
  await until('the drag reached the remote computer',()=>p.pointer.some(m=>m[0]===1&&m[1]>550));
  assert.equal((await at(page)).x,0,'a mouse drag moved the view');
  await page.mouse.move(895,320);await page.waitForTimeout(100);await page.mouse.move(450,320);await page.waitForTimeout(300);
  assert.equal((await at(page)).x,0,'passing an edge moved the view');
  await page.mouse.move(895,320);await page.waitForTimeout(400);await settle(page);
  const right=await at(page);assert.equal(right.x+right.w,1600,'the right edge did not come into view');
  await page.mouse.move(450,636);await page.waitForTimeout(400);await settle(page);
  const bottom=await at(page);assert.equal(bottom.y+bottom.h,1000,'the bottom did not come into view');
  await page.mouse.move(450,320);await page.waitForTimeout(100);const rest=await at(page);await page.waitForTimeout(300);
  assert.deepEqual(await at(page),rest,'kept moving after the mouse left the edge');
  // Clicks land on what is shown.
  p.pointer.length=0;await page.mouse.click(450,320);await until('click',()=>p.pointer.some(m=>m[0]===1));
  const c=p.pointer.find(m=>m[0]===1);assert(c[1]>1000&&c[2]>600,`the click landed at ${c}`);
  await page.context().close();
 }
 {
  const page=await connect({viewport:{width:900,height:640}},{});const p=peers.at(-1);
  const sheet=page.locator('#sheet'),down=()=>p.keys.filter(k=>k[0]).map(k=>k[1]);
  await page.mouse.move(450,5);await page.waitForTimeout(400);
  await page.locator('[data-t="keys"]').click();
  await page.keyboard.press('h');await until('a key typed after a toolbar button',()=>down().includes(0x68));
  await sheet.locator('[data-combo]').first().click();
  await page.keyboard.press('i');await until('a key typed after a panel button',()=>down().includes(0x69));
  await sheet.locator('[data-mod="ctrl"]').click();p.keys.length=0;
  await page.keyboard.press('a');await until('Ctrl let go',()=>p.keys.some(k=>!k[0]&&k[1]===0xffe3));
  assert.deepEqual(p.keys,[[1,0xffe3],[1,0x61],[0,0x61],[0,0xffe3]],'Hold Ctrl, then A');
  assert.equal(await sheet.locator('.mods .on').count(),0,'Ctrl still shown as held');
  p.keys.length=0;await page.keyboard.press('b');await until('b',()=>p.keys.length===2);
  assert(!p.keys.some(k=>k[1]===0xffe3),'Ctrl went with a second key');
  // With a real ⌘ held too, a Mac never tells that the letter was let go; and view only cuts a hold short.
  const mod=sheet.locator('[data-mod="shift"]'),shift=down=>p.keys.some(k=>k[0]===+down&&k[1]===0xffe1);
  await mod.click();p.keys.length=0;
  await page.evaluate(()=>document.querySelector('#screen canvas').dispatchEvent(new KeyboardEvent('keydown',{key:'z',code:'KeyZ',metaKey:true,bubbles:true})));
  await until('Shift down and up again with the Meta key',()=>shift(true)&&shift(false));
  await mod.click();p.keys.length=0;await page.keyboard.down('c');await until('Shift down',()=>shift(true));
  await page.locator('[data-t="viewonly"]').evaluate(el=>el.click());await until('Shift let go before view only',()=>shift(false));
  await page.keyboard.up('c');await page.locator('[data-t="viewonly"]').evaluate(el=>el.click());
  p.pointer.length=0;await page.mouse.click(60,600);
  await until('the press that closes the panel',()=>p.pointer.some(m=>m[0]===1));
  assert.equal(await sheet.isVisible(),false,'the panel stays over the screen');
  // This server has no sound: the button doesn't stay on.
  const sound=page.locator('[data-t="audio"]');await sound.evaluate(el=>el.click());
  assert.equal(await sound.getAttribute('aria-pressed'),'true');
  await page.waitForFunction(()=>document.querySelector('[data-t="audio"]').getAttribute('aria-pressed')==='false',null,{timeout:8000});
  await page.context().close();
 }
 const phone=await connect({viewport:{width:390,height:800},hasTouch:true,isMobile:true},{actual:true});
 const cdp=await phone.context().newCDPSession(phone);
 const touch=(type,x,y)=>cdp.send('Input.dispatchTouchEvent',{type,touchPoints:type==='touchEnd'?[]:[{x,y}]});
 await touch('touchStart',300,500);for(let x=280;x>=100;x-=20)await touch('touchMove',x,500);await touch('touchEnd');
 const moved=await at(phone);assert(moved.x>100,`a finger did not move the view: ${JSON.stringify(moved)}`);
 assert.deepEqual(errors,[]);
 console.log('PASS: typing, held keys, the panel and a missing sound; at actual size a mouse at an edge and a finger move the view, and mouse drags stay the remote computer\'s');
}catch(e){console.error(e);process.exitCode=1;}
finally{if(browser)await browser.close();for(const s of sockets)s.destroy();await new Promise(r=>server.close(r));}
