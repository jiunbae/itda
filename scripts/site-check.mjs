// Layout/content checks for the static site; SITE_URL can point to the deployed Pages site.
import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import {fileURLToPath,pathToFileURL} from 'node:url';
const pw=await import(process.env.PLAYWRIGHT?pathToFileURL(process.env.PLAYWRIGHT).href:'playwright');
const local=!process.env.SITE_URL;
const base=(process.env.SITE_URL||'http://itda.test/docs/').replace(/\/?$/,'/');
const docs=fileURLToPath(new URL('../docs/',import.meta.url));
const out=process.env.SCREENSHOT_DIR||path.join(os.tmpdir(),'itda-landing-qa');fs.mkdirSync(out,{recursive:true});
const browser=await pw.chromium.launch({headless:true,...(process.env.CHROMIUM?{executablePath:process.env.CHROMIUM}:{})});
const assert=(ok,msg)=>{if(!ok)throw Error(msg);};
async function checkoutAssets(context){
  // Serve the actual checkout bytes directly. The CI browser no longer has to race a
  // separate static server for the stylesheet, startup script or lazy images.
  await context.route('http://itda.test/docs/**',async route=>{
    const name=decodeURIComponent(new URL(route.request().url()).pathname.slice('/docs/'.length))||'index.html';
    const file=path.resolve(docs,name);
    const relative=path.relative(docs,file);
    if(relative.startsWith('..')||path.isAbsolute(relative)||!fs.statSync(file,{throwIfNoEntry:false})?.isFile()){
      return route.fulfill({status:404,body:'Missing checkout asset'});
    }
    return route.fulfill({path:file});
  });
}
async function checkLanguageRouting(){
  const context=await browser.newContext({locale:'ko-KR',viewport:{width:390,height:1100},deviceScaleFactor:2,colorScheme:'light',reducedMotion:'reduce'});
  try{
    if(local)await checkoutAssets(context);
    const page=await context.newPage();
    const language=()=>page.locator('html').getAttribute('lang');
    const download=page.locator('.nav .btn.primary.small');
    const click=async(link,destination,lang)=>{
      await link.click();
      await page.waitForLoadState();
      const actual=await language();
      assert(actual===lang,`Language after following a link to ${page.url()}: expected ${lang}, got ${actual}`);
      assert(page.url()===base+destination,`Expected ${base+destination}, got ${page.url()}`);
    };

    const imageFile=async selector=>page.locator(selector).evaluate(async img=>{
      img.loading='eager';
      await img.decode();
      return new URL(img.currentSrc).pathname.split('/').pop();
    });
    await page.goto(base+'?lang=en');
    assert(await imageFile('.device-scene .device-laptop [lang="en"] img')==='live-mac-en-720.webp','Mobile landing used the wrong Mac image');
    assert(await imageFile('.device-scene .device-phone [lang="en"] img')==='live-phone-en-260.webp','Mobile landing used the wrong phone image');
    assert(await page.evaluate(()=>navigator.language==='ko-KR'&&localStorage.getItem('itda.lang')===null),'Language routing must start with a fresh Korean-locale context');
    assert(await language()==='en'&&await download.and(page.getByRole('link',{name:'Download',exact:true})).isVisible(),'Explicit English landing page should have a named Download link');
    assert(await download.getAttribute('href')==='#download','Header download should lead to the per-OS buttons, not to the release notes');
    await click(page.getByRole('link',{name:/Quick[- ]start guide/i}),'start.html?lang=en','en');
    assert(await imageFile('[data-full-light="img/home-light.png"] img')==='home-light-720.webp','Mobile guide used the wrong address-book image');
    assert(await imageFile('a[href^="img/editor.png"] img')==='editor-770.webp','Mobile guide used the wrong editor image');
    await click(page.locator('header .brand'),'?lang=en','en');
    await click(page.getByRole('link',{name:/Use it on a phone/}),'start.html?lang=en#browser','en');
    assert(await page.locator('#browser:target').count()===1,'Cross-page guide fragment missed its target');

    const mac=page.locator('.paths a').first();
    assert(await mac.getAttribute('href')==='#mac','In-page guide anchor was rewritten');
    await click(mac,'start.html?lang=en#mac','en');
    assert(await page.locator('#mac:target').count()===1,'In-page guide fragment missed its target');
    const paths=page.locator('.paths');
    for(const [name,id] of [[/^File browser/,'files'],[/^Troubleshooting/,'trouble']]){
      const link=paths.getByRole('link',{name});
      assert(await link.isVisible(),`Mobile guide is missing a quick link to #${id}`);
      await link.press('Enter');
      assert(await page.locator(`#${id}:target`).evaluate(section=>document.activeElement===section),`Keyboard navigation missed #${id}`);
    }
    const faq=page.locator('footer').getByRole('link',{name:'FAQ',exact:true});
    await click(faq,'?lang=en#faq','en');
    assert(await page.locator('#faq:target').count()===1,'Cross-page landing fragment missed its target');

    await click(page.getByRole('link',{name:/Use it on a phone/}),'start.html?lang=en#browser','en');
    await page.locator('.lang [data-set="ko"]').click();
    assert(page.url()===base+'start.html?lang=ko#browser','Language control left a stale shareable URL or lost the fragment');
    assert(await paths.getByRole('link',{name:/^파일 브라우저/}).isVisible(),'Korean guide is missing a file browser quick link');
    assert(await paths.getByRole('link',{name:/^문제 해결/}).isVisible(),'Korean guide is missing a troubleshooting quick link');
    await click(faq,'?lang=ko#faq','ko');

    if(local){
      // Exercise explicit target overrides and query parameters absent from the production links.
      await page.route(base+'index.html?lang=en',route=>route.fulfill({contentType:'text/html',body:`
        <!doctype html><html lang="ko"><body>
          <a id="override" href="./start.html?from=landing&amp;lang=ko#files">Korean guide</a>
          <a id="relative" href="./start.html?from=landing#files">File guide</a>
          <script src="site.js"></script>
        </body></html>`}));
      await page.goto(base+'index.html?lang=en');
      assert(await language()==='en','Explicit URL did not take precedence over the saved Korean choice');
      assert(await page.locator('#relative').evaluate(a=>a.href)===base+'start.html?from=landing&lang=en#files','Relative link lost its query or fragment');
      await click(page.locator('#override'),'start.html?from=landing&lang=ko#files','ko');
    }
    console.log('PASS: explicit language routing at 390px in a fresh Korean-locale context');
  }finally{await context.close();}
}
try{
  await checkLanguageRouting();
  for(const width of [360,390,768,1024,1440]) for(const colorScheme of ['light','dark']) for(const lang of ['ko','en']){
    const context=await browser.newContext({locale:'ko-KR',viewport:{width,height:1100},colorScheme,reducedMotion:'reduce'});
    const errors=[], webFonts=[];
    if(local)await checkoutAssets(context);
    const page=await context.newPage();page.on('pageerror',e=>errors.push(e.message));
    page.on('request',r=>{if(r.resourceType()==='font')webFonts.push(r.url());});
    page.on('console',m=>{if(m.type()==='error')errors.push(m.text());});
    // A browser aborts in-flight film range requests when the page moves on: not a failure.
    page.on('requestfailed',r=>{if(/\/media\/itda-film\.(webm|mp4)$/.test(r.url())&&r.failure()?.errorText==='net::ERR_ABORTED')return;errors.push(r.url()+': '+r.failure()?.errorText);});
    page.on('response',r=>{if(r.status()>=400)errors.push(`${r.url()}: HTTP ${r.status()}`);});
    for(const name of ['', 'start.html']){
      const where=`${width}/${colorScheme}/${lang}/${name||'index.html'}`;
      await page.goto(base+name+'?lang='+lang,{waitUntil:'load'});
      await page.evaluate(async()=>{
        const images=[...document.images];
        for(const image of images)image.loading='eager';
        await Promise.all(images.map(image=>image.decode().catch(()=>{})));
        await document.fonts.ready;
        await new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(resolve)));
      });
      assert(!errors.length,`Assets/initialization at ${where}: ${errors.join('; ')}`);
      const ready=await page.evaluate(()=>({
        script:document.documentElement.classList.contains('js'),
        style:[...document.styleSheets].some(sheet=>sheet.href&&new URL(sheet.href).pathname.endsWith('/style.css')),
        galleries:[...document.querySelectorAll('[data-platform-gallery]')].every(g=>g.classList.contains('ready')),
      }));
      assert(ready.script&&ready.style&&ready.galleries,`Site assets did not initialize at ${where}: ${JSON.stringify(ready)}`);
      assert(await page.evaluate(()=>document.documentElement.lang)===lang,'Language switch failed');
      const download=page.locator('.nav .btn.primary.small');
      const namedDownload=l=>download.and(page.getByRole('link',{name:l==='ko'?'다운로드':'Download',exact:true}));
      assert(await namedDownload(lang).isVisible(),`Header download link missing its ${lang} accessible name at ${where}`);
      assert((await page.locator('meta[name="description"]').getAttribute('content')).includes(lang==='ko'?'파일 브라우저':'file browser'),'Description language stale');
      const broken=await page.evaluate(()=>[...document.images].filter(i=>!i.complete||!i.naturalWidth).map(i=>i.currentSrc));
      assert(!broken.length,`Broken images: ${broken}`);
      const dimensions=await page.evaluate(()=>({document:document.documentElement.scrollWidth,viewport:innerWidth}));
      assert(dimensions.document<=dimensions.viewport,`Document overflow at ${where}: ${dimensions.document} > ${dimensions.viewport}`);
      const overflow=await page.evaluate(()=>[...document.querySelectorAll('.nav .wrap,.hero-copy,.device-scene,.device-phone,.device-tablet,.show-copy,.features,.paths,.phone-row,.final,.product-visual,.discovery-detail,.capture-heading')].filter(e=>{const r=e.getBoundingClientRect();return r.width&& (r.left < -2||r.right>innerWidth+2);}).map(e=>e.className));
      assert(!overflow.length,`Overflow ${width}/${colorScheme}/${lang}/${name}: ${overflow}`);
      const readable=await page.evaluate(()=>[...document.querySelectorAll('img[data-ui-font]')].map(i=>({src:i.currentSrc,size:Number(i.dataset.uiFont)*i.getBoundingClientRect().width/i.naturalWidth})).filter(i=>i.size>0&&i.size<11.5));
      assert(!readable.length,`Product detail text too small: ${JSON.stringify(readable)}`);
      const overview=await page.evaluate(()=>[...document.querySelectorAll('img[data-overview]')].map(i=>{const r=i.getBoundingClientRect(),ratio=i.currentSrc.includes('nearby')?1100/680:1100/800;return i.naturalWidth>=r.width*2-2&&Math.abs(i.naturalWidth/i.naturalHeight-ratio)<.01;}));
      assert(overview.every(Boolean),'Overview cropped or upscaled beyond 2x resolution');
      if(!name){
        // A started download says what comes next, under the button that was pressed.
        const after=page.locator('#after-dl');
        assert(await after.isHidden(),'Download steps show before a download');
        await page.evaluate(()=>document.addEventListener('click',e=>{if(e.target.closest('a[href*="/releases/latest/download/"]'))e.preventDefault();}));
        for(const [i,file,step] of [[0,'itda.exe',lang==='ko'?'그래도 계속':'Keep anyway'],[1,'itda.exe',lang==='ko'?'그래도 계속':'Keep anyway'],[1,'macos-universal.zip',lang==='ko'?'응용 프로그램':'Applications'],[0,'macos-universal.zip',lang==='ko'?'응용 프로그램':'Applications']]){
          await page.locator('.cta').nth(i).locator(`a[href$="${file}"]`).click();
          assert((await after.innerText()).includes(step)&&await after.locator('[data-for]:visible').count()===1,`Wrong steps after ${file} at ${where}`);
          assert(await after.evaluate((el,i)=>el.previousElementSibling===document.querySelectorAll('.cta')[i],i),'Download steps are not under the pressed button');
          assert(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth),`Download steps overflow at ${where}`);
        }
        await after.evaluate(el=>{el.hidden=true;});
      }
      const gallery=page.locator('[data-platform-gallery]');
      if(await gallery.count()){
        await gallery.locator('[data-platform="windows"]').click();
        const win=gallery.locator('[data-platform-panel="windows"]');
        assert(await win.isVisible(),'Windows file browser did not appear');
        await win.locator('img').evaluateAll(images=>Promise.all(images.map(image=>image.decode())));
        const winReadable=await win.locator('img[data-ui-font]').evaluateAll(images=>images.every(i=>Number(i.dataset.uiFont)*i.getBoundingClientRect().width/i.naturalWidth>=11.5));
        assert(winReadable,'Windows file detail text too small');
        assert(!await gallery.locator('[data-platform-panel="mac"]').isVisible(),'Mac panel did not hide');
        await win.locator('[data-preview]').click();
        await page.locator('.image-dialog img').evaluate(i=>i.decode());
        assert((await page.locator('.image-dialog img').getAttribute('src')).includes('files-windows'),'Windows enlargement opens another platform');
        await page.keyboard.press('Escape');
        await page.waitForFunction(()=>!document.querySelector('.image-dialog').open&&document.activeElement.matches('[data-preview]'));
        if((width===390||width===1440)&&lang==='ko'&&colorScheme==='light')await gallery.screenshot({path:path.join(out,`files-windows-${width}.png`)});
        await gallery.locator('[data-platform="windows"]').focus();
        await page.locator('.image-dialog').evaluate(e=>e.dispatchEvent(new Event('close')));
        assert(await gallery.locator('[data-platform="windows"]').evaluate(e=>e===document.activeElement),'Delayed image close stole platform-tab focus');
        await page.keyboard.press('ArrowLeft');
        assert(await gallery.locator('[data-platform="mac"]').getAttribute('aria-selected')==='true','Platform keyboard selection failed');
        await gallery.locator('[data-platform="mac"]').evaluate(e=>e.blur());
      }
      const wrongPreview=await page.evaluate(()=>[...document.querySelectorAll("[data-preview]")].filter(a=>{const img=a.querySelector("img");if(!img)return false;const family=s=>new URL(s,location.href).pathname.split("/").pop().split(/[.-]/)[0];const target=a.dataset.full||a.dataset.fullLight||a.href;return family(img.currentSrc)!==family(target);}).map(a=>a.href));
      assert(!wrongPreview.length,`Screenshot opens unrelated image: ${wrongPreview}`);
      const preview=page.locator('[data-preview]:visible').first();
      if(await preview.count()){
        await preview.click();
        const dialog=page.locator('.image-dialog');
        assert(await dialog.evaluate(d=>d.open),'Screenshot viewer did not open');
        await dialog.locator('img').evaluate(i=>i.decode());
        await dialog.locator('[data-image-size]').click();
        assert(await dialog.evaluate(d=>d.classList.contains('actual')),'Actual-size toggle failed');
        await page.keyboard.press('Escape');
        assert(await preview.evaluate(a=>document.activeElement===a),'Viewer did not restore focus');
        await preview.evaluate(a=>a.blur());
      }
      const dead=await page.evaluate(()=>[...document.querySelectorAll('a[href^="#"]')].filter(a=>a.hash.length>1&&!document.getElementById(decodeURIComponent(a.hash.slice(1)))).map(a=>a.hash));
      assert(!dead.length,`Broken anchors: ${dead}`);
      const ratios=await page.evaluate(()=>[...document.querySelectorAll('.device-laptop img,.device-tablet img,.device-phone img')].filter(i=>i.getBoundingClientRect().width).map(i=>{const r=i.getBoundingClientRect();return Math.abs(r.width/r.height-i.naturalWidth/i.naturalHeight);}));
      assert(ratios.length&&ratios.every(d=>d<.01),`Device image distortion at${width}/${name}`);
      if(width===390||width===1440){
        await page.screenshot({path:path.join(out,`${name?'guide':'landing'}-${width}-${colorScheme}-${lang}.png`)});
        if(!name&&lang==='ko'&&colorScheme==='light'){
          const stories=page.locator('.show');
          for(let i=0;i<await stories.count();i++)await stories.nth(i).screenshot({path:path.join(out,`story-${i}-${width}.png`)});
        }
        if(!name&&width===1440&&lang==='ko'){
          await page.locator('.stage').screenshot({path:path.join(out,`devices-${colorScheme}.png`)});
          await page.locator('.browser-devices').screenshot({path:path.join(out,`phone-feature-${colorScheme}.png`)});
        }
      }
      const nextLang=lang==='ko'?'en':'ko';
      await page.locator('.lang button[data-set="'+nextLang+'"]').click();
      assert(await page.evaluate(()=>document.documentElement.lang)===nextLang,'Language control not interactive');
      assert(await namedDownload(nextLang).isVisible(),`Header download link missing its ${nextLang} accessible name after switching at ${where}`);
      await page.evaluate(()=>document.fonts.ready.then(()=>{}));
    }
    assert(!errors.length,`Runtime errors: ${errors}`);
    assert(!webFonts.length,`Unexpected web-font requests at ${width}/${colorScheme}/${lang}: ${webFonts}`);
    await context.close();
  }
  console.log('PASS: 40 landing/guide layouts, 5 widths, KO/EN, light/dark, images, anchors, device ratios, readable file details, full-window overviews, platform tabs, image viewer, language controls, localized header download link names and zero web-font requests');
}finally{await browser.close();}
