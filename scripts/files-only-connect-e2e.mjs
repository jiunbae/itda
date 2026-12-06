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
      if(window.holdConnect){window.heldConnect=result;return;}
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
    // (openModal focuses its first field a moment later: let that happen before typing.)
    await p.locator('#f-pass').waitFor();await p.waitForTimeout(200);
    await p.locator('#f-user').fill('pi');
    await p.locator('#f-pass').fill('one-time');
    await p.locator('#f-save').uncheck();
    await p.locator('[data-key=edit] [data-x="connect"]').click();
    const save=(await p.evaluate(()=>sent.filter(m=>m.cmd==='save_host'))).at(-1);
    assert(save&&save.password==='one-time'&&save.save_password===false&&save.then==='connect',`editor save: ${JSON.stringify(save)}`);
    await p.evaluate(([h,request])=>{itda.recv({type:'hosts',hosts:[h]});itda.recv({type:'saved',id:h.id,request,then:'connect'});},[{...nas,host:save.host.host},save.request]);
    await p.locator('.files-layer [data-index]').filter({hasText:'Backup.tar'}).first().waitFor();
    const first=await connects(p);
    assert(first.length===1&&first[0].id==='nas'&&first[0].device_password==='one-time'&&!('password' in first[0]),`first connect: ${JSON.stringify(first)}`);
    assert(await p.evaluate(()=>!('nas' in S.pendingPw)),'the unsaved password was kept after its connection');
    // A later connection (a fresh file window) has no password of its own: it asks again.
    const again=await page([nas],true);
    await again.evaluate(()=>ItdaFiles.launch(hostById('nas')));
    await again.locator('.files-prompt .files-dialog-error').filter({hasText:'Permission denied'}).waitFor();
    const later=await connects(again);
    assert(later.length===1&&!('password' in later[0])&&!('device_password' in later[0]),`later connect carried a password: ${JSON.stringify(later)}`);
    assert(await again.locator('.files-prompt [name="password"]').inputValue()==='','later form was given a password');
    // A failed first attempt leaves nothing to resubmit: the form's password is empty, and
    // opening again without typing one sends none.
    const failed=await page([nas],true);
    await failed.evaluate(()=>ItdaFiles.launch(hostById('nas'),false,null,'one-time'));
    await failed.locator('.files-prompt .files-dialog-error').filter({hasText:'Permission denied'}).waitFor();
    assert((await connects(failed))[0].device_password==='one-time','first attempt lost the password');
    assert(await failed.locator('.files-prompt [name="password"]').inputValue()==='','failed form kept the one-time password');
    await failed.locator('.files-prompt [data-connect]').click();
    const resent=(await connects(failed)).at(-1);
    assert(!resent.password&&!('device_password' in resent),`retry resubmitted the one-time password: ${JSON.stringify(resent)}`);
    // Not connecting on its own (no user yet): the password is not carried into the form.
    const nouser=await page([{...nas,user:'',login_user:''}]);
    await nouser.evaluate(()=>ItdaFiles.launch(hostById('nas'),false,null,'one-time'));
    await nouser.locator('.files-prompt').waitFor();
    assert((await connects(nouser)).length===0,'connected without a user');
    assert(await nouser.locator('.files-prompt [name="password"]').inputValue()==='','form was given the one-time password');
    // Files with their own host, port or account are another login: the device password stays out.
    for(const files of [{host:'backup.example'},{port:2200},{user:'root'},{account:'acct'}]){
      const other=await page([{...nas,files}],true);
      await other.evaluate(()=>ItdaFiles.launch(hostById('nas'),false,null,'one-time'));
      await other.locator('.files-prompt .files-dialog-error').filter({hasText:'Permission denied'}).waitFor();
      const sentTo=await connects(other);
      assert(sentTo.length===1&&!('device_password' in sentTo[0])&&!('password' in sentTo[0]),`device password sent to ${JSON.stringify(files)}`);
      assert(!other.errors.length,`page errors: ${other.errors}`);await other.close();
    }
    for(const x of [p,again,failed,nouser]){assert(!x.errors.length,`page errors: ${x.errors}`);await x.close();}
  }

  // 1b. Only "save and open" queues an unsaved password; a plain save leaves none, and a later
  //     save (with the password saved this time) doesn't pick up an old one.
  {
    const p=await page([nas]);
    const edit=async(pass,saveIt,button)=>{
      await p.evaluate(()=>openEdit({id:'nas'}));
      await p.locator('#f-pass').waitFor();await p.waitForTimeout(200);
      await p.locator('#f-pass').fill(pass);
      await p.locator('#f-save').setChecked(saveIt);
      await p.locator(`[data-key=edit] [data-x="${button}"]`).click();
      const save=(await p.evaluate(()=>sent.filter(m=>m.cmd==='save_host'))).at(-1);
      await p.evaluate(([request,then])=>itda.recv({type:'saved',id:'nas',request,then}),[save.request,save.then]);
      return save;
    };
    await edit('plain-save',false,'save');
    assert(await p.evaluate(()=>!('nas' in S.pendingPw)),'a plain save queued its unsaved password');
    await p.evaluate(()=>connect('nas'));
    await p.locator('.files-layer [data-index]').filter({hasText:'Backup.tar'}).first().waitFor();
    let last=(await connects(p)).at(-1);
    assert(!('device_password' in last)&&!('password' in last),`plain save's password reached the connection: ${JSON.stringify(last)}`);
    assert(!p.errors.length,`page errors: ${p.errors}`);await p.close();
    // A stale entry (from any earlier path) is dropped by the next edit: saving the password
    // this time and opening sends the saved one, not the old unsaved one.
    const q=await page([nas]);
    await q.evaluate(()=>{S.pendingPw.nas='stale';});
    await q.evaluate(()=>openEdit({id:'nas'}));
    await q.locator('#f-pass').waitFor();await q.waitForTimeout(200);
    await q.locator('#f-pass').fill('now-saved');
    await q.locator('#f-save').setChecked(true);
    await q.locator('[data-key=edit] [data-x="connect"]').click();
    const save=(await q.evaluate(()=>sent.filter(m=>m.cmd==='save_host'))).at(-1);
    assert(save.password==='now-saved'&&save.save_password===true,`saved: ${JSON.stringify(save)}`);
    await q.evaluate(request=>itda.recv({type:'saved',id:'nas',request,then:'connect'}),save.request);
    await q.locator('.files-layer [data-index]').filter({hasText:'Backup.tar'}).first().waitFor();
    last=(await connects(q)).at(-1);
    assert(!('device_password' in last),`a stale unsaved password reached the connection: ${JSON.stringify(last)}`);
    assert(!q.errors.length,`page errors: ${q.errors}`);await q.close();
  }

  // Keyboard activation belongs to the focused control, and Tab stays inside the form.
  {
    const p=await page([nas],true);
    const show=()=>p.evaluate(()=>ItdaFiles.open(hostById('nas')));
    await show();
    const setup=p.locator('.files-prompt .files-setup');
    await setup.locator('[data-close]').focus();
    await p.keyboard.press('Enter');
    assert((await connects(p)).length===0,'Enter on Cancel sent a connection request');
    assert(!await setup.isVisible(),'Enter did not close the file connection form');

    await show();
    const focused=selector=>p.evaluate(value=>document.activeElement.matches(value),selector);
    assert(await p.getByRole('dialog',{name:/NAS/}).isVisible(),'Connection form lacks a named dialog');
    assert(await setup.locator('label[for]').first().evaluate(label=>label.control?.name==='account'),'Account field lacks its visible label');
    assert(await focused('[name="account"]'),'Connection form did not focus its account field');
    await p.keyboard.press('Shift+Tab');
    assert(await focused('[data-connect]'),'Shift+Tab left the file connection form');
    await p.keyboard.press('Tab');
    assert(await focused('[name="account"]'),'Tab did not wrap to the account field');
    await p.keyboard.press('Tab');
    assert(await focused('.files-password summary'),'Tab skipped the password disclosure');
    await p.keyboard.press('Enter');
    assert(await setup.locator('.files-password').evaluate(details=>details.open),'Enter did not open the password disclosure');
    assert((await connects(p)).length===0,'Opening the password disclosure started a connection');
    await p.keyboard.press('Tab');
    assert(await focused('[name="password"]'),'Tab did not reach the newly revealed password');
    await p.keyboard.type('keyboard-retry');
    await p.keyboard.press('Enter');
    const requests=await connects(p);
    assert(requests.length===1&&requests[0].password==='keyboard-retry','Enter in the password field did not submit exactly once');
    await setup.locator('.files-dialog-error').filter({hasText:'Permission denied'}).waitFor();
    await p.keyboard.press('Escape');
    assert(!await setup.isVisible()&&(await connects(p)).length===1,'Escape did not cancel without another request');
    assert(!p.errors.length,`page errors: ${p.errors}`);await p.close();
  }

  // A terminal connection reply dismisses the SSH confirmation for that attempt.
  {
    const p=await page([nas],true);
    await p.evaluate(()=>{window.holdConnect=true;ItdaFiles.launch(hostById('nas'));});
    const confirmation=p.getByRole('dialog',{name:'SSH 서버 키 확인'});
    const setup=p.locator('.files-prompt .files-setup').filter({has:p.locator('[data-connect]')});
    const challenge=token=>p.evaluate(token=>{
      const {id,window,seq}=heldConnect;
      itda.recv({type:'files_ssh_challenge',id,window,seq,challenge:{token,key:{address:'nas.local:2222',host:'nas.local',user:'pi',fingerprint:'SHA256:fixture'}}});
    },token);
    const answers=()=>p.evaluate(()=>sent.filter(m=>m.op==='ssh_answer').map(({token,approved})=>({token,approved})));
    await challenge('expired');
    assert(await confirmation.isVisible(),'SSH confirmation was not shown');
    await p.evaluate(()=>{
      window.expiredConnect={...heldConnect,error:'SSH confirmation expired'};
      itda.recv(expiredConnect);
    });
    assert(!await confirmation.isVisible(),'Terminal SSH error left its confirmation over the retry form');
    assert(await setup.locator('.files-dialog-error').textContent()==='SSH confirmation expired','Retry form lost the terminal SSH error');
    assert(!await setup.locator('[data-connect]').isDisabled(),'Terminal SSH error did not enable retry');
    assert(await setup.locator('[data-close]').evaluate(el=>el===document.activeElement),'Closing the expired confirmation lost focus');
    const expired={token:'expired',approved:false};
    assert(JSON.stringify(await answers())===JSON.stringify([expired]),'Closing an expired prompt did not decline its own challenge');

    await setup.locator('[data-connect]').click();
    await challenge('retry');
    await p.evaluate(()=>itda.recv(expiredConnect));
    assert(await confirmation.isVisible(),'An older terminal reply closed the retry confirmation');
    await confirmation.locator('[data-choice="trust-ssh"]').click();
    assert(JSON.stringify(await answers())===JSON.stringify([expired,{token:'retry',approved:true}]),'Retry did not approve exactly its own SSH challenge');
    assert(!p.errors.length,`page errors: ${p.errors}`);await p.close();
  }

  // Late replies must not change an idle form or complete a later connection to the same host.
  {
    const p=await page([nas]);
    await p.evaluate(()=>{window.holdConnect=true;ItdaFiles.launch(hostById('nas'));});
    const setup=p.locator('.files-prompt .files-setup');
    await setup.locator('[data-close]').click();
    await p.evaluate(()=>{
      window.abandonedConnect=heldConnect;
      ItdaFiles.open(hostById('nas'));
      itda.recv({...abandonedConnect,ok:false,error:'Abandoned connection failed'});
      itda.recv(abandonedConnect);
    });
    assert(await setup.isVisible(),'An abandoned SFTP reply closed a new, unsubmitted form');
    assert(await setup.locator('.files-dialog-error').textContent()==='','An abandoned reply set a new form error');
    await setup.locator('[data-connect]').click();
    await p.evaluate(()=>{
      if(heldConnect.seq===abandonedConnect.seq)throw Error('Expected a new connection sequence');
      itda.recv({...abandonedConnect,op:'native'});
      const {seq,...unsequenced}=heldConnect;
      itda.recv(unsequenced);
    });
    assert(await setup.locator('[data-connect]').isDisabled(),'An abandoned SMB reply or an unsequenced result ended the current connection');
    await p.evaluate(()=>itda.recv(heldConnect));
    await p.locator('.files-layer [data-index]').filter({hasText:'Backup.tar'}).first().waitFor();
    assert(!await setup.isVisible(),'The matching result did not close the form');
    assert(!p.errors.length,`page errors: ${p.errors}`);await p.close();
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
    // Not a port (out of range): the backend falls back the same way.
    [{...nas,host:'[2001:db8::1]:70000'},'2001:db8::1','22'],
    [{...nas,host:'nas.local:70000'},'nas.local','22'],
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
  // 4. The Files network page offers a NAS found only through SSH, as files-only on its port.
  {
    const p=await page([]);
    await p.evaluate(()=>{itda.recv({type:'found',found:[{name:'Backup NAS',host:'nas.local:2222',hostname:'nas.local',ip:'192.168.0.70',port:0,os:'',itda:false,share:false,rdp:false,ssh_port:2222,files_only:true}],scan_status:'finished'});ItdaFiles.network();});
    assert(await p.evaluate(()=>sent.some(m=>m.cmd==='scan')),'Entering Files Network did not refresh discovery');
    const card=p.locator('[data-found-list] .files-network-device',{hasText:'Backup NAS'});
    await card.waitFor();
    await card.locator('[data-found-device]').click();
    await p.locator('#f-host').waitFor();
    assert(await p.locator('.kind-seg [data-kind="files"]').getAttribute('class')==='on','Files page: SSH-only NAS not added as files-only');
    assert(await p.locator('#f-host').inputValue()==='nas.local:2222','Files page: SSH port not prefilled');
    await p.evaluate(()=>{closeModal();itda.recv({type:'tailnet',tailnet:{running:true,peers:[
      {name:'Tailnet NAS',dns:'nas.tail.ts.net',ip:'100.64.0.7',os:'linux',online:true,files_only:true},
    ]}});});
    await p.locator('[data-peer-list] .files-network-device',{hasText:'Tailnet NAS'}).getByRole('button',{name:'SSH 포트로 추가'}).click();
    const port=p.locator('[data-key="tailnet-ssh-port"]').getByRole('spinbutton');
    await port.fill('2025');await port.press('Enter');
    assert(await p.locator('#f-host').inputValue()==='nas.tail.ts.net:2025','Files page: manual Tailnet SSH port was lost');
    assert(!p.errors.length,`page errors: ${p.errors}`);await p.close();
  }
  console.log('PASS: SSH-only NAS from the Files network page, unsaved files-only password sent once, address port kept through the files form, IPv6 addresses whole');
}finally{await browser.close();server.close();}
