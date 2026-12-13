// Remote sound across a split stream, a pause and a reconnect, through the real bundled noVNC
// and viewer against a synthetic QEMU Audio server (the same fixture as audio-e2e.mjs).
// audio-e2e.mjs checks one connection's fragmented PCM and the on/off protocol; this checks
// what reaches the speakers over time: a synthetic tone pair (left 440 Hz, right 1000 Hz, then
// 660/1500 Hz after the reconnect) is scheduled by the player, the scheduled buffers are
// rendered offline (OfflineAudioContext, never a device), and the result is compared sample by
// sample with the order the server sent. Checked: every sample once, in order, on its channel;
// a stream that ends and begins again while earlier sound is still queued plays after it, not
// over it; nothing of the old connection plays after the drop; and the reconnected stream plays
// without another click. Then two more connections, A and B: A turning off, resuming or
// dropping after B took the player leaves B's sound alone, and the player keeps no ended
// connection. The fake AudioContext models a browser that unlocks each context with
// a click or key and lets it resume later (WebKit); AUDIO_POLICY=sticky models Chromium's
// sticky activation instead. Time is the fake's currentTime, set by the test.
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {fileURLToPath,pathToFileURL} from 'node:url';
const root=path.resolve(path.dirname(fileURLToPath(import.meta.url)),'..');
const POLICY=process.env.AUDIO_POLICY==='sticky'?'sticky':'webkit';

const pw=await import(process.env.PLAYWRIGHT?pathToFileURL(process.env.PLAYWRIGHT).href:'playwright');
const host={id:'audio-fixture',label:'Sound',name:'Sound',kind:'vnc',os:'windows',opts:{clipboard:true}};
const peers=[],sockets=new Set();
// Set: the next connection's ServerInit waits for peer.release() (a login still going on).
let holdNext=false,modeDrive=false;
const server=http.createServer((req,res)=>{
 const url=new URL(req.url,'http://localhost');
 const json=v=>{res.setHeader('Content-Type','application/json');res.end(JSON.stringify(v));};
 if(url.pathname==='/api/me')return json({local:true});
 if(url.pathname==='/api/hosts')return json([host]);
 if(url.pathname.startsWith('/api/mode/'))return json(modeDrive?{drive:true}:null);
 const name=url.pathname==='/'?'index.html':url.pathname.slice(1);
 if(!['index.html','viewer.js','viewer.css','monitors.js','interaction.js','novnc.min.js','manifest.webmanifest'].includes(name)&&!/^(i18n\.js|locales\/[\w.-]+\.js)$/.test(name)){res.writeHead(404);return res.end();}
 res.setHeader('Content-Type',name.endsWith('.js')?'text/javascript':name.endsWith('.css')?'text/css':'text/html');res.end(fs.readFileSync(path.join(root,/^(i18n\.js|locales\/[\w.-]+\.js)$/.test(name)?'web':'web/viewer',name)));
});
server.on('connection',s=>{sockets.add(s);s.on('close',()=>sockets.delete(s));});
function frame(bytes){let h;if(bytes.length<126)h=Buffer.from([0x82,bytes.length]);else if(bytes.length<65536){h=Buffer.alloc(4);h[0]=0x82;h[1]=126;h.writeUInt16BE(bytes.length,2);}else{h=Buffer.alloc(10);h[0]=0x82;h[1]=127;h.writeBigUInt64BE(BigInt(bytes.length),2);}return Buffer.concat([h,bytes]);}
const u16=n=>{const b=Buffer.alloc(2);b.writeUInt16BE(n);return b;};
const u32=n=>{const b=Buffer.alloc(4);b.writeUInt32BE(n>>>0);return b;};
const rect=(x,y,w,h,e,d=Buffer.alloc(0))=>Buffer.concat([u16(x),u16(y),u16(w),u16(h),u32(e),d]);
const update=rects=>Buffer.concat([Buffer.from([0,0]),u16(rects.length),...rects]);
const solid=(w,h,g)=>{const d=Buffer.alloc(w*h*4);for(let i=0;i<d.length;i+=4)d[i+1]=g;return d;};
const pcm=(frames,l,r)=>{const b=Buffer.alloc(frames*4);for(let i=0;i<frames;i++){b.writeInt16LE(l,i*4);b.writeInt16LE(r,i*4+2);}return b;};
const audioData=d=>Buffer.concat([Buffer.from([255,1,0,2]),u32(d.length),d]);
server.on('upgrade',(req,socket)=>{
 const accept=createHash('sha1').update(req.headers['sec-websocket-key']+'258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
 socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: '+accept+'\r\nSec-WebSocket-Protocol: binary\r\n\r\n');
 const hold=holdNext;holdNext=false;
 const peer={hold,url:req.url,encodings:[],qemu:[],requests:0,confirmed:false,send:d=>socket.write(frame(d)),drop:()=>socket.destroy()};peers.push(peer);
 peer.send(Buffer.from('RFB 003.008\n'));
 let wire=Buffer.alloc(0),input=Buffer.alloc(0),phase=0;
 const consume=()=>{for(;;){
  if(phase===0){if(input.length<12)return;input=input.subarray(12);phase=1;peer.send(Buffer.from([1,1]));}
  else if(phase===1){if(input.length<1)return;input=input.subarray(1);phase=2;peer.send(u32(0));}
  else if(phase===2){if(input.length<1)return;input=input.subarray(1);phase=3;const name=Buffer.from('Sound fixture');const init=()=>peer.send(Buffer.concat([u16(64),u16(48),Buffer.from([32,24,0,1,0,255,0,255,0,255,16,8,0,0,0,0]),u32(name.length),name]));if(peer.hold)peer.release=init;else init();}
  else{
   if(!input.length)return;const t=input[0];let n=({0:20,3:10,4:8,5:6,150:10,248:9})[t];
   if(t===2){if(input.length<4)return;n=4+input.readUInt16BE(2)*4;}
   if(t===6){if(input.length<8)return;n=8+Math.abs(input.readInt32BE(4));}
   if(t===255){if(input.length<4)return;n=input[1]===1&&input.readUInt16BE(2)===2?10:4;}
   if(!n)throw Error('Unexpected RFB client message '+t);
   if(input.length<n)return;const m=input.subarray(0,n);input=input.subarray(n);
   if(t===2){const e=[];for(let i=4;i<n;i+=4)e.push(m.readInt32BE(i));peer.encodings.push(e);
    // Like Itda's server: confirm -259 in the next update.
    // (A Remote Desktop opened without sound has none to confirm.)
    if(e.includes(-259)&&!peer.confirmed&&!peer.url.includes('audio=0')){peer.confirmed=true;peer.send(update([rect(0,0,0,0,-259)]));}}
   if(t===3&&!peer.requests++)peer.send(update([rect(0,0,64,48,0,solid(64,48,40))]));
   if(t===255)peer.qemu.push([...m]);
  }
 }};
 socket.on('data',chunk=>{wire=Buffer.concat([wire,chunk]);while(wire.length>=2){const op=wire[0]&15;let n=wire[1]&127,at=2;if(n===126){if(wire.length<4)return;n=wire.readUInt16BE(2);at=4;}else if(n===127){if(wire.length<10)return;n=Number(wire.readBigUInt64BE(2));at=10;}const masked=!!(wire[1]&128),start=at+(masked?4:0);if(wire.length<start+n)return;const d=Buffer.from(wire.subarray(start,start+n));if(masked)for(let i=0;i<n;i++)d[i]^=wire[at+i%4];wire=wire.subarray(start+n);if(op===8)return socket.end();input=Buffer.concat([input,d]);consume();}});
 socket.on('error',()=>{});
});
await new Promise(r=>server.listen(0,'127.0.0.1',r));
const port=server.address().port;
const until=async(what,ok,ms=3000)=>{const end=Date.now()+ms;while(!ok()){if(Date.now()>end)throw Error('timed out: '+what);await new Promise(r=>setTimeout(r,10));}};
const RATE=48000,LEAD=0.08,CHUNK=960; // 20 ms chunks, as a server sends them
const sleep=ms=>new Promise(r=>setTimeout(r,ms));
// A tone pair from absolute frame `start` (phase continues across chunks), S16LE interleaved.
const sent=[];
function tone(tag,fl,fr,start,frames){const b=Buffer.alloc(frames*4),l=[],r=[];for(let i=0;i<frames;i++){const t=(start+i)/RATE,a=Math.round(16383*Math.sin(2*Math.PI*fl*t)),c=Math.round(16383*Math.sin(2*Math.PI*fr*t));b.writeInt16LE(a,i*4);b.writeInt16LE(c,i*4+2);l.push(a/32768);r.push(c/32768);}sent.push({tag,l,r});return audioData(b);}
const BEGIN=Buffer.from([255,1,0,1]),END=Buffer.from([255,1,0,0]);
// The bytes in WebSocket messages of 1, 2, 3, 5, 7, 11, 13, 64 and 333 bytes: headers and
// samples split anywhere, each message its own task in the page.
const SIZES=[1,2,3,5,7,11,13,64,333];let pieces=0;
async function split(peer,buf){for(let at=0,k=0;at<buf.length;k++){const n=SIZES[k%SIZES.length];peer.send(buf.subarray(at,at+n));at+=n;pieces++;if(k%8===7)await sleep(0);}}
let browser;
try{
 browser=await pw.chromium.launch({...(process.env.CHROMIUM?{executablePath:process.env.CHROMIUM}:{}),headless:true});
 const context=await browser.newContext({locale:'ko-KR',viewport:{width:900,height:640}});
 await context.addInitScript(policy=>{
  window.ipc={postMessage:m=>(window.ipcEvents||=[]).push(JSON.parse(m))};
  window.audioNow=1;window.played=[];window.audioContexts=[];
  window.AudioContext=class{
   constructor(){this.id=audioContexts.length;audioContexts.push(this);this.state='suspended';this.unlocked=false;this.destination={};this.closedAt=null;this.suspends=[];}
   get currentTime(){return window.audioNow;}
   resume(){const ua=navigator.userActivation;if(this.state==='closed')return Promise.reject(Error('closed'));if(this.unlocked||(policy==='sticky'?ua.hasBeenActive:ua.isActive)){this.state='running';this.unlocked=true;if(this.suspends.at(-1)?.to==null&&this.suspends.length)this.suspends.at(-1).to=window.audioNow;}return Promise.resolve();}
   suspend(){if(this.state==='running'){this.state='suspended';this.suspends.push({from:window.audioNow,to:null});}return Promise.resolve();}
   close(){this.state='closed';this.closedAt=window.audioNow;return Promise.resolve();}
   createBuffer(ch,frames,rate){const d=[new Float32Array(frames),new Float32Array(frames)];return{frames,rate,getChannelData:i=>d[i],d};}
   createBufferSource(){const ctx=this,s={connect(){},start(at){s.rec={ctx:ctx.id,at,frames:s.buffer.frames,l:Array.from(s.buffer.d[0]),r:Array.from(s.buffer.d[1]),stop:null};played.push(s.rec);},stop(){if(s.rec&&s.rec.stop==null)s.rec.stop=window.audioNow;}};return s;}};
 },POLICY);
 const page=await context.newPage();const errors=[];page.on('pageerror',e=>errors.push(e.message));
 // In-page reads and writes through CDP: Playwright's evaluate runs as a user gesture, which
 // would unlock the sound by itself. Only the toolbar click below is one.
 const cdp=await context.newCDPSession(page);
 const js=async expr=>{const r=await cdp.send('Runtime.evaluate',{expression:expr,returnByValue:true,awaitPromise:true,userGesture:false});if(r.exceptionDetails)throw Error(r.exceptionDetails.text);return r.result.value;};
 const wait=async(what,expr,ms=5000)=>{const end=Date.now()+ms;while(!await js(expr)){if(Date.now()>end)throw Error('timed out: '+what);await sleep(10);}};
 const now=t=>js(`window.audioNow=${t}`);
 await page.goto(`http://127.0.0.1:${port}/?open=audio-fixture`);
 await until('connected',()=>peers.length===1&&peers[0].requests>0);
 await page.waitForSelector('[data-t="audio"]');
 await page.click('[data-t="audio"]'); // the click that unlocks the sound
 const p=peers[0];
 await until('format and enable',()=>p.qemu.length>=2);

 // 1. A split stream: begin + 10 chunks, every message small, a screen update in the middle.
 await now(1.0);
 let frame0=0;const stream1=[BEGIN];
 for(let k=0;k<10;k++){stream1.push(tone('A',440,1000,frame0,CHUNK));frame0+=CHUNK;if(k===4)stream1.push(update([rect(0,0,64,48,0,solid(64,48,220))]));}
 await split(p,Buffer.concat(stream1));
 await wait('stream 1','window.played.length===10');
 await wait('screen update after the sound',"document.querySelector('#screen canvas')?.getContext('2d').getImageData(5,5,1,1).data[1]>200");
 // 2. A pause: the server ends the stream after silence; it begins again once that has played.
 await now(1.5);
 const stream2=[END,BEGIN];for(let k=0;k<5;k++){stream2.push(tone('A',440,1000,frame0,CHUNK));frame0+=CHUNK;}
 await split(p,Buffer.concat(stream2));
 await wait('scheduled 15','window.played.length===15');
 // 3. End and begin again while that is still queued (a link that held the end back and
 // delivered it with the next stream): the new sound must follow, not overlap.
 const stream3=[END,BEGIN];for(let k=0;k<5;k++){stream3.push(tone('A',440,1000,frame0,CHUNK));frame0+=CHUNK;}
 await split(p,Buffer.concat(stream3));
 await wait('scheduled 20','window.played.length===20');
 // 4. Queued sound, then the link drops: nothing of it plays after the drop, and the viewer's
 // own reconnect (no click) plays the new stream.
 await now(2.0);
 const stream4=[BEGIN];for(let k=0;k<5;k++){stream4.push(tone('A',440,1000,frame0,CHUNK));frame0+=CHUNK;}
 await split(p,Buffer.concat(stream4));
 await wait('scheduled 25','window.played.length===25');
 // (Long after the click: Chromium's transient activation lasts about 5 s.)
 await wait('activation over','!navigator.userActivation.isActive',15000);
 const DROP=2.1;await now(DROP);
 p.drop();
 await until('reconnected',()=>peers.length===2&&peers[1].requests>0,15000);
 const q=peers[1];
 assert(q.encodings[0].includes(-259),'sound asked for again after the reconnect');
 await until('enable after reconnect',()=>q.qemu.length>=2);
 await now(3.0);
 let frame1=0;const stream5=[BEGIN];for(let k=0;k<5;k++){stream5.push(tone('B',660,1500,frame1,CHUNK));frame1+=CHUNK;}
 await split(q,Buffer.concat(stream5));
 await wait('stream 5','window.played.length===30');
 // 5. Two more connections in this page, A then B, each turning sound on (B last, so B's).
 // A's late turn-off, resume, waiting and drop must leave B's sound alone, and once B ends
 // the page's player holds none of them.
 await now(3.5);
 const url=`ws://127.0.0.1:${port}/ws/audio-fixture?attempt=`;
 await js(`(()=>{const mk=n=>{const d=document.createElement('div');d.style.cssText='position:fixed;left:-999px;width:64px;height:48px';document.body.append(d);const r=new window.RFB(d,new WebSocket('${url}'+n,['binary']),{shared:true});r.itdaAudio(true);return r;};window.connA=mk('a');})()`);
 await until('A connected',()=>peers.length===3&&peers[2].qemu.length>=2,5000).catch(async e=>{console.error(JSON.stringify(peers.map(p=>({url:p.url,req:p.requests,enc:p.encodings.length,q:p.qemu.length}))),await js('typeof window.RFB+" "+(window.connA&&window.connA._rfbConnectionState)'));throw e;});
 await js(`window.connB=(()=>{const d=document.createElement('div');d.style.cssText='position:fixed;left:-999px;width:64px;height:48px';document.body.append(d);const r=new window.RFB(d,new WebSocket('${url}b',['binary']),{shared:true});r.itdaAudio(true);window.pagePlayer=r._itdaPlayer;return r;})(),0`);
 await until('B connected',()=>peers.length===4&&peers[3].qemu.length>=2);
 // With the context held (as a browser does in a hidden page): only B says it waits for a
 // click, and only B's resume starts it again.
 const owners=await js(`(()=>{pagePlayer.ctx.suspend();const a=connA.itdaAudioWaiting(),b=connB.itdaAudioWaiting();connA.itdaAudioResume();const afterA=pagePlayer.ctx.state;connB.itdaAudioResume();return JSON.stringify({a,b,afterA,afterB:pagePlayer.ctx.state});})()`);
 const lateWaiting=JSON.parse(owners).a;
 await js('connA.itdaAudio(false)');
 let frame2=0;const stream6=[BEGIN];for(let k=0;k<3;k++){stream6.push(tone('C',770,1250,frame2,CHUNK));frame2+=CHUNK;}
 await split(peers[3],Buffer.concat(stream6));
 await sleep(200);
 await now(3.6);
 peers[2].drop();
 await wait('A dropped',"connA._rfbConnectionState==='disconnected'");
 const stream7=[];for(let k=0;k<2;k++){stream7.push(tone('C',770,1250,frame2,CHUNK));frame2+=CHUNK;}
 await split(peers[3],Buffer.concat(stream7));
 await sleep(200);
 await now(3.7);
 await js('connB.disconnect(),0');
 await wait('B ended',"connB._rfbConnectionState==='disconnected'");
 const late=await js('({owner:window.pagePlayer?.owner===undefined?"none":window.pagePlayer?.owner===null?"none":window.pagePlayer.owner===connA?"A":window.pagePlayer.owner===connB?"B":"other",bState:window.pagePlayer?.ctx.state})');
 console.log(`after B ended: player owner=${late.owner} context=${late.bState}`);
 await sleep(300);
 assert.equal(await js('navigator.userActivation.isActive'),false,'no click or key since long before the drop');
 const state=JSON.parse(await js('JSON.stringify({played:window.played,contexts:window.audioContexts.map(c=>({state:c.state,closedAt:c.closedAt,suspends:c.suspends}))})'));
 console.log(`policy=${POLICY} messages=${pieces} contexts=${JSON.stringify(state.contexts)} scheduled=${state.played.length}`);

 // Each scheduled buffer is the next sent chunk, sample for sample.
 let maxErr=0;
 state.played.forEach((x,i)=>{const s=sent[i];assert(s,'a buffer nobody sent');assert.equal(x.frames,CHUNK);for(let j=0;j<CHUNK;j++)maxErr=Math.max(maxErr,Math.abs(x.l[j]-s.l[j]),Math.abs(x.r[j]-s.r[j]));});
 console.log(`decoded buffers vs sent: ${state.played.length}/${sent.length} chunks, max |err| ${maxErr}`);
 assert.equal(maxErr,0,'decoded samples');

 // When each buffer is heard: from its start to its end, its stop, or its context's close.
 const T0=1.0,T1=3.8,N=Math.round((T1-T0)*RATE);
 const heard=state.played.map(x=>{const c=state.contexts[x.ctx];let end=x.at+x.frames/RATE;if(x.stop!=null)end=Math.min(end,Math.max(x.stop,x.at));if(c.closedAt!=null)end=Math.min(end,Math.max(c.closedAt,x.at));return{...x,end};});
 // Offline render of exactly that, in the browser's own Web Audio engine.
 const out=await page.evaluate(async({heard,T0,N,RATE})=>{
  const oc=new OfflineAudioContext(2,N,RATE);
  for(const h of heard){if(h.end<=h.at)continue;const b=oc.createBuffer(2,h.frames,RATE);b.getChannelData(0).set(h.l);b.getChannelData(1).set(h.r);const s=oc.createBufferSource();s.buffer=b;s.connect(oc.destination);s.start(h.at-T0);s.stop(h.end-T0);}
  const r=await oc.startRendering();return[Array.from(r.getChannelData(0)),Array.from(r.getChannelData(1))];
 },{heard,T0,N,RATE});
 // What should be heard: stream 1 from 1.08; stream 2 from 1.58; stream 3 right after it (1.68);
 // stream 4 from 2.08 until the drop; stream 5 from 3.08 (0.08 after the reconnect's first chunk).
 const want=[new Float32Array(N),new Float32Array(N)];
 const place=(i,at,until=Infinity)=>{const s=sent[i];const o=Math.round((at-T0)*RATE);for(let j=0;j<CHUNK&&(at+j/RATE)<until-1e-9;j++){want[0][o+j]=s.l[j];want[1][o+j]=s.r[j];}};
 for(let i=0;i<10;i++)place(i,1.08+i*CHUNK/RATE);
 for(let i=0;i<10;i++)place(10+i,1.58+i*CHUNK/RATE);
 for(let i=0;i<5;i++)place(20+i,2.08+i*CHUNK/RATE,DROP);
 for(let i=0;i<5;i++)place(25+i,3.08+i*CHUNK/RATE);
 for(let i=0;i<5;i++)place(30+i,3.58+i*CHUNK/RATE); // B's stream, unbroken by A
 const seg=(a,b)=>[Math.round((a-T0)*RATE),Math.round((b-T0)*RATE)];
 const err=([a,b])=>{let m=0;for(let ch=0;ch<2;ch++)for(let i=a;i<b;i++)m=Math.max(m,Math.abs(out[ch][i]-want[ch][i]));return m;};
 const energy=(ch,[a,b])=>{let e=0;for(let i=a;i<b;i++)e+=out[ch][i]**2;return e;};
 // Goertzel: the strongest of the four tones in a window of one channel.
 const goertzel=(x,f,[a,b])=>{const w=2*Math.PI*f/RATE,c=2*Math.cos(w);let s1=0,s2=0;for(let i=a;i<b;i++){const s=x[i]+c*s1-s2;s2=s1;s1=s;}return s1*s1+s2*s2-c*s1*s2;};
 const strongest=(ch,win)=>[440,1000,660,1500,770,1250].map(f=>[f,goertzel(out[ch],f,win)]).sort((a,b)=>b[1]-a[1])[0][0];
 const rows=[
  ['split stream',seg(1.08,1.28),[440,1000]],
  ['after a pause',seg(1.58,1.68),[440,1000]],
  ['end/begin while queued',seg(1.58,1.78),[440,1000]],
  ['queued before the drop',seg(2.08,DROP),[440,1000]],
  ['after the drop, before the new stream',seg(DROP,3.08),null],
  ['after the reconnect',seg(3.08,3.18),[660,1500]],
  ['B after A turned off and dropped late',seg(3.58,3.68),[770,1250]],
 ];
 let failed=[];
 for(const [name,win,f] of rows){
  const e=err(win),lf=f&&strongest(0,win),rf=f&&strongest(1,win),el=energy(0,win),er=energy(1,win);
  const ok=e<1e-6&&(f?lf===f[0]&&rf===f[1]&&el>0&&er>0:el===0&&er===0);
  console.log(`${ok?'ok  ':'FAIL'} ${name.padEnd(38)} samples ${String(win[1]-win[0]).padStart(5)}  max |render-sent| ${e.toExponential(2)}  L ${lf??'-'} Hz  R ${rf??'-'} Hz  energy L ${el.toFixed(2)} R ${er.toFixed(2)}`);
  if(!ok)failed.push(name);
 }
 console.log(`whole render ${N} samples × 2: max |render-sent| ${err([0,N]).toExponential(2)}`);
 console.log(`held context: waiting A ${JSON.parse(owners).a} B ${JSON.parse(owners).b}; after A's resume ${JSON.parse(owners).afterA}, after B's ${JSON.parse(owners).afterB}`);
 if(owners!==JSON.stringify({a:false,b:true,afterA:'suspended',afterB:'running'}))failed.push('waiting/resume follow the owner');
 if(late.owner!=='none')failed.push(`the page's player still holds connection ${late.owner}`);
 assert.deepEqual(failed,[],'every segment as sent');
 assert.deepEqual(errors,[]);
 console.log(`PASS: split, paused and reconnected sound plays every sample once, in order, on its channel (${POLICY})`);
}catch(e){console.error(e.message||e);process.exitCode=1;}
finally{if(browser)await browser.close();for(const s of sockets)s.destroy();await new Promise(r=>server.close(r));}
