import assert from 'node:assert/strict';
import {chromium} from 'playwright';
import {once} from 'node:events';
import {basename,join} from 'node:path';
import {readFile} from 'node:fs/promises';
import {serve} from '../preview.mjs';

const files=[process.env.XT_PREVIEW_APP,process.env.XT_PREVIEW_LINUX_ARM64,process.env.XT_PREVIEW_LINUX_X64,process.env.XT_PREVIEW_APP_INTEL];
const server=serve(0,...files);
await once(server,'listening');
const baseURL='http://127.0.0.1:'+server.address().port;
let browser;
try{
  browser=await chromium.launch({executablePath:process.env.XT_TEST_CHROMIUM,args:['--enable-unsafe-swiftshader']});
  const context=await browser.newContext({baseURL,reducedMotion:'reduce',viewport:{width:1400,height:940}});
  const errors=[],requests=[];
  // The repository is private for now, so GitHub answers 404. Never reach the real API from a test.
  const github='https://api.github.com/repos/';
  const answer=(status,body)=>route=>route.fulfill({status,contentType:'application/json',body:JSON.stringify(body),headers:{'access-control-allow-origin':'*'}});
  await context.route(github+'**',answer(404,{message:'Not Found'}));
  context.on('request',r=>requests.push(r.url()));
  context.on('response',r=>{if(!r.ok() && r.status()!==304 && !(r.status()===404 && r.url().startsWith(github)))errors.push(r.url()+' '+r.status());});
  context.on('weberror',e=>errors.push(String(e.error())));
  const page=await context.newPage();
  page.setDefaultTimeout(10000);
  const snap=async (name,p=page)=>{
    if(process.env.XT_TEST_SCREENSHOTS)
      await p.screenshot({path:join(process.env.XT_TEST_SCREENSHOTS,'xt-'+name+'.png')});
  };
  async function fits(p=page){
    const overflow=await p.evaluate(()=>[...document.querySelectorAll('header,.hero h1,.actions a,.commands,.command,.qrow>*,.guide,.columns,footer,.segmented,.queue,.works-head,.works-featured,.works-group,.chips')].filter(e=>{
      const rect=e.getBoundingClientRect();
      return rect.left<-.5 || rect.right>innerWidth+.5 || e.scrollWidth>e.clientWidth+1;
    }).map(e=>e.className||e.textContent.slice(0,32)));
    assert.deepEqual(overflow,[],p.url()+' at '+p.viewportSize().width);
  }
  await page.goto('/');
  await page.evaluate(()=>document.fonts.ready);
  assert.equal(await page.locator('canvas').count(),0);
  assert(!requests.some(u=>u.match(/junction-.*\.js/)));
  assert(await page.locator('.scene img').evaluate(i=>i.complete && i.naturalWidth>900));
  assert.equal(await page.innerText('#result'),'2 running · 2 queued');
  const stars=page.locator('header .github-stars');
  const repo=await stars.getAttribute('href'),api=github+new URL(repo).pathname.slice(1);
  assert.equal(await page.locator('.actions').getByRole('link',{name:'View source ↗'}).getAttribute('href'),repo);
  assert.equal(await page.locator('footer').getByRole('link',{name:'GitHub ↗'}).getAttribute('href'),repo);
  await page.waitForFunction(()=>!document.querySelector('.github-stars-count'));
  assert.equal(await stars.innerText(),'Star');
  assert.equal(await stars.getAttribute('aria-label'),'Star crosstown on GitHub');
  for(const width of [320,390,600,768,840,1024,1400]){
    await page.setViewportSize({width,height:900});
    await fits();
    if(width===390)await snap('web-mobile');
    if(width===390 || width===1400){
      await page.locator('#works-with').evaluate(el=>el.scrollIntoView());
      await snap(width===390?'web-works-phone':'web-works');
      await page.evaluate(()=>window.scrollTo(0,0));
    }
  }
  await page.click('.play');
  await page.waitForSelector('.scene.rendering canvas');
  await page.getByRole('button',{name:'Pause traffic'}).click();
  await page.waitForSelector('.play[data-play=true]');
  const boxes=await page.locator('.car-label:visible').evaluateAll(labels=>labels.map(l=>l.getBoundingClientRect().toJSON()));
  assert(boxes.length>=2);
  for(const [i,a] of boxes.entries()) for(const b of boxes.slice(0,i))
    assert(a.left>b.right || b.left>a.right || a.bottom<b.top || b.bottom<a.top);
  await snap('web-desktop');
  await page.setViewportSize({width:390,height:840});
  await page.waitForFunction(()=>document.querySelector('canvas').width<500);
  await snap('web-phone');
  await page.clock.install();
  await page.click('[data-slots="4"]');
  assert.equal(await page.innerText('#result'),'4 running · 0 queued');
  assert.equal(await page.locator('#jobs span:text-is("Worker")').count(),2);
  await page.clock.fastForward(7100);
  assert.equal(await page.innerText('#result'),'4 passed in 7s');
  await page.click('[data-slots="2"]');
  await page.clock.fastForward(11100);
  assert.equal(await page.innerText('#result'),'4 passed in 11s');
  await page.click('#replay');
  assert.equal(await page.innerText('#result'),'2 running · 2 queued');
  assert.equal(await page.getAttribute('a.primary','href'),repo+'/releases/latest/download/Crosstown-macOS-arm64.zip');
  // Keep test text off the system clipboard.
  await page.evaluate(()=>Object.defineProperty(navigator,'clipboard',{value:{writeText:async text=>{window.copied=text;}}}));
  for(const command of await page.locator('.command').all()){
    await command.locator('.copy').click();
    assert.equal(await page.evaluate(()=>window.copied),await command.locator('code').innerText());
  }
  await page.click('.builds a[href="/docs/"]');
  await page.waitForURL('**/docs/');
  await page.evaluate(()=>document.fonts.ready);
  const downloads=page.locator('.download');
  assert.equal(await downloads.count(),files.filter(Boolean).length);
  if(process.env.XT_PREVIEW_APP_INTEL) {
    assert.match(await page.innerText('.guide'),/About This Mac/);
    assert.match(await page.innerText('.guide'),/Download for Intel Mac/);
  }
  for(const link of await downloads.all()){
    const info=await link.locator('small').textContent();
    assert.match(info,/^v\d+\.\d+\.\d+ · \d+\.\d MiB · /);
    assert.doesNotMatch(info,/preview|early access/i);
    const href=await link.locator('a').getAttribute('href');
    const source=files.find(file=>file && basename(file).replace('-preview.tar.gz','.tar.gz')===href.split('/').pop());
    assert(source);
    const archive=await context.request.get(href);
    assert((await archive.body()).equals(await readFile(source)));
    assert.equal(archive.headers()['content-type'],href.endsWith('.zip')?'application/zip':'application/gzip');
    assert.equal(archive.headers()['cache-control'],'no-store');
    assert(archive.headers()['content-disposition'].includes(basename(href)));
    const {createHash}=await import('node:crypto');
    await link.locator('summary').click();
    assert.equal(createHash('sha256').update(await archive.body()).digest('hex'),await link.locator('code').innerText());
    await fits();
    await link.locator('summary').click();
  }
  await page.evaluate(()=>window.scrollTo(0,0));
  await snap('web-doc-phone');
  await page.setViewportSize({width:1400,height:930});
  await snap('web-doc');
  const routes=await page.locator('aside nav a').evaluateAll(links=>links.map(a=>a.href));
  assert.equal(routes.length,19);
  assert(routes.includes(baseURL+'/docs/amp/'));
  assert(routes.includes(baseURL+'/docs/connections/'));
  assert(routes.includes(baseURL+'/docs/sign-in/'));
  await page.keyboard.press('/');
  await page.keyboard.type('xt logs');
  await page.waitForSelector('#matches a[href="/docs/logs/"]');
  await page.keyboard.press('Escape');
  assert(await page.locator('aside nav').isVisible());
  // Keep test text off the system clipboard.
  await page.evaluate(()=>Object.defineProperty(navigator,'clipboard',{value:{writeText:async text=>{window.copied=text;}}}));
  await page.locator('.copy').first().click();
  await page.waitForFunction(()=>document.querySelector('.copy').textContent==='Copied');
  assert.equal(await page.evaluate(()=>window.copied),await page.locator('.sample code').first().textContent());
  for(const route of routes){
    await page.goto(route);
    assert.equal(await page.locator('h1').count(),1);
    for(const width of [320,768,1024]){
      await page.setViewportSize({width,height:830});
      await fits();
    }
  }
  await page.goto('/docs/connections/#library');
  const library=page.locator('#library');
  const search=library.getByRole('searchbox',{name:'Find a service or route'});
  const visible=library.locator('.service:visible');
  const count=await library.locator('.service').count();
  assert.equal(await visible.count(),6);
  await snap('web-library');
  await library.getByText('Show all '+count+' connections').click();
  assert.equal(await visible.count(),count);
  await library.getByRole('button',{name:'CI',exact:true}).click();
  assert.equal(await visible.count(),await library.locator('.service[data-category=CI]').count());
  await search.fill('tesser');
  assert.equal(await visible.count(),1);
  await search.press('Enter');
  await page.waitForSelector('#service-tesser[open]');
  await page.evaluate(()=>Object.defineProperty(navigator,'clipboard',{value:{writeText:async text=>{window.copied=text;}}}));
  await library.locator('#service-tesser .copy').click();
  assert.equal(await page.evaluate(()=>window.copied),'xt connections --search tesser --json');
  for(const width of [320,390,768]){
    await page.setViewportSize({width,height:830});
    await fits();
    if(width===390){
      await library.evaluate(el=>el.scrollIntoView());
      await snap('web-library-phone');
    }
  }
  await search.fill('');
  await search.press('/');
  assert.equal(await search.inputValue(),'/');
  await library.getByText('Clear filters').click();
  assert.equal(await visible.count(),6);
  await search.fill('ssh');
  assert(await visible.count()>6);
  await search.press('Escape');
  assert.equal(await search.inputValue(),'');
  await library.getByRole('button',{name:'Cloud hosts'}).click();
  await search.fill('no match');
  await page.goto('/docs/connections/#service-aws');
  await page.waitForSelector('#service-aws[open]');
  await page.locator('#service-aws a').click();
  assert(page.url().endsWith('#cloud-hosts'));
  await page.goto('/');
  await page.locator('#works-with').getByRole('link',{name:'Tesser',exact:true}).click();
  await page.waitForSelector('#service-tesser[open]');
  // A failed lookup is remembered for the session, so the docs don't ask GitHub on every page.
  assert.equal(requests.filter(u=>u===api).length,1);
  // Once the repository is public the count appears, and later pages reuse it.
  const starred=await context.newPage();
  await starred.route(api,answer(200,{stargazers_count:1234}));
  await starred.goto('/');
  await starred.waitForSelector('.github-stars-count:not([hidden])');
  assert.match(await starred.innerText('header .github-stars'),/^Star\s*1\.2k$/);
  assert.equal(await starred.getAttribute('header .github-stars','aria-label'),'Star crosstown on GitHub, 1,234 stars');
  await starred.evaluate(()=>document.fonts.ready);
  await snap('web-stars',starred);
  await starred.goto('/docs/');
  await starred.waitForSelector('.github-stars-count:not([hidden])');
  assert.equal(requests.filter(u=>u===api).length,2);
  for(const width of [320,768,840,390]){
    await starred.setViewportSize({width,height:830});
    await fits(starred);
  }
  await starred.evaluate(()=>window.scrollTo(0,document.body.scrollHeight));
  await snap('web-footer-phone',starred);
  await starred.close();
  // Exercise normal autoplay and the native motion preference transition.
  const animated=await context.newPage();
  await animated.emulateMedia({reducedMotion:'no-preference'});
  await animated.goto('/');
  await animated.waitForSelector('.scene.rendering canvas');
  await animated.waitForSelector('.play[data-play=false]');
  await animated.emulateMedia({reducedMotion:'reduce'});
  await animated.waitForSelector('.play[data-play=true]');
  await animated.close();
  assert.deepEqual(errors,[]);
  assert(requests.every(url=>url.startsWith(baseURL+'/') || url===api));
  console.log('Verified WebGL, reduced motion, queue, navigation, search, copy and '+routes.length+' guides.');
}finally{await browser?.close();server.close();}
