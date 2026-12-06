// Native setup dialog, exercised without SSH or reading any real credentials.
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
 res.setHeader('Content-Type',name.endsWith('.js')?'text/javascript':name.endsWith('.css')?'text/css':'text/html');res.end(fs.readFileSync(file));
});
await new Promise(r=>server.listen(0,'127.0.0.1',r));
const browser=await pw[process.env.BROWSER || 'chromium'].launch({headless:true,...(process.env.CHROMIUM?{executablePath:process.env.CHROMIUM}:{})});
const assert=(v,m)=>{if(!v)throw Error(m);};
try {
 for(const platform of ['mac','windows']) {
  const c=await browser.newContext({locale:'ko-KR',viewport:{width:1100,height:900},userAgent:platform==='mac'?'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)':'Mozilla/5.0 (Windows NT 10.0; Win64; x64)'});
  await c.addInitScript(()=>{window.packets=[];window.ipc={postMessage:raw=>packets.push(JSON.parse(raw))};});
  const p=await c.newPage(),errors=[];p.on('pageerror',e=>errors.push(e.message));
  await p.route('**/web/files.js', route => route.abort());
  await p.goto(`http://127.0.0.1:${server.address().port}/web/`);
  assert(await p.evaluate(()=>!window.ItdaFiles),'the setup fixture must run without the file browser script');
  await p.evaluate(()=>{
   S.hosts=[{id:'studio',name:'Studio <Mac>',host:'studio.local:5900',user:'alex',ssh:{port:2222},os:'mac',kind:'vnc',account:'work',files:{account:'other'}},{id:'private',name:'Private profile',host:'private.local',os:'mac'}];
   S.accounts=[{id:'work',name:'Work',user:'alex'},{id:'other',name:'Other',user:'sam'}];
   S.settings={...S.settings,onboarded:true};render();
   // Simulate native prepare metadata from the snapshot actually packaged, which may
   // differ from the arrays captured when the dialog opened.
   window.sendPrepared=m=>{
    const choice=packets.find(p=>p.cmd==='remote_setup_probe'&&p.request===m.request).selection;
    const picked=S.hosts.filter(h=>choice.host_ids.includes(h.id)),refs=new Set(picked.flatMap(h=>[h.account,h.files?.account]));
    const accountName=id=>{const a=S.accounts.find(a=>a.id===id);return a?.name||a?.user||'';};
    const identities={hosts:picked.map(h=>({id:h.id,name:h.name||h.host,address:h.host,user:h.user||'',account:accountName(h.account),filesAddress:h.files?.host||'',filesUser:h.files?.user||'',filesAccount:accountName(h.files?.account)})),accounts:S.accounts.filter(a=>refs.has(a.id)).map(a=>({id:a.id,name:a.name||a.user,user:a.user,key:!!choice.private_keys&&!!a.ssh_key,password:!!choice.passwords}))};
    ItdaRemoteSetup.message({...m,identities});
   };
   window.openSetup=(id='studio')=>ItdaRemoteSetup.open({id,hosts:S.hosts,accounts:S.accounts,send:(cmd,data)=>ipc.postMessage(JSON.stringify({cmd,...data})),modal:openModal,close:closeModal,toast,esc});
   openSetup();
  });
  const dialog=p.locator('.remote-setup'),q=s=>dialog.locator(s);
  assert(await q('[data-address]').inputValue()==='studio.local','target port must be stripped');
  assert(await q('[data-port]').inputValue()==='2222','SSH port not reused');
  assert(await q('[data-user]').inputValue()==='alex','saved account not reused');
  assert(!await q('[data-passwords]').isChecked()&&!await q('[data-keys]').isChecked(),'secrets must be opt-in');
  await q('[data-host=private]').uncheck();
  await q('[data-account]').selectOption('other');assert(await q('[data-user]').inputValue()==='sam','account change did not update username');
  await q('[data-password]').fill('fixture-only-password');await q('[data-probe]').click();
  assert(await q('[data-form] :is(input, select):enabled').count()===0,'target or sharing scope can change during SSH verification');
  assert(await q('[data-close]').isEnabled(),'verification removed the cancel action');
  for(const key of ['Tab','Shift+Tab']){
   await p.keyboard.press(key);
   assert(await q('[data-close]').evaluate(e=>document.activeElement===e),`${key} left the cancel action during verification`);
  }
  assert(await q('[data-password]').inputValue()==='','password input was retained');
  const probe=await p.evaluate(()=>packets.find(m=>m.cmd==='remote_setup_probe'));
  assert(probe.password==='fixture-only-password'&&probe.login_account==='other','probe authentication options lost');
  assert(!probe.selection.passwords&&!probe.selection.private_keys,'secrets sent by default');
  assert(!(await p.evaluate(()=>packets)).some(m=>m.cmd==='remote_setup_apply'),'probe must not install');
  const keyDialog=p.locator('[data-key="ssh-setup-key"]');
  const challenge=(request,token)=>p.evaluate(({request,token})=>itda.recv({
    type:'ssh_screen_challenge',id:'remote-setup:'+request,request,token,screen:false,
    key:{address:'studio.local',user:'sam',host:'[studio.local]:2222',fingerprint:'SHA256:fixture'},
  }),{request,token});
  await challenge('stale-request','stale');
  assert(await keyDialog.count()===0,'stale fingerprint reopened a closed request');
  await challenge(probe.request,'server-owned-confirm');
  assert((await keyDialog.innerText()).includes('[studio.local]:2222'),'confirmation lost the SSH name');
  await keyDialog.locator('[data-x="trust-ssh"]').click();
  const answer=await p.evaluate(()=>packets.find(m=>m.cmd==='ssh_screen_answer'));
  assert(answer.approved&&answer.token==='server-owned-confirm'&&Object.keys(answer).sort().join(',')==='approved,cmd,id,token','confirmation echoed target or credentials');
  assert(await q('[data-address]').inputValue()==='studio.local'&&!await q('[data-host=private]').isChecked(),'confirmation lost scope');
  await p.evaluate(({request,platform})=>sendPrepared({type:'remote_setup',request,prepared:true,token:'opaque-test-token',platform,version:'0.9.99',running:false,address:'studio.local',user:'sam',port:2222,hosts:1,accounts:2,settings:true,passwords:false,private_keys:false,launch:true}),{request:probe.request,platform});
  const scope=await q('[data-review]').innerText();
  assert(scope.includes('Studio <Mac>')&&scope.includes('studio.local:5900')&&scope.includes('Work · alex')&&scope.includes('Other · sam')&&!scope.includes('Private profile'),'confirmation must show selected connections and their referenced accounts only');
  assert(await q('[data-review] img').count()===0,'identity HTML was not escaped');
  await q('[data-apply]').click();
  const apply=await p.evaluate(()=>packets.find(m=>m.cmd==='remote_setup_apply'));
  assert(apply.token==='opaque-test-token'&&Object.keys(apply).sort().join(',')==='cmd,request,token','apply must contain only confirmed opaque token');
  await q('[data-close]').click();assert(await dialog.count()===0,'background close failed');
  await p.evaluate(()=>openSetup());assert(await dialog.count()===1,'running setup did not reattach');
  assert(await q('[data-apply]').isDisabled(),'reattached flow can start duplicate install');
  await p.evaluate(request=>ItdaRemoteSetup.message({type:'remote_setup',request,complete:true,version:'0.9.99',hosts:1,accounts:1}),probe.request);
  await q('[data-close]').click();await p.evaluate(()=>openSetup());
  assert((await q('[data-review]').innerText()).includes('설치와 설정 공유를 마쳤어요')&&await q('[data-probe]').isHidden(),'completion outcome was not retained');
  await q('[data-new]').click();await q('[data-probe]').click();
  const next=await p.evaluate(()=>packets.filter(m=>m.cmd==='remote_setup_probe').at(-1));
  await p.evaluate(request=>sendPrepared({type:'remote_setup',request,prepared:true,token:'discard-me',platform:'mac',address:'host',port:22,hosts:1,accounts:1}),next.request);
  assert(await q('[data-apply]').isDisabled()&&(await q('[data-error]').innerText()).includes('목록이 변경'),'native/client identity mismatch must block ambiguous confirmation');
  await q('[data-back]').click();
  assert(await q('[data-address]').isEnabled()&&await q('[data-host=private]').isEnabled(),'returning from review did not unlock the form');
  assert((await p.evaluate(()=>packets)).some(m=>m.cmd==='remote_setup_discard'&&m.token==='discard-me'),'returning from review did not discard the old plan');
  await q('[data-probe]').click();
  await p.evaluate(request=>sendPrepared({type:'remote_setup',request,prepared:true,token:'discard-on-close',platform:'mac',address:'host',port:22,hosts:1,accounts:1}),next.request);
  await q('[data-close]').click();
  assert((await p.evaluate(()=>packets)).some(m=>m.cmd==='remote_setup_discard'&&m.token==='discard-on-close'),'closing review did not discard the plan');
  await p.evaluate(()=>openSetup());await q('[data-probe]').click();
  const failed=await p.evaluate(()=>packets.filter(m=>m.cmd==='remote_setup_probe').at(-1));
  await p.evaluate(request=>sendPrepared({type:'remote_setup',request,prepared:true,token:'background-failure',platform:'mac',address:'studio.local',port:2222,hosts:2,accounts:2}),failed.request);
  await q('[data-apply]').click();await q('[data-close]').click();
  const failure='앱 설치는 완료됐지만 설정 공유에 실패했습니다: fixture vault failure';
  await p.evaluate(({request,error})=>ItdaRemoteSetup.message({type:'remote_setup',request,error}),{request:failed.request,error:failure});
  await p.evaluate(()=>openSetup());
  assert(await q('[data-error]').isVisible()&&await q('[data-error]').innerText()===failure,'background partial-success failure was erased on reopen');
  assert((await q('[data-review]').innerText()).includes('studio.local'),'retained failure hides original target');
  assert(await q('[data-apply]').isHidden(),'failed plan can be applied again');
  await q('[data-back]').click();
  assert(await q('[data-address]').inputValue()==='studio.local','recovery lost target');
  await q('[data-probe]').click();
  const probeFailure=await p.evaluate(()=>packets.filter(m=>m.cmd==='remote_setup_probe').at(-1));
  await p.evaluate(request=>ItdaRemoteSetup.message({type:'remote_setup',request,error:'fixture connection unavailable'}),probeFailure.request);
  await q('[data-close]').click();await p.evaluate(()=>openSetup());
  assert(await q('[data-error]').isHidden(),'a new probe inherited the old applied outcome');
  await q('[data-probe]').click();
  const completed=await p.evaluate(()=>packets.filter(m=>m.cmd==='remote_setup_probe').at(-1));
  await p.evaluate(request=>sendPrepared({type:'remote_setup',request,prepared:true,token:'launch-failure',platform:'windows',address:'studio.local',port:2222,hosts:2,accounts:2}),completed.request);
  await q('[data-apply]').click();await q('[data-close]').click();
  await p.evaluate(request=>ItdaRemoteSetup.message({type:'remote_setup',request,complete:true,version:'1.0.2',hosts:1,accounts:2,launch_error:'설치는 완료됐지만 원격 앱을 직접 열어 주세요'}),completed.request);
  await p.evaluate(()=>openSetup());
  assert((await q('[data-review]').innerText()).includes('설치와 설정 공유를 마쳤어요')&&await q('[data-error]').isVisible(),'background completed-install/failed-launch outcome lost');
  await q('[data-close]').click();await p.evaluate(()=>openSetup());
  assert(await q('[data-error]').isVisible(),'outcome lost on second reopen');
  await q('[data-close]').click();await p.evaluate(()=>{S.hosts=[...S.hosts,{id:'new-device',name:'New device',host:'new.local',os:'mac'}];openSetup('private');});
  assert((await q('[data-review]').innerText()).includes('studio.local'),'retained outcome lost its original target');
  await q('[data-new]').click();
  assert(await q('[data-host]').count()===3,'new installation reused stale profile snapshot');
  assert(await q('[data-target]').inputValue()==='private','new installation reused old target instead of latest open request');
  assert(await q('[data-error]').isHidden()&&await q('[data-form]').isVisible(),'new installation did not reset outcome');
  await q('[data-passwords]').check();await q('[data-keys]').check();await q('[data-probe]').click();
  const changed=await p.evaluate(()=>packets.filter(m=>m.cmd==='remote_setup_probe').at(-1));
  await p.evaluate(()=>{
   S.hosts=S.hosts.map(h=>h.id==='studio'?{...h,account:'replacement'}:h);
   S.accounts=S.accounts.map(a=>a.id==='work'?{id:'replacement',name:'Actual <admin>',user:'new-admin',ssh_key:'/fixture/private-key'}:a);
  });
  await p.evaluate(request=>sendPrepared({type:'remote_setup',request,prepared:true,token:'actual-package',platform:'mac',address:'private.local',port:22,hosts:3,accounts:2,passwords:true,private_keys:true,key_count:1}),changed.request);
  const actual=await q('[data-review]').innerText();
  assert(actual.includes('Actual <admin> · new-admin')&&!actual.includes('Work · alex'),'same-count account replacement rendered stale client identity');
  assert(actual.includes('SSH 개인키 공유 (저장된 키 암호 포함)')&&!await q('[data-apply]').isDisabled(),'actual packaged key scope was lost');
  assert(await q('[data-review] admin').count()===0,'native identity HTML was not escaped');

  await q('[data-close]').click();
  await p.evaluate(()=>{
   S.hosts.push(
    {id:'nas',kind:'files',host:'nas.local:2222',user:'sam',ssh:{port:2200}},
    {id:'ipv6-override',kind:'files',host:'[2001:db8::1]:2222',user:'sam',ssh:{port:2200},files:{port:2022}},
    {id:'ipv6-literal',kind:'files',host:'2001:db8::2222',user:'sam',ssh:{port:2200}},
    {id:'default-port',kind:'files',host:'[2001:db8::2]',user:'sam'},
   );
   openSetup('nas');
  });
  for(const [id,address,port] of [['nas','nas.local',2222],['ipv6-override','2001:db8::1',2022],['ipv6-literal','2001:db8::2222',2200],['default-port','2001:db8::2',22]]){
   await q('[data-target]').selectOption(id);
   assert(await q('[data-address]').inputValue()===address&&Number(await q('[data-port]').inputValue())===port,`incorrect SSH endpoint for ${id}`);
  }
  await q('[data-target]').selectOption('nas');
  const probeCount=()=>p.evaluate(()=>packets.filter(m=>m.cmd==='remote_setup_probe').length);
  const before=await probeCount();
  await q('[data-port]').fill('22');await q('[data-probe]').click();
  assert(await probeCount()===before&&await q('[data-error]').isVisible(),'a changed saved port reached the backend');
  await q('[data-port]').fill('2222');await q('[data-address]').fill('another.local');await q('[data-probe]').click();
  assert(await probeCount()===before&&(await q('[data-error]').innerText()).includes('직접 입력'),'a changed saved address reached the backend');
  await q('[data-address]').fill('nas.local');await q('[data-probe]').click();
  const nasProbe=await p.evaluate(()=>packets.filter(m=>m.cmd==='remote_setup_probe').at(-1));
  assert(await probeCount()===before+1&&nasProbe.id==='nas'&&nasProbe.address==='nas.local'&&nasProbe.port===2222,'the corrected endpoint was not passed to native setup');
  await p.evaluate(request=>ItdaRemoteSetup.message({type:'remote_setup',request,error:'fixture done'}),nasProbe.request);
  assert(await q('[data-address]').isEnabled()&&await q('[data-passwords]').isEnabled(),'a failed check did not unlock the form');
  await q('[data-probe]').click();
  assert(await q('[data-back]').isHidden()&&await q('[data-form] :is(input, select):enabled').count()===0,'retry allowed changing the confirmed scope during verification');
  await p.evaluate(request=>ItdaRemoteSetup.message({type:'remote_setup',request,error:'fixture retry done'}),nasProbe.request);
  await q('[data-back]').click();
  await q('[data-target]').selectOption('');
  await q('[data-address]').fill('another.local');await q('[data-port]').fill('2022');await q('[data-probe]').click();
  const manual=await p.evaluate(()=>packets.filter(m=>m.cmd==='remote_setup_probe').at(-1));
  assert(manual.id===''&&manual.address==='another.local'&&manual.port===2022&&manual.login_account==='-','manual setup retained the saved target or credentials');

  await challenge(manual.request,'server-owned-decline');
  await keyDialog.locator('[data-x="cancel"]').click();
  const declined=await p.evaluate(()=>packets.filter(m=>m.cmd==='ssh_screen_answer').at(-1));
  assert(!declined.approved&&declined.token==='server-owned-decline','declining did not answer false');
  await q('[data-close]').click();
  assert((await p.evaluate(()=>packets)).some(m=>m.cmd==='remote_setup_cancel_probe'&&m.request===manual.request),'closing the setup did not cancel the outstanding check');

  assert(errors.length===0,errors.join('\n'));console.log(`${platform}: remote setup exact scope, opt-in secrets, trust handoff, retained background outcomes, retry and discard PASS`);
  await c.close();
 }
}finally{await browser.close();await new Promise(r=>server.close(r));}
