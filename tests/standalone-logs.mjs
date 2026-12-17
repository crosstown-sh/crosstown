// Exercise the append-only output pane with concurrent actual xt runs.
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { spawn, execFileSync } from 'node:child_process';
import { once } from 'node:events';
import { mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { xt } from './common/ui-binaries.mjs';

const require = createRequire(import.meta.url);
const {chromium} = require('playwright');
const validate = {};
if (process.argv.includes('--schema')) {
  const Ajv = require('ajv/dist/2020.js');
  const {components} = require('../docs/local-api.json');
  const ajv = new Ajv({strict:false});
  for (const name of ['LogSearch','LogMatches']) {
    validate[name] = ajv.compile({components,$ref:'#/components/schemas/'+name});
  }
}
const root = realpathSync(mkdtempSync(join(tmpdir(),'xt-watch-')));
const env = {HOME:root, PATH:'/bin:/usr/bin', TMPDIR:root, XT_CONFIG:join(root,'targets.toml'),XT_STATE_DIR:join(root,'state'),XT_TAILSCALE_FALLBACKS:''};
const shims = process.argv.includes('--shims');
writeFileSync(env.XT_CONFIG,"[targets.desk]\nkind='local'\nslots=2\n");
const opts = {cwd:root,env,stdio:['ignore','pipe','pipe']};
const ui = spawn(xt,shims ? ['ui','--onboard'] : ['ui'],opts);
const gate = name => writeFileSync(join(root,name),'');
const jobs = [];
const launch = command => {
  const job = spawn(xt,['run','-t','desk','--no-source','--timeout','45s','--',command],opts);
  job.stdout.resume();
  job.stderr.resume();
  const ended = once(job,'close');
  jobs.push({job,ended});
  return ended;
};
const wait = name => 'while [ ! -e "$HOME/' + name + '" ]; do sleep .05; done;';
let browser;
const errors = [];
try {
  const [link] = await once(ui.stdout,'data');
  browser = await chromium.launch({headless:true,executablePath:process.env.XT_TEST_CHROMIUM});
  const page = await browser.newPage({viewport:{width:1280,height:820}});
  page.setDefaultTimeout(10000);
  page.on('pageerror',err=>errors.push(err.message));
  const log = page.locator('#watch-text');
  const line = async text => log.filter({hasText:text}).waitFor();
  await page.goto(link.toString().trim(),{waitUntil:'domcontentloaded'});
  await page.locator('#connection.live').waitFor();
  const first = launch("printf 'Early failure <script>alert(1)</script>\\ncontext\\n'; head -c 1100000 /dev/zero | tr '\\000' x; printf '\\n'; printf 'Compiling orchard\\n'; i=0; while [ $i -lt 48 ]; do echo \"ok  test $i\"; i=$((i+1)); done; " +
    "printf 'ready\\n\\342'; " + wait('append') + "printf '\\230\\203\\n\\033[31mFAILED\\033[0m <script>noop</script>\\n'; " +
    wait('finish') + "printf 'FINAL'; exit 17");
  await line('ready');
  assert.equal(await page.locator('dialog[open]').count(),0);
  assert(await log.evaluate(el=>el.scrollTop>0));
  const id = await page.evaluate(()=>watching.run.id);
  await log.evaluate(el=>el.scrollTop=0);
  await page.locator('#watch-resume').waitFor();
  const frozen = await log.textContent();
  gate('append');
  await page.waitForFunction(()=>watching.text.includes('FAILED'));
  assert.equal(await log.textContent(),frozen);
  await page.click('#watch-resume');
  await line('☃');
  assert((await log.textContent()).includes('FAILED <script>noop</script>'));
  assert(!(await log.textContent()).includes('\x1b'));
  assert.equal(await log.locator('script').count(),0);
  const next = launch("echo 'other job'; echo 'connection failed, retrying'; " + wait('other') + "echo done");
  await page.locator('#rows .row').filter({hasText:'other job'}).waitFor();
  assert.equal(await page.evaluate(()=>watching.run.id),id);
  if(process.env.XT_TEST_SCREENSHOTS) await page.screenshot({path:join(process.env.XT_TEST_SCREENSHOTS,'live-output.png')});
  await page.click('#watch-find');
  await page.fill('#watch-query','TEST ');
  assert.equal(await page.textContent('#watch-hits'),'48/48');
  await page.click('#watch-next');
  assert.equal(await page.textContent('#watch-hits'),'1/48');
  await page.fill('#watch-query','<script>');
  assert.equal(await page.textContent('#watch-text mark'),'<script>');
  assert.equal(await log.locator('script').count(),0);
  const saved = page.waitForResponse(r=>r.url().endsWith('/log/search'));
  await page.fill('#watch-query','early failure');
  assert.equal(await page.textContent('#watch-hits'),'0/0');
  await page.click('#watch-full');
  const matches = page.locator('#watch-results');
  assert.equal(await matches.locator('mark').textContent(),'Early failure');
  const reply = await saved;
  assert.equal(reply.request().method(),'POST');
  assert.equal(new URL(reply.url()).search,'');
  if (validate.LogSearch) {
    assert(validate.LogSearch(reply.request().postDataJSON()),JSON.stringify(validate.LogSearch.errors));
    assert(validate.LogMatches(await reply.json()),JSON.stringify(validate.LogMatches.errors));
  }
  assert.equal(await matches.locator('script').count(),0);
  assert((await matches.textContent()).includes('context'));
  await page.fill('#watch-query','TEST ');
  assert(await matches.isHidden());
  await page.click('#watch-full');
  await matches.locator('article').first().waitFor();
  assert.equal(await matches.locator('article').count(),24);
  await page.click('#watch-next');
  await page.waitForFunction(()=>document.querySelector('#watch-hits').textContent==='Pg 2');
  assert((await matches.locator('article').last().textContent()).includes('47'));
  await page.click('#watch-prev');
  await page.waitForFunction(()=>document.querySelector('#watch-hits').textContent==='Pg 1');
  await page.fill('#watch-query','missing from all output');
  await page.click('#watch-full');
  await matches.filter({hasText:'No matches in the saved log.'}).waitFor();
  await page.click('#watch-end-search');
  // Hold a search across a selection change. Its reply must never replace
  // the new job's live output, even when the HTTP server has already replied.
  const blocked = Promise.withResolvers(), release = Promise.withResolvers();
  await page.route('**/log/search',async route=>{
    const response = await route.fetch();
    blocked.resolve();
    await release.promise;
    await route.fulfill({response}).catch(()=>{});
  },{times:1});
  await page.click('#watch-find');
  await page.fill('#watch-query','early failure');
  await page.click('#watch-full');
  await blocked.promise;
  await page.locator('#rows .row').filter({hasText:'other job'}).click();
  release.resolve();
  await line('other job');
  assert(await matches.isHidden());
  assert.equal(await page.evaluate(()=>fullSearch),null);
  await page.locator('[data-run="'+id+'"]').click();
  await line('FAILED');
  await page.click('#watch-auto');
  await page.click('#watch-size');
  await page.getByRole('button',{name:'Shrink output'}).click();
  gate('finish');
  assert.equal((await first)[0],17);
  await line('other job');
  assert(!(await log.textContent()).includes('FAILED'));
  await page.locator('[data-run="'+id+'"]').click();
  await line('FINAL');
  assert.equal(await page.locator('#watch-auto').getAttribute('aria-pressed'),'false');
  await page.setViewportSize({width:320,height:720});
  await log.scrollIntoViewIfNeeded();
  assert(await page.evaluate(()=>document.documentElement.scrollWidth===320));
  await page.click('#watch-find');
  await page.fill('#watch-query','early failure');
  await page.click('#watch-full');
  await matches.locator('mark').waitFor();
  assert(await page.evaluate(()=>document.documentElement.scrollWidth===320));
  await page.click('#watch-close');
  assert(await matches.isHidden());
  assert(await log.isHidden());
  await page.click('#show-log');
  await line('other job');
  const found = page.locator('#log-matches');
  const scan = async query => {
    await page.fill('#log-literal',query);
    await page.press('#log-literal','Enter');
    await page.locator('#log-progress').filter({hasText:'Search again to refresh'}).waitFor();
  };
  // A successful retry can mention "failed". Filter by recorded outcome,
  // then check that both the pane and full search use only those rows.
  await page.click('[data-filter=failed]');
  await line('FINAL');
  assert.equal(await page.locator('#tabs [data-filter=failed] small').textContent(),'1');
  assert.equal(await page.locator('#rows [data-run]').count(),1);
  assert.equal(await page.evaluate(()=>watching.run.id),id);
  assert.equal(await page.locator('dialog[open]').count(),0);
  const failureTail = JSON.parse(execFileSync(xt,['logs','--recent','1','--failed','-n','1','--json'],opts));
  assert.equal(failureTail.run,id);
  assert.equal(failureTail.text,'FINAL');
  await page.click('#search-logs');
  await scan('failed');
  assert.deepEqual(await found.locator('mark').allTextContents(),['FAILED']);
  for (const width of [320,390,768,1280]) {
    await page.setViewportSize({width,height:800});
    assert(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth));
    assert(await page.locator('#tabs').evaluate(el=>el.scrollWidth<=el.clientWidth));
  }
  await page.setViewportSize({width:320,height:720});
  await page.click('[data-filter=all]');
  assert(await found.isHidden());
  const preview = page.waitForResponse(r=>r.url().endsWith('/log/search') && r.request().postDataJSON().limit===1);
  await scan('failed');
  const sample = await preview;
  assert.equal(new URL(sample.url()).search,'');
  if (validate.LogSearch) assert(validate.LogSearch(sample.request().postDataJSON()));
  assert.deepEqual(await found.locator('mark').allTextContents(),['failed','FAILED']);
  assert.equal(await found.locator('script').count(),0);
  assert(await page.evaluate(()=>document.documentElement.scrollWidth===320));
  assert.equal(await page.textContent('#watch-follow'),'Pause');
  gate('other');
  assert.equal((await next)[0],0);
  await line('done');
  const hit = JSON.parse(execFileSync(xt,['logs',id,'--search','failed','-i','--json'],opts));
  assert.equal(hit.run,id);
  // Opening a result pins the original run, even past the first MiB.
  await found.locator('button').last().click();
  await matches.locator('mark').filter({hasText:'FAILED'}).waitFor();
  assert.equal(await page.evaluate(()=>watching.run.id),id);
  const offset = await page.evaluate(()=>fullSearch.pages[0]);
  assert(offset > 1024 * 1024 && offset >= hit.offset && offset < hit.next);
  assert.equal(await found.locator('button').count(),2);
  await page.setViewportSize({width:1280,height:820});
  if(process.env.XT_TEST_SCREENSHOTS) await page.screenshot({path:join(process.env.XT_TEST_SCREENSHOTS,'search-logs.png')});
  await found.locator('button').first().click();
  await matches.locator('mark').filter({hasText:/^failed$/}).waitFor();
  await page.click('#watch-end-search');
  await line('done');
  // A filter change cancels a slow search. A stale response cannot populate
  // the replacement results, or change the job playing in the output pane.
  const started = Promise.withResolvers(), unblock = Promise.withResolvers();
  await page.route('**/log/search',async route=>{
    const response = await route.fetch();
    started.resolve();
    await unblock.promise;
    await route.fulfill({response}).catch(()=>{});
  },{times:1});
  await page.click('#log-scan');
  await started.promise;
  await page.fill('#find','other job');
  unblock.resolve();
  assert(await found.isHidden());
  await scan('failed');
  assert.deepEqual(await found.locator('mark').allTextContents(),['failed']);
  assert.match(await page.textContent('#log-progress'),/1 matching log of 1/);
  const paused = Promise.withResolvers(), proceed = Promise.withResolvers();
  await page.route('**/log/search',async route=>{
    paused.resolve();
    await proceed.promise;
    await route.abort().catch(()=>{});
  },{times:1});
  await page.click('#log-scan');
  await paused.promise;
  await page.click('#log-stop');
  proceed.resolve();
  await page.locator('#log-progress').filter({hasText:'Stopped'}).waitFor();
  await line('done');
  await scan('no such entry');
  assert.match(await page.textContent('#log-progress'),/0 matching logs of 1/);
  await page.fill('#find','');
  await page.press('#log-literal','Escape');
  assert(await page.isVisible('#rows'));
  assert.equal(await page.locator('#rows .row').count(),2);
  assert.equal(execFileSync(xt,['logs',id,'--from',String(hit.next)],opts).toString(),'FINAL');
  if (shims) {
    await page.setViewportSize({width:1280,height:820});
    const repo = join(root,'fixture');
    mkdirSync(repo);
    execFileSync('/usr/bin/git',['init','-q',repo],opts);
    writeFileSync(join(root,'cargo'),'#!/bin/sh\necho shared-start\n'+wait('shared')+' echo shared-end >&2\nexit 19\n',{mode:0o700});
    execFileSync(xt,['setup','shims'],opts);
    const dir = join(env.XT_STATE_DIR,'shims');
    const caller = (extra={},action='test') => {
      // Node's stdio pipes can be duplex sockets. Use actual one-way
      // pipes on both descriptors, as required by the sharing policy.
      const job = spawn('/bin/bash',['-c','exec cargo "$1" > >(cat) 2> >(cat >&2)','fixture',action],{...opts,cwd:repo,env:{...env,...extra,PATH:dir+':'+root+':'+env.PATH}});
      job.stdout.resume();
      job.stderr.resume();
      const ended = once(job,'close');
      jobs.push({job,ended});
      return ended;
    };
    // Cold commands in the same class must run alone until measured.
    const noLog = caller({XT_NO_MERGE:'1'},'check');
    const off = await (await page.waitForFunction(()=>latest.runs.find(r=>r.shim_capture==='off' && r.state==='running'))).jsonValue();
    await page.locator('[data-run="'+off.id+'"]').click();
    await line('capture was off');
    assert(await page.isDisabled('#watch-find'));
    await page.click('#watch-capture');
    await page.locator('#capture-save').waitFor();
    assert((await page.textContent('#capture-impact')).includes('secrets'));
    await page.setViewportSize({width:390,height:844});
    assert(await page.locator('#shim-dialog').evaluate(e=>e.scrollWidth<=e.clientWidth+1));
    if(process.env.XT_TEST_SCREENSHOTS) await page.screenshot({path:join(process.env.XT_TEST_SCREENSHOTS,'capture-review-phone.png')});
    await page.click('#capture-save');
    await page.locator('#shim-status').filter({hasText:'capture enabled'}).waitFor();
    await page.click('#shim-close');
    await line('capture was off');
    await page.setViewportSize({width:1280,height:820});
    await page.click('#watch-auto');
    const original = caller();
    await line('shared-start').catch(async error=>{
      console.error(await page.evaluate(()=>({autoWatch,active:watching?.run.id,runs:latest.runs.map(r=>[r.id,r.shim_capture,r.state,r.summary])})));
      throw error;
    });
    assert.equal(await page.evaluate(()=>watching.run.shim_capture),'requested');
    assert(await page.isEnabled('#watch-find'));
    assert.equal(await page.evaluate(id=>latest.runs.find(r=>r.id===id).state,off.id),'running');
    const joined = caller();
    const follower = await page.waitForFunction(()=>latest.runs.find(r=>r.joined_to));
    const row = await follower.jsonValue();
    await page.locator('[data-run="'+row.id+'"]').click();
    await line('shared-start');
    assert((await page.textContent('#watch-info')).includes('Output from '+row.joined_to));
    gate('shared');
    assert.equal((await original)[0],19);
    assert.equal((await noLog)[0],19);
    assert.equal((await joined)[0],19);
    await line('shared-end');
    await page.click('#watch-find');
    await page.fill('#watch-query','shared-start');
    await page.click('#watch-full');
    assert.equal(await matches.locator('mark').textContent(),'shared-start');
    const result = JSON.parse(execFileSync(xt,['logs','--recent','10','--search','shared-start','--json'],opts));
    assert.equal(result.run,row.joined_to);
    await page.click('#watch-end-search');
    assert.equal((await caller({XT_NO_LOG:'1'}))[0],19);
    const skip = await (await page.waitForFunction(()=>latest.runs.find(r=>r.shim_capture==='opted_out'))).jsonValue();
    await page.locator('[data-run="'+skip.id+'"]').click();
    await line('XT_NO_LOG');
    assert(await page.isHidden('#watch-capture'));
    await page.click('#search-logs');
    await scan('shared-start');
    assert.equal(await found.locator('mark').count(),1);
    assert.match(await page.textContent('#log-progress'),/2 unavailable/);
    await found.locator('button').click();
    await matches.locator('mark').filter({hasText:'shared-start'}).waitFor();
    assert.equal(await page.evaluate(()=>watching.source),row.joined_to);
    await page.click('#log-dismiss');
    await page.click('#watch-end-search');
    await page.click('#tab-settings');
    await page.click('#review-shims');
    await page.click('#shim-capture summary');
    await page.click('#capture-save');
    await page.locator('#shim-status').filter({hasText:'capture disabled'}).waitFor();
    await page.click('#shim-close');
    assert.equal(JSON.parse(execFileSync(xt,['shims','status','--json'],opts)).save_output,false);
    await page.locator('[data-run="'+row.id+'"]').click();
    await line('shared-end');
    console.log('Capture review, live selection, opt-out, shared search and retained output verified.');
  }
  assert.deepEqual(errors,[]);
  console.log('Full search, pagination, selection changes, concurrent output, pause, split UTF-8, auto selection, mobile, final flush and CLI cursor verified.');
} finally {
  if(shims) gate('shared');
  for (const {job} of jobs) if(job.exitCode==null) job.kill();
  await Promise.all(jobs.map(j=>j.ended));
  if(browser) await browser.close();
  if(ui.exitCode==null) { const closed=once(ui,'close');ui.kill();await closed; }
  if(shims) execFileSync(xt,['daemon','stop'],opts);
  rmSync(root,{recursive:true,force:true});
}
