// A files-only device's first connection, on the real frontend with an in-memory IPC
// fixture (no SSH): a password typed in the editor but not saved goes with the first SFTP
// connection only, and the files settings form keeps a port written with the address
// (and the whole of an unbracketed IPv6 address).
//   PLAYWRIGHT=/path/to/playwright/index.mjs CHROMIUM=/path/to/chrome node scripts/files-only-connect-e2e.mjs
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
import {fileURLToPath,pathToFileURL} from 'node:url';
const root=path.resolve(path.dirname(fileURLToPath(import.meta.url)),'..');
const pw=await import(process.env.PLAYWRIGHT?pathToFileURL(process.env.PLAYWRIGHT).href:'playwright');
const server=http.createServer((req,res)=>{
  const name=new URL(req.url,'http://localhost').pathname;
  const file=path.resolve(root,'.'+(name==='/web/'?'/web/index.html':name));
  if(!file.startsWith(root+path.sep)||!fs.existsSync(file)){res.writeHead(404);return res.end();}
  res.setHeader('Content-Type',name.endsWith('.js')?'text/javascript':name.endsWith('.css')?'text/css':name.endsWith('.svg')?'image/svg+xml':'text/html');res.end(fs.readFileSync(file));
});
await new Promise(r=>server.listen(0,'127.0.0.1',r));
const base=`http://127.0.0.1:${server.address().port}`;
const engine=process.env.ENGINE||'chromium';
const exe=engine==='chromium'?process.env.CHROMIUM:process.env.WEBKIT;
const browser=await pw[engine].launch({headless:true,...(exe?{executablePath:exe}:{})});
const assert=(value,msg)=>{if(!value)throw Error(msg);};
const nas={id:'nas',name:'NAS',host:'nas.local:2222',user:'pi',login_user:'pi',kind:'files',os:'linux',group:'',groups:[],opts:{},hp:{on:false,port:0},ssh:{on:false,user:'',port:0},files:{}};
try{
  const c=await browser.newContext({viewport:{width:1200,height:800},reducedMotion:'reduce',userAgent:'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)'});
  await c.addInitScript(()=>{window.ITDA_LANG='ko';window.ITDA_OS_LANG='ko';});
  await c.addInitScript(()=>{
    window.sent=[];
    // failConnect: the device refuses (as a wrong or missing password would).
    window.ipc={postMessage:raw=>{const m=JSON.parse(raw);sent.push(m);if(m.cmd!=='files'||m.op!=='connect')return;
      const result=window.failConnect?{...m,type:'files_result',ok:false,error:'Permission denied'}
        :{...m,type:'files_result',ok:true,data:{path:'/home/pi',entries:[{name:'Backup.tar',dir:false,size:100,modified:1780000000}],local_path:'/local',local_entries:[],rsync:true}};
      setTimeout(()=>itda.recv(result),10);}};
  });
  const page=async(hosts,fail=false)=>{
    const p=await c.newPage(),errors=[];p.on('pageerror',e=>errors.push(e.message));
    await p.goto(base+'/web/');
    await p.evaluate(([hosts,fail])=>{window.failConnect=fail;itda.recv({type:'state',hosts,settings:{onboarded:true,theme:'light',defaults:{}}});},[hosts,fail]);
    p.errors=errors;return p;
  };
  const connects=p=>p.evaluate(()=>sent.filter(m=>m.cmd==='files'&&m.op==='connect'));

  // 1. Unsaved password: typed in the editor with "save" off, sent with the first connection only.
  {
    const p=await page([]);
    await p.evaluate(h=>openEdit(h),{host:'nas.local:2222',user:'pi',kind:'files',os:'linux'});
    await p.locator('#f-pass').waitFor();
    await p.locator('#f-user').fill('pi');
    await p.locator('#f-pass').fill('one-time');
    await p.locator('#f-save').uncheck();
    await p.locator('[data-key=edit] [data-x="connect"]').click();
    const save=(await p.evaluate(()=>sent.filter(m=>m.cmd==='save_host'))).at(-1);
    assert(save&&save.password==='one-time'&&save.save_password===false&&save.then==='connect',`editor save: ${JSON.stringify(save)}`);
    await p.evaluate(([h,request])=>{itda.recv({type:'hosts',hosts:[h]});itda.recv({type:'saved',id:h.id,request,then:'connect'});},[{...nas,host:save.host.host},save.request]);
    await p.locator('.files-layer [data-index]').filter({hasText:'Backup.tar'}).first().waitFor();
    const first=await connects(p);
    assert(first.length===1&&first[0].id==='nas'&&first[0].password==='one-time'&&first[0].save_password===false,`first connect: ${JSON.stringify(first)}`);
    assert(await p.evaluate(()=>!('nas' in S.pendingPw)),'the unsaved password was kept after its connection');
    // A later connection (a fresh file window) has no password of its own: it asks again.
    const again=await page([nas],true);
    await again.evaluate(()=>ItdaFiles.launch(hostById('nas')));
    await again.locator('.files-prompt .files-dialog-error').filter({hasText:'Permission denied'}).waitFor();
    const later=await connects(again);
    assert(later.length===1&&!('password' in later[0]),`later connect carried a password: ${JSON.stringify(later)}`);
    assert(await again.locator('.files-prompt [name="password"]').inputValue()==='','later form was given a password');
    // Not connecting on its own (no user yet): the form gets the password, unsaved.
    const nouser=await page([{...nas,user:'',login_user:''}]);
    await nouser.evaluate(()=>ItdaFiles.launch(hostById('nas'),false,null,'one-time'));
    await nouser.locator('.files-prompt').waitFor();
    assert((await connects(nouser)).length===0,'connected without a user');
    assert(await nouser.locator('.files-prompt [name="password"]').inputValue()==='one-time','form lost the typed password');
    assert(!(await nouser.locator('.files-prompt [name="save_password"]').isChecked()),'form would save the unsaved password');
    for(const x of [p,again,nouser]){assert(!x.errors.length,`page errors: ${x.errors}`);await x.close();}
  }

  // 2. Port: after a failed first connection the form shows the address's port, and keeps it.
  {
    const p=await page([nas],true);
    await p.evaluate(()=>ItdaFiles.launch(hostById('nas')));
    await p.locator('.files-prompt .files-dialog-error').filter({hasText:'Permission denied'}).waitFor();
    const form=n=>p.locator(`.files-prompt [name="${n}"]`);
    assert(await form('host').inputValue()==='nas.local'&&await form('port').inputValue()==='2222',`form shows ${await form('host').inputValue()}:${await form('port').inputValue()}`);
    await form('password').evaluate(e=>e.closest('details').open=true);
    await form('password').fill('retry');
    await form('save_password').uncheck();
    await p.locator('.files-prompt [data-connect]').click();
    let last=(await connects(p)).at(-1);
    assert(last.options.port===0&&last.options.host===''&&last.password==='retry',`retry kept 22 or the address: ${JSON.stringify(last.options)}`);
    // What that retry stored opens on 2222 again.
    const reopened=await page([{...nas,files:last.options}],true);
    await reopened.evaluate(()=>ItdaFiles.launch(hostById('nas')));
    await reopened.locator('.files-prompt .files-dialog-error').filter({hasText:'Permission denied'}).waitFor();
    assert(await reopened.locator('.files-prompt [name="port"]').inputValue()==='2222','reopened form lost the port');
    // A port the person writes is the files' own, and wins from then on.
    await form('port').evaluate(e=>e.closest('details').open=true);
    await form('port').fill('2200');
    await p.locator('.files-prompt [data-connect]').click();
    last=(await connects(p)).at(-1);
    assert(last.options.port===2200,`explicit port: ${JSON.stringify(last.options)}`);
    const own=await page([{...nas,files:{...last.options}}],true);
    await own.evaluate(()=>ItdaFiles.launch(hostById('nas')));
    await own.locator('.files-prompt .files-dialog-error').filter({hasText:'Permission denied'}).waitFor();
    assert(await own.locator('.files-prompt [name="port"]').inputValue()==='2200','explicit files port lost');
    for(const x of [p,reopened,own]){assert(!x.errors.length,`page errors: ${x.errors}`);await x.close();}
  }

  // 3. Addresses: an unbracketed IPv6 address stays whole; a bracketed one keeps its port; a
  //    screen device's address port (VNC's) is not the SSH one.
  for(const [h,host,port] of [
    [{...nas,host:'2001:db8::1'},'2001:db8::1','22'],
    [{...nas,host:'2001:db8:1::0'},'2001:db8:1::0','22'],
    [{...nas,host:'[2001:db8::1]:2222'},'2001:db8::1','2222'],
    [{...nas,kind:'vnc',host:'pi.local:5901'},'pi.local','22'],
    [{...nas,kind:'vnc',host:'pi.local:5901',ssh:{on:true,user:'',port:2022}},'pi.local','2022'],
  ]){
    const p=await page([h],true);
    await p.evaluate(()=>ItdaFiles.launch(hostById('nas')));
    await p.locator('.files-prompt .files-dialog-error').filter({hasText:'Permission denied'}).waitFor();
    const shown=[await p.locator('.files-prompt [name="host"]').inputValue(),await p.locator('.files-prompt [name="port"]').inputValue()];
    assert(shown[0]===host&&shown[1]===port,`${h.host} (${h.kind}) shows ${shown.join(' : ')}`);
    assert(!p.errors.length,`page errors: ${p.errors}`);await p.close();
  }
  console.log('PASS: unsaved files-only password sent once, address port kept through the files form, IPv6 addresses whole');
}finally{await browser.close();server.close();}
