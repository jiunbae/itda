// Copied text and a Mac's own Screen Sharing, with the real bundled noVNC and a synthetic RFB
// server. Screen Sharing takes classic CutText but leaves nothing that pastes, losing what was on
// the Mac's clipboard: the viewer sends it none and says what to turn on. Other servers without
// Extended Clipboard still get the text. No real host.
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {fileURLToPath,pathToFileURL} from 'node:url';
const root=path.resolve(path.dirname(fileURLToPath(import.meta.url)),'..');
const pw=await import(process.env.PLAYWRIGHT?pathToFileURL(process.env.PLAYWRIGHT).href:'playwright');
const MAC='RFB 003.889\n',OTHER='RFB 003.008\n';
const host=id=>({id,label:'Studio',name:'Studio',kind:'vnc',os:'mac',has_pw:true,ssh:/ssh/.test(id),opts:{clipboard:true}});
const peers=new Map(),sockets=new Set();
const ids=['mac-app','mac-ssh','mac-browser','other-app','other-browser'];
const server=http.createServer((req,res)=>{
 const url=new URL(req.url,'http://localhost');
 const json=v=>{res.setHeader('Content-Type','application/json');res.end(JSON.stringify(v));};
 if(url.pathname==='/api/me')return json({local:true});
 if(url.pathname==='/api/hosts')return json([...ids].map(host));
 const name=url.pathname==='/'?'index.html':url.pathname.slice(1),shared=/^(i18n\.js|locales\/[\w.-]+\.js)$/.test(name);
 if(!['index.html','viewer.js','viewer.css','monitors.js','interaction.js','novnc.min.js','manifest.webmanifest'].includes(name)&&!shared){res.writeHead(404);return res.end();}
 res.setHeader('Content-Type',name.endsWith('.js')?'text/javascript':name.endsWith('.css')?'text/css':'text/html');res.end(fs.readFileSync(path.join(root,shared?'web':'web/viewer',name)));
});
server.on('connection',s=>{sockets.add(s);s.on('close',()=>sockets.delete(s));});
const u16=n=>{const b=Buffer.alloc(2);b.writeUInt16BE(n);return b;},u32=n=>{const b=Buffer.alloc(4);b.writeUInt32BE(n);return b;};
function frame(bytes){const h=Buffer.alloc(bytes.length<126?2:4);h[0]=0x82;if(bytes.length<126)h[1]=bytes.length;else{h[1]=126;h.writeUInt16BE(bytes.length,2);}return Buffer.concat([h,bytes]);}
server.on('upgrade',(req,socket)=>{
 const accept=createHash('sha1').update(req.headers['sec-websocket-key']+'258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
 socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: '+accept+'\r\nSec-WebSocket-Protocol: binary\r\n\r\n');
 const id=ids.find(i=>req.url.includes(i));const peer={texts:[],requests:0,version:''};peers.set(id,peer);
 const send=d=>socket.write(frame(d));send(Buffer.from(id.startsWith('mac')?MAC:OTHER));
 let wire=Buffer.alloc(0),input=Buffer.alloc(0),phase=0;
 const consume=()=>{for(;;){
  if(phase===0){if(input.length<12)return;peer.version=input.subarray(0,12).toString();input=input.subarray(12);phase=1;send(Buffer.from([1,1]));}
  else if(phase===1){if(!input.length)return;input=input.subarray(1);phase=2;send(u32(0));}
  else if(phase===2){if(!input.length)return;input=input.subarray(1);phase=3;send(Buffer.concat([u16(16),u16(16),Buffer.from([32,24,0,1,0,255,0,255,0,255,16,8,0,0,0,0]),u32(3),Buffer.from('Mac')]));}
  else{
   if(!input.length)return;const t=input[0];let n=({0:20,3:10,4:8,5:6,150:10,248:9})[t];
   if(t===2){if(input.length<4)return;n=4+input.readUInt16BE(2)*4;}
   if(t===6){if(input.length<8)return;n=8+Math.abs(input.readInt32BE(4));}
   if(!n)throw Error('Unexpected RFB client message '+t);
   if(input.length<n)return;const m=input.subarray(0,n);input=input.subarray(n);
   if(t===6)peer.texts.push(m.subarray(8).toString('latin1'));
   if(t===3&&!peer.requests++)send(Buffer.concat([Buffer.from([0,0]),u16(1),u16(0),u16(0),u16(4),u16(4),u32(0),Buffer.alloc(64,90)]));
  }
 }};
 socket.on('data',chunk=>{wire=Buffer.concat([wire,chunk]);while(wire.length>=2){const op=wire[0]&15;let n=wire[1]&127,at=2;if(n===126){if(wire.length<4)return;n=wire.readUInt16BE(2);at=4;}const start=at+4;if(wire.length<start+n)return;const d=Buffer.from(wire.subarray(start,start+n));for(let i=0;i<n;i++)d[i]^=wire[at+i%4];wire=wire.subarray(start+n);if(op===8)return socket.end();input=Buffer.concat([input,d]);consume();}});
 socket.on('error',()=>{});
});
await new Promise(r=>server.listen(0,'127.0.0.1',r));
const base=`http://127.0.0.1:${server.address().port}/`;
const browser=await pw.chromium.launch({...(process.env.CHROMIUM?{executablePath:process.env.CHROMIUM}:{}),headless:true});
try{
 const errors=[];
 // One connection: the text offered to it, what the server got, and what the viewer said.
 async function connect(id,use){
  const app=!id.endsWith('browser');
  const page=await browser.newPage({locale:'ko-KR'});page.on('pageerror',e=>errors.push(e.message));
  await page.addInitScript(app=>{if(app)window.ipc={postMessage(){}};window.said=[];new MutationObserver(()=>{for(const t of document.querySelectorAll('.toast,#toast')){const s=t.textContent.trim();if(s&&said.at(-1)!==s)said.push(s);}}).observe(document,{subtree:true,childList:true,characterData:true});},app);
  await page.goto(app?base+'?open='+id:base);if(!app)await page.locator(`.host[data-id="${id}"] .open, .host[data-id="${id}"]`).first().click();
  const end=Date.now()+8000;while(!peers.get(id)?.requests){assert(Date.now()<end,'connected');await page.waitForTimeout(20);}
  await use(page);await page.waitForTimeout(6000); // (the viewer waits 1.5 s for Extended Clipboard, longer on a busy computer)
  const said=await page.evaluate(()=>said);await page.close();
  return {...peers.get(id),ssh:said.filter(s=>/SSH/.test(s)).length,hp:said.filter(s=>/고성능/.test(s)).length,sent:said.filter(s=>/보냈습니다/.test(s)).length};
 }
 const paste=page=>page.evaluate(()=>{itdaPaste('copied one');});
 const send=page=>page.locator('[data-t=clip]').click().then(()=>page.evaluate(()=>{document.querySelector('#clipOut').value='from the panel';document.querySelector('[data-a=send]').click();}));
 const [other,mac,bridged,browserMac,browserOther]=await Promise.all([
  connect('other-app',paste),
  connect('mac-app',async page=>{await paste(page);await page.waitForTimeout(3500);await page.evaluate(()=>itdaPaste('copied two'));}),
  connect('mac-ssh',paste),connect('mac-browser',send),connect('other-browser',send)]);
 assert.deepEqual([other.texts,other.ssh],[['copied one'],0],'another server gets the text');
 assert.deepEqual([browserOther.texts,browserOther.sent],[['from the panel'],1],'the panel still sends to another server');
 assert.deepEqual(mac.texts,[],'nothing goes to a Mac that would only lose its clipboard');
 assert.equal(mac.version,OTHER,'the Mac banner still ends in RFB 3.8');
 assert.equal(mac.ssh,1,'says once that SSH is needed');
 assert.deepEqual([bridged.texts,bridged.ssh],[[],0],'over SSH the app carries the text by itself');
 assert.deepEqual([browserMac.texts,browserMac.sent,browserMac.hp],[[],0,1],'a browser says what is needed, not that it sent');
 assert.deepEqual(errors,[]);
 console.log('PASS: a Mac\'s Screen Sharing gets no clipboard text and the viewer says what to turn on; SSH stays quiet; other servers still get it');
}catch(e){console.error(e);process.exitCode=1;}
finally{await browser.close();for(const s of sockets)s.destroy();await new Promise(r=>server.close(r));}
