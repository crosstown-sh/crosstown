// Run from the checkout with the same optional dependencies as standalone-console.mjs.
import { createHash, generateKeyPairSync, sign } from 'node:crypto';
import { fileURLToPath } from 'node:url';
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import { appendFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { xt, tray } from './common/ui-binaries.mjs';

const require = createRequire(import.meta.url);
const { chromium } = require('playwright');
const Ajv = require('ajv/dist/2020.js');
const { components } = require('../docs/local-api.json');
const ajv = new Ajv({strict:false});
const validate = (schema, data) => {
  const check = ajv.compile({components,$ref:'#/components/schemas/'+schema});
  assert(check(data),JSON.stringify(check.errors));
};
const root = realpathSync(mkdtempSync(join(tmpdir(),'xt-setup-')));
const config = join(root,"team's $sandbox.toml");
const env = { HOME:root, PATH:root+':/usr/bin:/bin', TMPDIR:root, XT_CONFIG:config, XT_STATE_DIR:join(root,'state'),
  XT_TAILSCALE_FALLBACKS:'' };
const errors = [];
let ui, browser;
async function launch(flag) {
  ui = spawn(xt,['ui',flag],{cwd:root,env,stdio:['ignore','pipe','pipe']});
  const url = await new Promise((resolve,reject) => {
    ui.stdout.once('data',data => resolve(data.toString().trim()));
    ui.once('exit',() => reject(Error('console exited during startup')));
    ui.once('error',reject);
  });
  if (flag === '--demo') {
    const deep = await browser.newPage();
    deep.setDefaultTimeout(9000);
    await deep.goto(url+'/demo-0');
    await deep.locator('#detail[open] #command:not(:empty)').waitFor();
    assert.equal(await deep.textContent('#runid'),'demo-0');
    assert.equal(new URL(deep.url()).hash,'');
    assert(await deep.isHidden('#approval'));
    await deep.click('#close');
    await deep.click('#search-logs');
    await deep.fill('#log-literal','test');
    await deep.press('#log-literal','Enter');
    await deep.locator('#log-progress').filter({hasText:'3 matching logs of 6'}).waitFor();
    await deep.locator('#log-matches button').filter({hasText:'cargo test --lib'}).click();
    await deep.locator('#watch-results').filter({hasText:'FAILED'}).waitFor();
    await deep.locator('#log-matches [aria-pressed=true]').filter({hasText:'cargo test --lib'}).waitFor();
    await deep.setViewportSize({width:1320,height:860});
    await capture(deep,'workspace-log-search');
    await deep.setViewportSize({width:320,height:760});
    await capture(deep,'workspace-log-search-phone');
    await deep.close();
  }
  const page = await browser.newPage({viewport:{width:1320,height:860}});
  page.setDefaultTimeout(9000);
  page.on('pageerror',err => errors.push(err.message));
  await page.goto(url,{waitUntil:'domcontentloaded'});
  await page.locator('#connection.live').waitFor();
  return page;
}
async function stop() {
  if (ui && ui.exitCode == null && ui.signalCode == null) {
    const closed = once(ui,'exit');
    ui.kill();
    await closed;
  }
}
// Each console has its own port and key. A tab keeps its key across reloads,
// says when it has none or its console has gone, shows a broken configuration
// and lets go of its streams while hidden.
const sessionConsoles = [];
async function sessionStates() {
  const file = join(root,'session.toml');
  const good = '[targets.here]\nkind = "local"\nslots = 1\n';
  writeFileSync(file,good);
  const sessionEnv = {...env, XT_CONFIG:file};
  async function start(...args) {
    const proc = spawn(xt,['ui',...args],{cwd:root,env:sessionEnv,stdio:['ignore','pipe','pipe']});
    sessionConsoles.push(proc);
    const url = await new Promise((resolve,reject) => {
      proc.stdout.once('data',data => resolve(data.toString().trim()));
      proc.once('exit',() => reject(Error('console exited during startup')));
    });
    return {proc,url,origin:new URL(url).origin,key:new URL(url).hash.slice(1)};
  }
  const open = async () => {
    const page = await browser.newPage({viewport:{width:1320,height:860}});
    page.setDefaultTimeout(9000);
    page.on('pageerror',err => errors.push(err.message));
    return page;
  };
  const stored = page => page.evaluate(() => sessionStorage.getItem('crosstown-key'));
  const state = async page => ({title:await page.textContent('#halt-title'),label:await page.textContent('#connection')});

  // An admin console reports its idle limit and ends after it without use.
  const admin = await start('--approvals','--idle-timeout','4','--lifetime','600');
  const quiet = await open();
  const uses = [];
  quiet.on('response',r => { if (r.url().endsWith('/v1/activity')) uses.push(r.request().method() + ' ' + r.status()); });
  await quiet.goto(admin.url);
  await quiet.locator('#connection.live').waitFor();
  await quiet.locator('#expiry').getByText('Ends within a minute if idle').waitFor();
  await quiet.waitForFunction(() => latest.expiry.idle_seconds === 4);
  assert.deepEqual(uses,['POST 200']);
  await quiet.locator('#halt[open]').waitFor({timeout:20000});
  assert.deepEqual(await state(quiet),{title:'This admin session ended after 4 seconds without use',label:'Ended'});
  assert.equal(admin.proc.exitCode,0);
  assert(await quiet.isHidden('#expiry'));
  assert.match(await quiet.textContent('#halt-steps'),/Review on a spending notification again for a new session/);
  await quiet.close();

  const ui = await start();
  const page = await open();
  const streams = [];
  page.on('request',r => {
    const path = new URL(r.url()).pathname;
    if (path === '/v1/events' || path.endsWith('/log')) streams.push({url:r.url(),path,ended:null,request:r});
  });
  const ended = (r,how) => { const s = streams.find(s => s.request === r); if (s) s.ended = how; };
  page.on('requestfailed',r => ended(r,r.failure()?.errorText || 'failed'));
  page.on('requestfinished',r => ended(r,'finished'));
  await page.goto(ui.url);
  await page.locator('#connection.live').waitFor();
  assert.equal(new URL(page.url()).hash,'');
  assert.equal(await stored(page),ui.key);
  await page.reload();
  await page.locator('#connection.live').waitFor();
  assert(await page.isHidden('#halt'));
  assert.equal(await stored(page),ui.key);
  assert.equal(await page.evaluate(() => latest.targets[0].name),'here');

  // A new tab has no key. A refused key is forgotten.
  const bare = await open();
  const asked = [];
  bare.on('request',r => { if (r.url().includes('/v1/')) asked.push(r.url()); });
  await bare.goto(ui.origin + '/');
  await bare.locator('#halt[open]').waitFor();
  assert.deepEqual(await state(bare),{title:'Open the workspace from its private link',label:'Locked'});
  assert.match(await bare.textContent('#halt-steps'),/Choose Open workspace… for a tab with its key\..*Open the link printed by xt ui/s);
  assert.deepEqual(asked,[]);
  await bare.setViewportSize({width:320,height:720});
  await capture(bare,'workspace-no-key-phone');
  // Pasting a link into this tab changes only its fragment.
  const refused = bare.waitForResponse(r => r.url().endsWith('/v1/events'));
  await bare.goto(ui.origin + '/#' + 'ab'.repeat(32));
  assert.equal((await refused).status(),403);
  await bare.locator('#halt[open]').waitFor();
  await bare.waitForFunction(() => sessionStorage.getItem('crosstown-key') === null);
  assert.deepEqual(await state(bare),{title:'Open the workspace from its private link',label:'Locked'});
  assert.equal(new URL(bare.url()).hash,'');
  await bare.close();

  // A hidden tab releases the event and output streams, then resumes both.
  const job = spawn(xt,['run','-t','here','--','/bin/sh','-c','i=0; while [ $i -lt 400 ]; do echo line $i; i=$((i+1)); sleep 0.1; done'],
    {cwd:root,env:sessionEnv,stdio:'ignore'});
  sessionConsoles.push(job);
  await page.locator('#watch-text').getByText('line 3').waitFor({timeout:15000});
  const live = streams.filter(s => !s.ended);
  assert(live.some(s => s.path === '/v1/events') && live.some(s => s.path.endsWith('/log')), JSON.stringify(live.map(s => s.path)));
  const seen = streams.length;
  const visibility = hidden => page.evaluate(hidden => {
    if (hidden) {
      Object.defineProperty(document,'hidden',{configurable:true,get:() => true});
      Object.defineProperty(document,'visibilityState',{configurable:true,get:() => 'hidden'});
    } else {
      delete document.hidden;
      delete document.visibilityState;
    }
    document.dispatchEvent(new Event('visibilitychange'));
  },hidden);
  await visibility(true);
  await page.waitForTimeout(2000);
  assert(live.every(s => !s.ended), 'released within the grace period');
  await page.waitForFunction(() => document.getElementById('connection').textContent === 'Paused',null,{timeout:8000});
  await page.waitForTimeout(300);
  assert.deepEqual(live.filter(s => !s.ended).map(s => s.path),[]);
  const kept = await page.textContent('#watch-text');
  await page.waitForTimeout(1500);
  assert.equal(streams.length,seen,'no new streams while hidden');
  await visibility(false);
  await page.locator('#connection.live').waitFor();
  const resumed = streams.slice(seen);
  assert(resumed.some(s => s.path === '/v1/events'));
  const log = resumed.find(s => s.path.endsWith('/log'));
  assert(Number(new URL(log.url).searchParams.get('from')) > 0, log.url);
  await page.waitForFunction(text => document.getElementById('watch-text').textContent.length > text.length,kept);
  assert((await page.textContent('#watch-text')).startsWith(kept.slice(0,40)));
  job.kill();

  // A broken configuration replaces the workspace until the file is fixed.
  writeFileSync(file,'[targets.here]\nkind = local-SECRETVALUE\nslots = 1\n');
  await page.locator('#halt[open]').waitFor();
  assert.deepEqual(await state(page),{title:'The configuration can\'t be read',label:'Config error'});
  assert.match(await page.textContent('#halt-text'),/can't use session\.toml/);
  const detail = await page.textContent('#halt-detail');
  assert.match(detail,/^Line 2, column 8: /);
  assert(!detail.includes('SECRETVALUE') && !detail.includes(root), detail);
  await capture(page,'workspace-config-error');
  writeFileSync(file,good);
  await page.locator('#halt').waitFor({state:'hidden'});
  await page.locator('#connection.live').waitFor();

  // A brief failure only reconnects. Repeated network errors end the page.
  const closed = once(ui.proc,'exit');
  ui.proc.kill();
  await closed;
  await page.locator('#connection').getByText('Reconnecting').waitFor();
  assert(await page.isHidden('#halt'));
  await page.locator('#halt[open]').waitFor({timeout:15000});
  assert.deepEqual(await state(page),{title:'This console has ended',label:'Ended'});
  assert(await page.isVisible('#halt-retry'));
  await page.setViewportSize({width:320,height:720});
  await capture(page,'workspace-ended-phone');
  await page.click('#halt-retry');
  await page.locator('#halt-retry:not([disabled])').waitFor();
  assert.equal(await stored(page),ui.key,'an ended console keeps the key for a retry');
  await page.close();
  console.log('Reload, missing and refused keys, hidden-tab release, configuration errors, console end and admin idle end verified.');
}
async function capture(page, name) {
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth),page.viewportSize().width);
  assert(!await page.evaluate(() => Array.from(document.querySelectorAll('dialog[open],main,aside,nav,#timeline'))
    .some(el => el.scrollWidth > el.clientWidth + 1)));
  if (process.env.XT_TEST_SCREENSHOTS) await page.screenshot({path:join(process.env.XT_TEST_SCREENSHOTS,name+'.png')});
}
try {
  browser = await chromium.launch({headless:true,executablePath:process.env.XT_TEST_CHROMIUM});
  const demo = await launch('--demo');
  await demo.locator('.brand .signal').evaluate(async img => { await img.decode(); });
  assert.equal(await demo.locator('link[rel="icon"]').getAttribute('href'), '/crosstown.svg');
  const logo = await demo.request.get(new URL('/crosstown.svg',demo.url()).href);
  assert.match(logo.headers()['content-type'], /^image\/svg\+xml/);
  assert.deepEqual(await logo.body(),readFileSync(new URL('../assets/Crosstown.icon/Assets/signal.svg', import.meta.url)));
  const rows = demo.locator('#rows .row');
  assert.equal(await rows.count(),6);
  assert(await demo.isDisabled('#add-target'));
  assert.match(await demo.textContent('#add-unlock'),/^To add targets in your own workspace, run xt ui --connections\.$/);
  assert(await demo.isDisabled('#new-work'));
  assert.equal(await demo.textContent('#new-work-unlock'),'Needs xt ui --submit');
  await demo.click('#tab-settings');
  assert(await demo.isDisabled('#review-shims'));
  assert.match(await demo.textContent('#shim-unlock'),/xt ui --onboard/);
  await demo.click('#tab-targets');
  await capture(demo,'workspace');
  await demo.evaluate(() => {
    const totals = {ocpu_hours:3000,gb_hours:18000};
    const balance = {source:'usage_api',currency:'GBP',budget:38,remaining:36.5,estimated_charge:1,
      held:0.5,gross:21,allowance:totals,free_used:{ocpu_hours:3000,gb_hours:2000},outside:{ocpu_hours:2,gb_hours:4}};
    renderCompute({month:'2026-12',oracle:{pilot:balance}});
    const card = document.getElementById('compute');
    for (const expected of ['36.50 of 38.00 left','GBP','3,000 of 3,000 free OCPU-h','2,000 of 18,000 free GB-h','2 outside','4 outside']) {
      if (!card.textContent.includes(expected)) throw Error('Missing allowance detail ' + expected);
    }
    if (card.querySelector('progress').value !== 1.5) throw Error('Reservations missing');
    renderCompute({month:'2026-12',oracle:{pilot:{...balance,source:'list_price'}}});
    if (!card.textContent.includes('no free credit') || card.textContent.includes('free GB-h used')) throw Error('Stale credit');
    if (!card.textContent.includes('Fallback estimate') || card.textContent.includes('Estimated charge') ||
        card.querySelector('code')?.textContent !== 'xt usage --refresh pilot') throw Error('Missing refresh instructions');
    renderCompute({month:'2026-12',oracle:{pilot:balance}});
    if (card.querySelector('code') || card.textContent.includes('Fallback estimate')) throw Error('Stale refresh guidance');
    renderCompute(null);
    if (!card.hidden || card.querySelector('.item')) throw Error('Compute card left behind');
  });
  const capabilities = demo.locator('.capabilities summary[data-target="here"]');
  await capabilities.press('Enter');
  const sources = demo.locator('#machines .capabilities[open]');
  await sources.getByText('pool=studio',{exact:true}).waitFor();
  assert.deepEqual(await sources.locator('dt').allTextContents(), [
    'Provider tags', 'Target tags', 'Platform', 'Measured · 12s ago', 'Features'
  ]);
  const groups = await sources.locator('dd').evaluateAll(rows => rows.map(r => Array.from(r.children,c => c.textContent)));
  assert.deepEqual(groups[0],['pool=studio']);
  assert.deepEqual(groups[1],['interactive']);
  assert(groups[3].includes('node=22.16.0'));
  assert(groups[4].includes('trust:own') && groups[4].includes('cap:software'));
  assert(await demo.evaluate(() => {
    paint(latest);
    return document.activeElement.matches('.capabilities[open] summary[data-target="here"]');
  }));
  await capture(demo,'capabilities');
  await demo.setViewportSize({width:320,height:720});
  await capabilities.scrollIntoViewIfNeeded();
  await capture(demo,'capabilities-phone');
  await capabilities.press('Enter');
  await demo.setViewportSize({width:1320,height:860});
  const availability = await demo.evaluate(() => {
    const saved = latest;
    const example = structuredClone(saved);
    const remote = example.targets[1];
    if (!remote.capabilities.features.includes('signed_worker')) throw Error('missing worker capability');
    const project = targetCard({...remote, kind:'github', project_repository:'sample/demo', startup:{samples:4,seconds:12,source:'local run history'}});
    if (!project.textContent.includes('Project · sample/demo') || !project.textContent.includes('median of 4 runs')) throw Error('missing project or measured startup estimate');
    remote.free_slots = [];
    remote.reading = null;
    paint(example);
    const item = () => document.querySelector('#machines .item:last-child');
    const unknown = item().innerText.includes('Availability unknown') && item().querySelectorAll('.slots .unknown').length;
    remote.reading = {worker_queue:{waiting:5,offered:[2],roster_revision:'7',minimum_runtime:'container'}};
    remote.free_slots = [3];
    paint(example);
    const announced = item().innerText.includes('5 waiting · 1 being handed over') && item().innerText.includes('Worker minimum runtime · container');
    const label = () => item().querySelector('.signing').textContent;
    const matched = label().includes('Worker is on this computer’s signed list (revision 7)') && item().textContent.includes(remote.worker_device);
    const styles = Array.from(item().querySelectorAll('.slots i'),i => i.className);
    const fresh = item().querySelector('.sync').textContent.includes('Worker had list revision 7 at its last check') &&
      !item().querySelector('.sync.attention');
    remote.reading.worker_queue.draining = true;
    remote.reading.slots = [{slot:1,busy:true}];
    remote.free_slots = [];
    paint(example);
    const drained = item().innerText.includes('Draining') && item().innerText.includes('New tickets are closed') &&
      item().querySelectorAll('.slots .closed').length === 1 && item().querySelectorAll('.slots .offered').length === 1 &&
      document.querySelector('#by-target').innerText.includes('Draining');
    example.roster.revision = '8';
    paint(example);
    const stale = item().querySelector('.sync.attention').textContent.includes('Check again');
    example.roster.devices = [example.roster.device];
    paint(example);
    const missing = label().includes('isn’t on this computer’s signed list');
    example.roster = {status:'invalid'};
    paint(example);
    const unavailable = label().includes('Can’t read this computer’s signed list') && !item().textContent.includes(remote.worker_device);
    paint(saved);
    return {unknown,drained,announced,styles,matched,missing,unavailable,fresh,stale};
  });
  assert.deepEqual(availability,{unknown:3,drained:true,announced:true,styles:['busy','offered',''],matched:true,missing:true,unavailable:true,fresh:true,stale:true});
  const signed = demo.locator('.capabilities summary[data-target="box"]');
  await signed.press('Enter');
  const publicKey = demo.locator('#machines').getByText('cc'.repeat(32),{exact:true});
  await publicKey.scrollIntoViewIfNeeded();
  await capture(demo,'signed-worker');
  await demo.setViewportSize({width:320,height:720});
  await publicKey.scrollIntoViewIfNeeded();
  await capture(demo,'signed-worker-phone');
  await signed.press('Enter');
  await demo.setViewportSize({width:1320,height:860});
  const caller = demo.locator('#by-caller');
  await caller.selectOption('11'.repeat(32));
  assert.equal(await rows.count(),2);
  assert.equal(await demo.textContent('[data-filter="queued"] small'),'1');
  await demo.click('[data-machine="here"]');
  assert.equal(await rows.count(),1);
  await demo.click('#clear-target');
  await caller.selectOption('unsigned');
  assert.equal(await rows.count(),1);
  assert.match(await rows.first().textContent(),/cargo test --lib/);
  await caller.selectOption('other');
  assert.equal(await rows.count(),1);
  assert.match(await rows.first().textContent(),/swift test/);
  await caller.selectOption('');
  await demo.fill('#find','frontEND');
  assert.equal(await rows.count(),2);
  await demo.fill('#find','');
  // A synthetic snapshot may contain reissued names under different grants.
  // Exercise selection persistence, reordering and removal in one render turn.
  const burst = await demo.evaluate(() => {
    const app = latest;
    const runs = Array.from({length:36}, (_,i) => ({
      ...app.runs[0], id:'burst-'+i,
      principal:{...app.runs[0].principal, key:i.toString(16).padStart(8,'0')+'0'.repeat(56)}
    }));
    const menu = document.getElementById('by-caller');
    paint({...app,runs});
    const labels = new Set(Array.from(menu.options,o => o.text));
    menu.value = runs[17].principal.key;
    menu.dispatchEvent(new Event('change'));
    const active = () => Array.from(document.querySelectorAll('#rows .row'),r => r.dataset.run);
    const before = active();
    paint({...app,runs:runs.slice().reverse()});
    const after = active();
    paint(app);
    return {options:labels.size,before,after,reset:menu.value,restored:active().length};
  });
  assert.deepEqual(burst,{options:37,before:['burst-17'],after:['burst-17'],reset:'',restored:6});
  for (const width of [320, 768, 992, 1152]) {
    await demo.setViewportSize({width,height:740});
    await capture(demo,'workspace-'+width);
  }
  await demo.setViewportSize({width:1320,height:860});
  await demo.click('[data-machine="box"]');
  assert.equal(await rows.count(),2);
  await demo.click('button[data-filter="running"] svg');
  assert.equal(await rows.count(),1);
  await demo.click('#clear-target');
  assert.equal(await rows.count(),2);
  await demo.keyboard.press('/');
  await demo.keyboard.type('pnpm');
  assert.equal(await rows.count(),1);
  await demo.fill('#find','');
  await demo.click('[data-filter="all"]');
  await demo.setViewportSize({width:390,height:844});
  await capture(demo,'workspace-phone');
  await caller.selectOption('22'.repeat(32));
  assert.equal(await rows.count(),2);
  await demo.selectOption('#mobile-target','here');
  assert.equal(await rows.count(),1);
  await caller.selectOption('');
  assert.equal(await rows.count(),2);
  await demo.selectOption('#mobile-target','');
  await demo.click('[data-filter="finished"]');
  assert.equal(await rows.count(),2);
  await rows.first().click();
  await demo.locator('#watch-text').filter({hasText:'Type check passed'}).waitFor().catch(async error => {
    console.error(errors, await demo.evaluate(() => ({selected:watching?.run.id, text:pane.innerText, hidden:pane.hidden})));
    throw error;
  });
  assert(!await demo.isVisible('#detail'));
  await demo.click('#watch-details');
  await demo.locator('#command').filter({hasText:'npm'}).waitFor();
  assert.match(await demo.textContent('#summary'),/frontend · 22222222/);
  await capture(demo,'workspace-detail');
  await demo.close();
  await stop();
  await sessionStates();

  mkdirSync(join(root,'.ssh'));
  writeFileSync(join(root,'.ssh/config'),'Host west east\nHost *\n  ProxyCommand touch executed\n');
  // Four machines can be added; a phone and an offline box are skipped.
  const peer = (name, os, more = {}) => ({HostName:name,DNSName:name+'.tail.example.',OS:os,Online:true,...more});
  writeFileSync(join(root,'tailnet.json'),JSON.stringify({BackendState:'Running',Self:peer('here','macOS'),Peer:{
    1:peer('worker','linux',{Tags:['tag:crosstown','tag:gpu']}),2:peer('builder','linux',{Tags:['tag:crosstown']}),
    3:peer('studio','macOS'),4:peer('mini','macOS'),5:peer('phone','iOS'),
    6:peer('nas','linux',{Online:false,LastSeen:'2026-12-01T10:00:00Z'})}}));
  writeFileSync(join(root,'tailscale'),'#!/bin/sh\nexec /bin/cat "$HOME/tailnet.json"\n',{mode:0o700});
  // Checks answer from here: the trial never reaches a real machine.
  writeFileSync(join(root,'ssh'),`#!/bin/sh
echo "$*" >> "$HOME/ssh-calls"
case "$*" in
  *studio*|*mini*|*east*) printf 'Darwin arm64\\n10\\n34359738368\\n/Users/ci\\n' ;;
  *) printf 'Linux aarch64\\n8\\n17179869184\\n/home/ci\\n' ;;
esac
`,{mode:0o700});
  const page = await launch('--onboard');
  // A first run lists the tailnet beside This computer, without SSH.
  const firstList = page.waitForResponse(r => r.url().endsWith('/v1/onboarding/machines'));
  await page.locator('#first-tailnet-title').filter({hasText:'Crosstown found 4 machines on your tailnet. Add them?'}).waitFor();
  const listed = await firstList;
  assert.deepEqual(listed.request().postDataJSON(),{source:'tailnet',check:false});
  validate('Machines',await listed.json());
  await page.locator('#first-machines label').first().waitFor();
  const firstChoice = name => page.locator('#first-machines').getByRole('checkbox',{name:new RegExp('^'+name)});
  assert.deepEqual(await page.locator('#first-machines label > span:first-of-type').allTextContents(),['builder','mini','studio','worker']);
  assert(await firstChoice('worker').isChecked() && await firstChoice('builder').isChecked());
  assert(!await firstChoice('studio').isChecked());
  assert.match(await page.textContent('#first-tailnet-status'),/tagged tag:crosstown are selected/);
  assert(!existsSync(join(root,'ssh-calls')),'listing never connects');
  await capture(page,'first-run');
  await page.setViewportSize({width:1400,height:900});
  await capture(page,'first-run-tailnet');
  await page.setViewportSize({width:390,height:844});
  await capture(page,'first-run-tailnet-phone');
  // Check and add opens the finder with the same choice; the review lists every target.
  await firstChoice('builder').uncheck();
  await firstChoice('studio').check();
  const firstCheck = page.waitForResponse(r => r.url().endsWith('/v1/onboarding/machines'));
  await page.click('#first-tailnet-add');
  await page.locator('#connect-dialog[open]').waitFor();
  assert.equal(await page.textContent('#connect-title'),'Tailscale');
  const checked = await (await firstCheck).json();
  validate('Machines',checked);
  assert.deepEqual(checked.machines.filter(m => m.check).map(m => [m.device,m.check.status]),
    [['builder','reachable'],['mini','reachable'],['studio','reachable'],['worker','reachable']]);
  const finderChoice = name => page.locator('#connect-fields .machine').getByRole('checkbox',{name:new RegExp('^'+name+' · ')});
  await finderChoice('worker').waitFor();
  assert(await finderChoice('worker').isChecked() && await finderChoice('studio').isChecked());
  assert(!await finderChoice('builder').isChecked() && !await finderChoice('mini').isChecked());
  assert.equal(await page.getByLabel('Slots for worker').inputValue(),'2');
  await capture(page,'first-run-finder-phone');
  await page.click('#connect-close');
  await page.setViewportSize({width:1320,height:860});
  await page.click('#connections-nav');
  await page.locator('#first-tailnet').waitFor();
  assert(!existsSync(config));
  assert(!await page.isVisible('#new-work'));
  async function shim(button,expected=200) {
    if (button === 'review-shims') await page.click('#tab-settings');
    const pending = page.waitForResponse(r => r.url().endsWith('/v1/onboarding/shims'));
    await page.click('#'+button);
    const res = await pending;
    assert.equal(res.status(),expected);
    if (res.request().method()==='POST') validate('ShimChange',res.request().postDataJSON());
    if (!res.ok()) return;
    const view = await res.json();
    validate('ShimReview',view);
    await page.locator('#shim-list').waitFor();
    return view;
  }
  const empty = await shim('review-shims');
  assert.equal(empty.target,null);
  assert.deepEqual(empty.actions,[]);
  assert(!existsSync(config));
  await page.click('#shim-close');
  // Every way to add a target is a card in Connections, inside the workspace.
  const field = (name, screen = page) => screen.locator('#connect-fields [name=' + name + ']');
  async function addTarget(service, screen = page) {
    await screen.click('#tab-targets');
    await screen.click('#add-target');
    assert(await screen.isVisible('#connections') && await screen.isVisible('header') && await screen.isVisible('#fleet'));
    await screen.click('[data-service=' + service + ']');
    await screen.locator('#connect-dialog[open]').waitFor();
  }
  // On a new workspace, the first-run card opens This computer directly.
  await page.click('#first-add');
  await page.locator('#connect-dialog[open]').waitFor();
  assert.equal(await page.textContent('#connect-title'),'This computer');
  assert(await page.isVisible('#connections'));
  await page.click('#connect-close');
  await addTarget('toml');
  await field('name').fill('managed');
  await field('target').fill('kind="local"\ntoolchains=true');
  const managed = await submit('preview');
  assert.equal(managed.targets[0].toolchains,true);
  await page.locator('#connect-review').getByText(/owner-approved tools/).waitFor();
  assert(!existsSync(config));
  await page.click('#connect-close');
  await addTarget('local');
  await field('name').fill('here');
  await field('slots').fill('3');
  await field('placement').selectOption('automatic');
  await field('tags').fill('sandbox, sdk=17.2');
  async function submit(action, screen = page) {
    const response = screen.waitForResponse(r => r.url().endsWith('/v1/onboarding/'+action));
    await screen.click('#connect-submit');
    const reply = await response;
    assert.equal(reply.status(),200);
    validate('TargetChange',reply.request().postDataJSON());
    const result = await reply.json();
    validate('TargetReview',result);
    assert.equal(result.written,action === 'apply');
    return result;
  }
  await field('hours').fill('19:00-08:00');
  await field('idle_for').fill('10m');
  await field('power').selectOption('mains-only');
  await capture(page,'owner-settings');
  const ownerPlan = (await submit('preview')).targets[0];
  assert.equal(ownerPlan.hours,'19:00-08:00');
  assert.equal(ownerPlan.idle_for,'10m');
  assert.equal(ownerPlan.on_battery,false);
  assert(!existsSync(config));
  for (const detail of ['19:00-08:00 UTC','Idle time · 10m','Mains power only']) {
    assert((await page.textContent('#connect-review')).includes(detail));
  }
  await capture(page,'local-preview');
  await page.click('#connect-edit');
  await field('hours').fill('');
  await field('idle_for').fill('');
  await field('power').selectOption('any');
  await field('slots').fill('2');
  const plan = await submit('preview');
  for (const key of ['hours','idle_for','on_battery']) assert(!(key in plan.targets[0]));
  const saved = await submit('apply');
  assert.equal(saved.revision,plan.revision);
  assert.equal(saved.targets[0].slots,2);
  await page.locator('#machines').getByText('here',{exact:true}).waitFor();
  assert(await page.isHidden('#first'));
  const before = await shim('review-shims');
  assert.equal(before.target,'here');
  assert.deepEqual(before.actions,['install','capture_on']);
  await capture(page,'shim-review');
  appendFileSync(config,'\n[intercept]\ntools=["project-check"]\n');
  await shim('shim-install',409);
  await page.locator('#shim-reload').waitFor();
  assert(!existsSync(join(env.XT_STATE_DIR,'shims')));
  const refreshed = await shim('shim-reload');
  assert(refreshed.tools.includes('project-check'));
  await page.setViewportSize({width:390,height:844});
  const installed = await shim('shim-install');
  await page.locator('#shim-launch').waitFor();
  const script = await page.textContent('#shim-shell');
  assert.equal(script,installed.shell);
  assert.deepEqual(installed.links,installed.tools);
  await capture(page,'shim-phone');
  for (const id of ['shim-close','shim-disable']) {
    const rect = await page.locator('#'+id).boundingBox();
    assert(rect.y >= 0 && rect.y + rect.height <= page.viewportSize().height);
  }
  // Execute only the isolated console's exports, in a fresh child shell.
  // A quote and a dollar sign in XT_CONFIG exercise the copyable command.
  writeFileSync(join(root,'cargo'),'#!/bin/sh\necho "fixture $1"\nif [ "$2" = wait ]; then read -r line; echo "finished $line"; fi\nexit 17\n',{mode:0o700});
  const shell = {cwd:root,env:{PATH:env.PATH,HOME:root,TMPDIR:root},encoding:'utf8',timeout:15000};
  await page.locator('#shim-service summary').click();
  const preview = await page.textContent('#service-preview');
  assert.equal(preview,installed.service_preview);
  assert(preview.endsWith(' setup xtd --print'));
  const definition = spawnSync('/bin/sh',['-c',preview],shell);
  assert.equal(definition.status,0,definition.stderr);
  assert(definition.stdout.includes('XT_STATE_DIR') && definition.stdout.includes('--persistent'));
  assert(!existsSync(join(root,'Library','LaunchAgents')));
  assert(!existsSync(join(root,'.config','systemd','user')));
  await capture(page,'login-queue-phone');
  await page.locator('#shim-service summary').click();
  function invoke(enabled) {
    const status = spawnSync('/bin/sh',['-c',script+'\n"$1" shims status --json','check',xt],shell);
    assert.equal(status.status,0,status.stderr);
    const report = JSON.parse(status.stdout);
    validate('ShimPath',report.path);
    assert.equal(report.enabled,enabled);
    assert(report.path.first.includes('cargo'));
    const run = spawnSync('/bin/sh',['-c', script+'\ncargo test'],shell);
    assert.equal(run.status,17,run.stderr);
    assert.equal(run.stdout,'fixture test\n');
    if (enabled) assert.match(run.stderr,/running on here/);
    else assert.equal(run.stderr,'');
  }
  try {
    invoke(true);
    // Keep a real admission open across the switch. The live child
    // receives a line only after a second command has passed through.
    const running = spawn('/bin/sh',['-c',script+'\nexec cargo test wait'],shell);
    const ended = once(running,'close');
    let output = '',diagnostics = '';
    running.stdout.on('data',b => output+=b);
    running.stderr.on('data',b => diagnostics+=b);
    try {
      await Promise.race([once(running.stdout,'data'),ended]);
      assert.equal(output,'fixture test\n',diagnostics);
      const off = await shim('shim-disable');
      assert.equal(off.enabled,false);
      assert.equal(off.shell,null);
      assert(await page.isHidden('#shim-launch'));
      invoke(false);
      assert.equal(running.exitCode,null);
    } finally {
      running.stdin.end('after-toggle\n');
      await ended;
    }
    assert.equal(running.exitCode,17,diagnostics);
    assert.match(diagnostics,/running on here/);
    assert.equal(output,'fixture test\nfinished after-toggle\n');
    const on = await shim('shim-enable');
    assert.equal(on.enabled,true);
    invoke(true);
    await shim('shim-disable');
    assert(!existsSync(join(root,'.zshrc')));
    assert(!existsSync(join(root,'.bashrc')));
  } finally {
    const stopped = spawnSync(xt,['daemon','stop'],{...shell,env});
    assert.equal(stopped.status,0,stopped.stderr);
  }
  await page.click('#shim-close');
  console.log('Shell exports, stale shim review, install and on/off verified in a disposable shell.');
  await page.setViewportSize({width:390,height:844});
  await addTarget('ssh-import');
  const sshChoice = name => page.locator('#connect-fields .machine').getByRole('checkbox',{name:new RegExp('^'+name+' · ')});
  await sshChoice('west').check();
  await sshChoice('east').check();
  await field('work_dir').fill('/srv/xt');
  await capture(page,'phone-import');
  await submit('preview');
  await capture(page,'phone-review');
  appendFileSync(config,'\n# changed during review\n');
  await page.click('#connect-submit');
  await page.locator('#connect-error').filter({hasText:'out of date'}).waitFor();
  assert(!readFileSync(config,'utf8').includes('targets.west'));
  assert(await sshChoice('west').isChecked());
  await submit('preview');
  await submit('apply');
  assert(readFileSync(config,'utf8').includes('# changed during review'));
  await page.locator('#machines').getByText('west',{exact:true}).waitFor();
  // With targets saved, the timeline and Connections say what is new on the tailnet.
  await page.click('#tabs button:first-child');
  await page.locator('#tailnet-next').filter({hasText:'4 new machines on your tailnet →'}).waitFor();
  await page.click('#tailnet-next');
  await page.locator('#connect-fields .machine-finder').filter({hasText:'Found 4 machines on your tailnet, 4 new.'}).waitFor();
  assert(await finderChoice('worker').isChecked() && await finderChoice('builder').isChecked());
  await page.getByLabel('Target name for worker').fill('gpu-box');
  await field('auto').check();
  const tailnetPlan = await submit('preview');
  assert.deepEqual(tailnetPlan.targets.map(t => [t.name,t.host,t.auto,t.tags.filter(g => !g.includes(':'))]),
    [['builder','builder.tail.example',true,['crosstown']],['gpu-box','worker.tail.example',true,['crosstown','gpu']]]);
  await submit('apply');
  await page.locator('#machines').getByText('gpu-box',{exact:true}).waitFor();
  await page.click('#tabs button:first-child');
  await page.locator('#tailnet-next').filter({hasText:'2 new machines on your tailnet →'}).waitFor();
  // The Connections entry opens the finder too, and added machines show as added.
  await page.click('#tab-targets');
  await page.click('#add-target');
  await page.locator('#library-tailnet').filter({hasText:'Find machines on your tailnet · 2 new →'}).waitFor();
  await page.locator('#library-title').scrollIntoViewIfNeeded();
  await capture(page,'connections-tailnet-phone');
  await page.setViewportSize({width:1400,height:900});
  await capture(page,'connections-tailnet');
  await page.click('#library-tailnet');
  await page.locator('#connect-fields .machine').filter({hasText:'✓ worker · added as gpu-box'}).waitFor();
  await capture(page,'connections-tailnet-finder');
  await page.click('#connect-close');
  await page.setViewportSize({width:1320,height:860});
  await addTarget('toml');
  await field('name').fill('ci');
  await field('target').fill('kind="github"\nprovider="studio"\nrepo="test/private"\nruns_on="ubuntu-latest"\nminimum_minutes=20');
  await field('provider').fill('tags=["zone=west"]\nstart_time="40s"\nincluded_only=true\n[github_app]\nclient_id="Iv1.example"');
  await capture(page,'provider-setup');
  const ci = await submit('preview');
  assert.equal(ci.new_provider,'studio');
  assert(ci.targets[0].tags.includes('zone=west'));
  await submit('apply');
  await page.locator('#machines').getByText('ci',{exact:true}).waitFor();
  await page.locator('#machines').getByText('Project · test/private',{exact:true}).waitFor();
  const project = await page.evaluate(() => latest.targets.find(t => t.name==='ci'));
  assert.equal(project.project_repository,'test/private');
  assert.equal(project.included_only,true);
  await page.locator('#machines').getByText('Included minutes only',{exact:true}).waitFor();
  assert(project.capabilities.features.includes('project_repository'));
  assert(!JSON.stringify(project).includes('Iv1.example'));
  await page.locator('#machines').getByText('Estimated start in 40s · configured',{exact:true}).waitFor();
  await page.locator('#machines').getByText('Minimum billable time · 20m 0s',{exact:true}).waitFor();
  const provider = page.locator('.capabilities summary[data-target="ci"]');
  await provider.click();
  const ciDetails = page.locator('#machines .capabilities[open]');
  await ciDetails.getByText('zone=west',{exact:true}).waitFor();
  await ciDetails.getByText('cap:project_repository',{exact:true}).waitFor();
  assert.equal(await ciDetails.getByText('Target tags',{exact:true}).count(),0);
  assert.equal(await ciDetails.getByText('cap:software',{exact:true}).count(),0);
  await provider.click();
  await addTarget('toml');
  await field('name').fill('rental');
  await field('target').fill('kind="external"\nprovider="fleet"\nuser="builder"\nwork_dir="/work/build"\noffer.size="small"\nmax_job_minutes=10\nincluded_minutes=20\nwarm=1\nwarm_hours="09:00-19:00"');
  await field('provider').fill('[machine]\naccount="demo"\nprotocol=["/no-adapter"]\nenv=["FLEET_TOKEN"]\n[login]\ntoken_env="FLEET_TOKEN"');
  const rental = await submit('preview');
  assert.equal(rental.targets[0].warm,1);
  assert.deepEqual(rental.targets[0].login,{provider:'fleet',method:'stdin',storage:'keychain'});
  await page.locator('#connect-review').getByText(/Token on stdin · fleet · system keychain/).waitFor();
  await page.locator('#connect-review').getByText('Warm pool · 1 slot · 09:00-19:00 UTC. Start separately with xt warm. Idle time uses minutes.',{exact:true}).waitFor();
  await submit('apply');
  await page.locator('#machines').getByText('Warm pool · 0 of 1 ready · 0 active · 09:00-19:00 UTC',{exact:true}).waitFor();
  const pool = await page.evaluate(() => latest.targets.find(t => t.name==='rental'));
  assert(pool.capabilities.features.includes('warm_pool'));
  assert.deepEqual(pool.warm_pool.ready,[]);
  assert.match(pool.login.revision,/^[0-9a-f]{64}$/);
  await page.locator('#machines').getByText('xt login fleet --token-stdin',{exact:true}).waitFor();
  await page.getByRole('button',{name:'Check sign-in for fleet'}).click();
  await page.getByText(/Check for a stored credential in the system keychain/).waitFor();
  await page.click('#back');
  await addTarget('toml');
  await field('name').fill('isolated');
  await field('target').fill('kind="executor"\nprovider="isolated-ci"\noffer.size="small"\nmax_job_minutes=5\nruntime="container"\negress=[]\nprovider_secrets=["NOTE","PACKAGE_KEY"]\nsecrets=["NOTE"]');
  await field('provider').fill('[executor]\naccount="demo"\nprotocol=["/no-adapter"]\nruntime="vm"\negress_control=true');
  const executor = await submit('preview');
  assert.deepEqual(executor.targets[0].provider_secrets,{allowed:['NOTE','PACKAGE_KEY'],defaults:['NOTE']});
  await page.locator('#connect-review').getByText('Every run · NOTE',{exact:true}).waitFor();
  await submit('apply');
  await page.locator('#machines').getByText('Provider secrets · NOTE, PACKAGE_KEY',{exact:true}).waitFor();
  await page.locator('#machines').getByText('Minimum runtime · container',{exact:true}).waitFor();
  await page.locator('#machines').getByText('Outbound hosts · none',{exact:true}).waitFor();
  const isolated = await page.evaluate(() => latest.targets.find(t => t.name==='isolated'));
  assert.equal(isolated.capabilities.runtime,'vm');
  assert(isolated.capabilities.features.includes('offline'));
  assert.deepEqual(isolated.egress,[]);
  await addTarget('toml');
  await field('name').fill('guest');
  const image = 'sha256:' + 'a'.repeat(64);
  const manifest = 'sha256:' + 'd'.repeat(64);
  await field('target').fill('kind="container"\nprovider="engine"\nruntime="container"\negress=[]\nimage="' + image + '"\nimage_manifest="' + manifest + '"');
  await field('provider').fill('[container]\nclient="/no-client"\nsocket="/no-socket"\n[[container.sources]]\nimage="' + image + '"\nmanifest="' + manifest + '"\nrepository="registry.example/private"\narch="arm64"');
  const guest = await submit('preview');
  assert.equal(guest.targets[0].container_image,image);
  assert.equal(guest.targets[0].image_manifest,manifest);
  await page.locator('#connect-review').getByText('May download before launch · ' + manifest,{exact:true}).waitFor();
  assert.deepEqual(guest.targets[0].egress,[]);
  await page.locator('#connect-review').getByText('Image · ' + image,{exact:true}).waitFor();
  await page.locator('#connect-review').getByText('Outbound hosts · none',{exact:true}).waitFor();
  await submit('apply');
  await page.locator('#machines').getByText('Image · ' + image,{exact:true}).waitFor();
  const card = await page.evaluate(() => latest.targets.find(t => t.name==='guest'));
  assert.equal(card.capabilities.delivery,'sandbox');
  assert.equal(card.capabilities.runtime,'container');
  assert(!JSON.stringify(card).includes('/no-socket'));
  assert.equal(card.image_manifest,manifest);
  assert.equal(card.arch,'arm64');
  assert(card.capabilities.features.includes('managed_image'));
  assert(!JSON.stringify(card).includes('registry.example/private'));
  await page.locator('#machines').getByText('Cache unchecked · Approved manifest ' + manifest,{exact:true}).waitFor();
  const rawImage = 'sha256:' + 'c'.repeat(64);
  await addTarget('toml');
  await field('name').fill('offline-vm');
  await field('target').fill('kind="vm"\nprovider="lab"\nruntime="vm"\negress=[]\nimage="' + rawImage + '"');
  await field('provider').fill('[vm]\nengine="qemu-kvm"\nclient="/no-private-qemu"\n[[vm.images]]\nid="' + rawImage + '"\ndisk="/no-private-image.raw"\ndisk_bytes=8589934592\ncpus=2\nmemory_mib=1024');
  const vm = await submit('preview');
  validate('TargetReview',vm);
  assert.deepEqual(vm.targets[0].vm_image,{id:rawImage,engine:'qemu-kvm',disk_bytes:8589934592,cpus:2,memory_mib:1024});
  await page.locator('#connect-review').getByText('Offline VM · qemu-kvm',{exact:true}).waitFor();
  await submit('apply');
  await page.locator('#machines').getByText('2 vCPUs · 1 GiB memory · 8 GiB disposable disk',{exact:true}).waitFor();
  const vmSnapshot = await page.evaluate(() => latest);
  validate('Snapshot',vmSnapshot);
  const waitingVm = vmSnapshot.targets.find(t => t.name==='offline-vm');
  assert.deepEqual(waitingVm.free_slots,[]);
  assert(await page.evaluate(t => unknownSlots(t), waitingVm));
  assert(!JSON.stringify(vmSnapshot).includes('/no-private-'));
  await addTarget('toml');
  await field('name').fill('worker-vm');
  await field('target').fill('kind="ssh"\nhost="builder@worker.invalid"\nwork_dir="/tmp/test-worker"\nworker_queue=true\nruntime="vm"\negress=[]\nimage="' + rawImage + '"');
  await field('provider').fill('');
  const vmWorker = await submit('preview');
  validate('TargetReview',vmWorker);
  assert.equal(vmWorker.targets[0].worker_vm_image,rawImage);
  await submit('apply');
  await page.locator('#machines').getByText('Offline worker VM requested · ' + rawImage,{exact:true}).waitFor();
  const remoteVm = await page.evaluate(() => latest.targets.find(t => t.name==='worker-vm'));
  assert.equal(remoteVm.capabilities.delivery,'worker');
  assert.equal(remoteVm.capabilities.runtime,'vm');
  assert.deepEqual(remoteVm.free_slots,[]);
  assert(!remoteVm.vm_image);
  assert(await page.evaluate(t => unknownSlots(t),remoteVm));
  const pinned = 'sha256:' + 'b'.repeat(64);
  await addTarget('toml');
  await field('name').fill('guest-worker');
  await field('target').fill('kind="ssh"\nhost="builder@worker.invalid"\nwork_dir="/tmp/test-worker"\nruntime="container"\negress=[]\nimage="' + pinned + '"');
  await field('provider').fill('');
  const remoteGuest = await submit('preview');
  assert.equal(remoteGuest.targets[0].container_image,pinned);
  assert.deepEqual(remoteGuest.targets[0].egress,[]);
  await submit('apply');
  await page.locator('#machines').getByText('Image · ' + pinned,{exact:true}).waitFor();
  const guestWorker = await page.evaluate(() => latest.targets.find(t => t.name==='guest-worker'));
  assert.equal(guestWorker.capabilities.delivery,'worker');
  assert.equal(guestWorker.capabilities.runtime,'container');
  assert(!guestWorker.capabilities.features.includes('software'));
  await page.setViewportSize({width:320,height:800});
  assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  await page.setViewportSize({width:1320,height:860});
  assert(readFileSync(config,'utf8').includes('worker.tail.example'));
  assert(!existsSync(join(root,'executed')));
  // Static review is safe with the synthetic host. No run or probe here.
  const revised = readFileSync(config,'utf8').replace('[intercept]', '[intercept]\nmove=true\ntargets=["west"]\nneeds={test=["pool=west"],browser=["browser>=126"]}')
    .replace('[targets.west]', '[targets.west]\ntags=["pool=west"]');
  writeFileSync(config,revised);
  const rules = await shim('review-shims');
  assert.deepEqual(rules.routes.find(r => r.class==='test').targets,['west']);
  assert.deepEqual(rules.routes.find(r => r.class==='browser').needs,['browser>=126']);
  await page.click('#shim-routes summary');
  await page.locator('#shim-classes').getByText('west lacks browser>=126').waitFor();
  await page.locator('#shim-classes').getByText('west needs declared build outputs').waitFor();
  await capture(page,'shim-routes');
  await page.setViewportSize({width:390,height:844});
  await capture(page,'shim-routes-phone');
  await page.click('#overflow-edit');
  const choice = page.locator('#overflow-workers').getByRole('checkbox',{name:'west',exact:true});
  assert(await choice.isChecked());
  assert(!await page.locator('#overflow-workers').getByRole('checkbox',{name:'guest-worker'}).count());
  async function overflow(step,expected=200) {
    const pending = page.waitForResponse(r=>r.url().endsWith('/v1/onboarding/overflow-'+step));
    await page.click('#overflow-'+step);
    const res = await pending;
    validate('OverflowSelection',res.request().postDataJSON());
    assert.equal(res.status(),expected);
    if (!res.ok()) return;
    const view = await res.json();
    validate('ShimReview',view);
    return view;
  }
  await page.fill('#overflow-after','later');
  await page.click('#overflow-preview');
  await page.locator('#shim-status').filter({hasText:'Enter a wait'}).waitFor();
  await page.fill('#overflow-after','2m');
  const proposed = await overflow('preview');
  assert.deepEqual(proposed.movement,['west']);
  assert.equal(proposed.overflow.after,'2m');
  assert.equal(readFileSync(config,'utf8'),revised);
  await page.locator('#overflow-classes').getByText('west lacks browser>=126').waitFor();
  assert(await page.locator('#shim-dialog').evaluate(el=>el.scrollWidth<=el.clientWidth+1));
  await capture(page,'overflow-review-phone');
  await page.click('#overflow-back');
  assert.equal(await page.inputValue('#overflow-after'),'2m');
  await overflow('preview');
  appendFileSync(config,'\n# concurrent edit\n');
  await overflow('apply',409);
  await shim('shim-reload');
  await page.click('#overflow-edit');
  await choice.uncheck();
  await overflow('preview');
  assert(await page.isVisible('#overflow-apply'));
  const disabled = await overflow('apply');
  assert.deepEqual(disabled.movement,[]);
  assert.equal(disabled.enabled,rules.enabled);
  await page.click('#overflow-edit');
  await choice.check();
  await page.fill('#overflow-after','15s');
  await overflow('preview');
  const restored = await overflow('apply');
  assert.deepEqual(restored.movement,['west']);
  assert.equal(restored.overflow.after,'15s');
  assert(readFileSync(config,'utf8').includes('# concurrent edit'));
  await page.click('#shim-close');
  await page.click('#tab-targets');
  await page.locator('#machines').getByText('Worker overflow · check, test',{exact:true}).waitFor();
  await page.click('#tab-settings');
  await page.getByRole('button',{name:'Worker overflow',exact:true}).click();
  await page.locator('#overflow-edit').waitFor();
  await page.click('#shim-close');
  console.log('Worker selection, stale preview, local-only switch, reviewed restoration and Connections summary verified.');
  assert(!existsSync(join(root,'executed')));
  await page.close();
  await stop();

  const guestSubmit = await launch('--submit');
  await guestSubmit.setViewportSize({width:390,height:840});
  await guestSubmit.click('#new-work');
  await guestSubmit.selectOption('#destination','worker-vm');
  assert((await guestSubmit.textContent('#compose-info')).includes('to the worker'));
  await guestSubmit.selectOption('#destination','offline-vm');
  assert((await guestSubmit.textContent('#compose-info')).includes('offline Linux VM'));
  await guestSubmit.selectOption('#destination','isolated');
  await guestSubmit.locator('#provider-secrets').waitFor();
  const fixed = guestSubmit.getByRole('checkbox',{name:/NOTE/});
  const optional = guestSubmit.getByRole('checkbox',{name:'PACKAGE_KEY'});
  assert(await fixed.isChecked() && await fixed.isDisabled());
  assert(!await optional.isChecked());
  await optional.check();
  await capture(guestSubmit,'provider-secrets');
  await guestSubmit.selectOption('#destination','guest');
  assert(await guestSubmit.isHidden('#provider-secrets'));
  await guestSubmit.selectOption('#destination','isolated');
  assert(!await optional.isChecked());
  await optional.check();
  await guestSubmit.fill('#shell','true');
  const route = '**/v1/requests/*';
  await guestSubmit.route(route, r => r.fulfill({status:400,body:'{}'}));
  const outgoing = guestSubmit.waitForRequest(r=>r.method()==='POST' && r.url().includes('/v1/requests/'));
  await guestSubmit.click('#dispatch');
  const sent = (await outgoing).postDataJSON().arguments;
  assert.deepEqual(sent.secret,['PACKAGE_KEY']);
  assert.deepEqual(sent.need,['cap:provider_secrets']);
  await guestSubmit.getByText(/Request refused/).waitFor();
  await guestSubmit.unroute(route);
  await guestSubmit.click('#new-work');
  await guestSubmit.selectOption('#destination','guest');
  assert.match(await guestSubmit.textContent('#compose-info'), /a snapshot of this workspace/);
  await guestSubmit.selectOption('#input-mode','none');
  assert.match(await guestSubmit.textContent('#compose-info'), /an empty directory/);
  assert.match(await guestSubmit.textContent('#compose-info'), /Outbound connections are disabled/);
  assert.match(await guestSubmit.textContent('#compose-info'), /may download the pinned image/);
  await capture(guestSubmit,'guest-run');
  await guestSubmit.selectOption('#destination','guest-worker');
  assert.match(await guestSubmit.textContent('#compose-info'), /Outbound connections are disabled/);
  await guestSubmit.selectOption('#task','lease');
  assert(await guestSubmit.isHidden('#provider-secrets'));
  assert.equal(await guestSubmit.locator('#destination option[value="guest-worker"]').count(),0);
  assert.equal(await guestSubmit.locator('#destination option[value="guest"]').count(),0);
  await guestSubmit.close();
  await stop();
  const localEngine = join(root,'image-engine');
  mkdirSync(localEngine,{mode:0o700});
  const executable = join(localEngine,'client');
  writeFileSync(executable, readFileSync(new URL('./fake-container.py',import.meta.url)),{mode:0o700});
  writeFileSync(config,readFileSync(config,'utf8').replace('/no-client',executable).replace('/no-socket',join(localEngine,'fixture')));
  const imageCheck = await launch('--probes');
  await imageCheck.setViewportSize({width:390,height:840});
  await imageCheck.getByRole('button',{name:'Check target worker-vm',exact:true}).click();
  const vmFacts = await imageCheck.textContent('#effect');
  assert(vmFacts.includes('worker.invalid') && vmFacts.includes('KVM') && vmFacts.includes(rawImage));
  await imageCheck.click('#back');
  for (const cached of [false,true]) {
    if (cached) writeFileSync(join(localEngine,'cached'),'');
    else assert(!existsSync(join(localEngine,'calls')));
    await imageCheck.getByRole('button',{name:'Check target guest',exact:true}).click();
    assert((await imageCheck.textContent('#effect')).includes('No downloads'));
    const reply = imageCheck.waitForResponse(r => r.url().endsWith('/v1/targets/guest/probe'));
    await imageCheck.click('#apply');
    assert.equal((await reply).status(),200);
    await imageCheck.locator('#ack').getByText(/Capacity and image checked/).waitFor();
    await imageCheck.click('#back');
    const status = cached ? 'Image cached' : 'Download needed';
    await imageCheck.locator('#machines').getByText(status + ' · Approved manifest ' + manifest,{exact:true}).waitFor();
    const snapshot = await imageCheck.evaluate(() => latest);
    validate('Snapshot',snapshot);
    assert.equal(snapshot.targets.find(t => t.name==='guest').reading.image_cached,cached);
    assert(!JSON.stringify(snapshot).includes(localEngine));
    assert(!readFileSync(join(localEngine,'calls'),'utf8').split('\n').some(op => ['pull','create','start'].includes(op)));
    assert(await imageCheck.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  }
  await imageCheck.getByRole('button',{name:'Check target offline-vm',exact:true}).click();
  const vmInfo = await imageCheck.textContent('#effect');
  assert(vmInfo.includes(rawImage) && vmInfo.includes('starts no VM') && !vmInfo.includes('container engine'));
  assert(await imageCheck.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  const failedProbe = imageCheck.waitForResponse(r => r.url().endsWith('/v1/targets/offline-vm/probe'));
  await imageCheck.click('#apply');
  assert.equal((await failedProbe).status(),502);
  await imageCheck.click('#back');
  await imageCheck.getByRole('button',{name:'Check target guest-worker'}).click();
  const checkText = await imageCheck.textContent('#effect');
  assert(checkText.includes(pinned) && checkText.includes('builder@worker.invalid') && checkText.includes('pinned image'));
  await imageCheck.click('#back');
  await imageCheck.close();
  await stop();

  // Simulated SSH uses a private work directory and a local test engine.
  // Check the real probe response, then tighten the worker requirement.
  const guestWork = join(root,'guest-policy');
  mkdirSync(guestWork,{mode:0o700});
  const minimum = value => writeFileSync(join(guestWork,'queue.toml'),'slots=1\nminimum_runtime='+JSON.stringify(value)+'\n');
  minimum('container');
  writeFileSync(join(guestWork,'container.toml'),[
    'images=['+JSON.stringify(pinned)+']','[engine]','client='+JSON.stringify(executable),
    'socket='+JSON.stringify(join(localEngine,'fixture')),''
  ].join('\n'),{mode:0o600});
  writeFileSync(config,[
    '[targets.guest-worker]',"kind='ssh'","host='builder@worker.invalid'",'work_dir='+JSON.stringify(guestWork),
    'ssh='+JSON.stringify([fileURLToPath(new URL('./fake-ssh',import.meta.url))]),
    'worker_queue=true','slots=1',"runtime='container'",'egress=[]','image='+JSON.stringify(pinned),''
  ].join('\n'));
  const restricted = await launch('--probes');
  await restricted.setViewportSize({width:320,height:760});
  const probeWorker = async expected => {
    await restricted.getByRole('button',{name:'Check target guest-worker'}).click();
    const reply = restricted.waitForResponse(r => r.url().endsWith('/v1/targets/guest-worker/probe'));
    await restricted.click('#apply');
    assert.equal((await reply).status(),expected);
    await restricted.locator('#ack').getByText(expected===200 ? /Capacity and image checked/ : /Check failed/).waitFor();
    await restricted.click('#back');
  };
  await probeWorker(200);
  const policyLabel = restricted.locator('#machines').getByText('Client and worker minimum · container',{exact:true});
  await policyLabel.waitFor();
  const view = await restricted.evaluate(() => latest);
  validate('Snapshot',view);
  assert.equal(view.targets[0].reading.worker_queue.minimum_runtime,'container');
  assert.equal(await restricted.getByText('Minimum runtime · container',{exact:true}).count(),0);
  assert(await restricted.evaluate(() => {
    const target = {...latest.targets[0],minimum_runtime:'host'};
    const card = targetCard(target);
    return card.textContent.includes('Client minimum runtime · host') &&
      card.textContent.includes('Worker minimum runtime · container');
  }));
  assert(!JSON.stringify(view).includes(localEngine));
  await policyLabel.scrollIntoViewIfNeeded();
  await capture(restricted,'worker-runtime');
  minimum('vm');
  await probeWorker(502);
  await restricted.waitForFunction(() => !latest.targets[0].reading && !latest.targets[0].free_slots.length);
  assert.equal(await policyLabel.count(),0);
  assert(!readFileSync(join(localEngine,'calls'),'utf8').split('\n').some(op => ['pull','create','start'].includes(op)));
  await restricted.close();
  await stop();

  // A plain SSH worker can have no slot locks and still be unable to run
  // commands. Check the real failure and recovery path without contacting SSH.
  const plain = [
    '[targets.plain]',"kind='ssh'","host='builder@worker.invalid'",'work_dir='+JSON.stringify(join(root,'plain')),
    'ssh='+JSON.stringify([fileURLToPath(new URL('./fake-ssh',import.meta.url))]),
    'slots=2',''
  ].join('\n');
  writeFileSync(config,plain + 'xtd_path='+JSON.stringify(join(root,'private-missing-helper'))+'\n');
  const menuIncludes = expected => {
    if (!tray) return;
    const result = spawnSync(tray,['--check'],{cwd:root,env,timeout:15000,encoding:'utf8'});
    assert.equal(result.status,0,result.stderr);
    assert(result.stdout.includes('plain · ' + expected),result.stdout);
    assert(!result.stdout.includes('private-missing-helper'));
  };
  const health = await launch('--probes');
  menuIncludes('availability unknown');
  const checkPlain = async expected => {
    await health.getByRole('button',{name:'Check target plain'}).click();
    const reply = health.waitForResponse(r => r.url().endsWith('/v1/targets/plain/probe'));
    await health.click('#apply');
    assert.equal((await reply).status(),expected);
    await health.locator('#ack').getByText(expected===200 ? /Capacity and software checked/ : /Check failed/).waitFor();
    await health.click('#back');
  };
  assert.equal(await health.locator('#machines .slots .unknown').count(),2);
  assert.equal(await health.locator('#machines .check-failure').count(),0);
  assert.equal(await health.locator('#metrics .metric b').last().textContent(),'0');
  await checkPlain(502);
  await health.locator('#machines .check-failure').getByText(/xtd unavailable/).waitFor();
  menuIncludes('xtd unavailable · xt doctor --ssh');
  const failedWorker = await health.evaluate(() => latest);
  validate('Snapshot',failedWorker);
  assert(!JSON.stringify(failedWorker).includes('private-missing-helper'));
  assert.equal(failedWorker.targets[0].probe_failure.reason,'helper_unavailable');
  assert.deepEqual(failedWorker.targets[0].free_slots,[]);
  assert.equal(await health.locator('#machines .slots .unknown').count(),2);
  assert.equal(await health.locator('#metrics .metric b').last().textContent(),'0');
  assert.equal(await health.locator('#by-target small').textContent(),'Check');
  assert((await health.textContent('#machines')).includes('xt doctor --ssh'));
  await health.setViewportSize({width:320,height:760});
  await health.locator('#machines .check-failure').scrollIntoViewIfNeeded();
  await capture(health,'failed-worker');
  const tag = failedWorker.targets[0].probe.revision;
  writeFileSync(config,plain);
  await health.waitForFunction(tag => latest.targets[0].probe.revision !== tag,tag);
  await checkPlain(200);
  await health.waitForFunction(() => !latest.targets[0].probe_failure && latest.targets[0].free_slots.length===2);
  assert.equal(await health.locator('#machines .check-failure').count(),0);
  assert.equal(await health.locator('#metrics .metric b').last().textContent(),'2');
  menuIncludes('2/2 slots free');
  await health.close();
  await stop();
  console.log('Plain SSH helper failure, redacted snapshot, slot totals and recovery verified.');

  // Use two disposable public identities with a matching roster. No
  // keychain access or real host is needed. A stale review must stop
  // before the SSH stand-in installs anything.
  const pair = () => generateKeyPairSync('ed25519');
  const id = key => key.publicKey.export({format:'der',type:'spki'}).subarray(-32).toString('hex');
  const signer = pair(), admin = id(signer), member = id(pair()), worker = id(pair());
  const devices = [member,worker].sort(), revision = 7;
  const signature = sign(null, Buffer.from(JSON.stringify(['crosstown/roster/v1',admin,revision,devices])), signer.privateKey).toString('hex');
  const work = join(root,'studio');
  const remote = join(root,'remote');
  env.XT_STATE_DIR = join(root,'member');
  for (const [state,device] of [[env.XT_STATE_DIR,member],[remote,worker]]) {
    const dir = join(state,'identity');
    mkdirSync(dir,{recursive:true,mode:0o700});
    writeFileSync(join(dir,'pin.json'),JSON.stringify({admin,device}));
    writeFileSync(join(dir,'roster-00000000000000000007.json'),JSON.stringify({revision,devices,signature}));
  }
  mkdirSync(work,{mode:0o700});
  const ownerRule = ['darwin','linux'].includes(process.platform) ? "idle_for='99999d'\n" : "";
  writeFileSync(join(work,'queue.toml'),"slots=2\n"+ownerRule+"[trust]\nstate_dir="+JSON.stringify(remote)+"\ntarget='studio'\n");
  const custom = join(root,'acme-build');
  writeFileSync(custom,'#!/bin/sh\ntest "$1" = version && echo "Acme 3.2.4 hidden-output"\n',{mode:0o700});
  writeFileSync(join(env.XT_STATE_DIR,'toolchains.toml'),
    "[[probe]]\ntool='acme-build'\nexecutable="+JSON.stringify(custom)+"\nversion_arg='version'\n"+
    "[[package]]\ntool='node'\nversion='52.8.1'\nsource='/never-open-me'\nsha256='" + 'c'.repeat(64) + "'\n",{mode:0o600});
  writeFileSync(config,[
    '[targets.desk]',"kind='local'",'slots=1','toolchains=true',
    '[targets.studio]',"kind='ssh'","host='builder@studio'",'work_dir='+JSON.stringify(work),
    'ssh='+JSON.stringify([fileURLToPath(new URL('./fake-ssh',import.meta.url))]),
    'worker_queue=true','worker_device='+JSON.stringify(worker),'slots=2',
    '[targets.ci]',"kind='github'","repo='o/r'","runs_on='ubuntu-latest'",''
  ].join('\n'));
  const direct = await launch('--onboard');
  await addTarget('paired',direct);
  assert.equal(await field('worker_device',direct).locator('option').count(),1);
  assert.equal(await direct.textContent('#paired-key'),worker);
  await field('name',direct).fill('build');
  await field('host',direct).fill('192.168.1.23:45000');
  await field('work_dir',direct).fill('/srv/xt');
  await field('slots',direct).fill('2');
  await field('tags',direct).fill('pool=green');
  await capture(direct,'paired-worker');
  const planDirect = await submit('preview',direct);
  assert.equal(planDirect.targets[0].worker_device,worker);
  assert.equal(planDirect.targets[0].auto,false);
  assert((await direct.textContent('#connect-review')).includes(worker));
  await direct.setViewportSize({width:320,height:740});
  await capture(direct,'paired-worker-phone');
  await direct.click('#connect-edit');
  await field('route',direct).selectOption('discover');
  assert(await field('host',direct).isHidden());
  assert(await direct.locator('#paired-discovery').isVisible());
  const discovery = await submit('preview',direct);
  assert.equal(discovery.targets[0].host,'discover');
  assert((await direct.textContent('#connect-review')).includes('LAN discovery uses multicast'));
  await capture(direct,'paired-discovery-phone');
  await direct.click('#connect-edit');
  await field('route',direct).selectOption('address');
  assert.equal(await field('host',direct).inputValue(),'192.168.1.23:45000');
  await field('host',direct).fill('relay://192.168.1.42:45000');
  const relayed = await submit('preview',direct);
  assert.equal(relayed.targets[0].worker_device,worker);
  assert((await direct.textContent('#connect-review')).includes('relay://192.168.1.42:45000'));
  await direct.click('#connect-edit');
  await field('host',direct).fill('100.70.1.10:45000');
  const routes = ['discover','192.168.1.23:45000','relay://192.168.1.42:45000'];
  await field('fallbacks',direct).fill( routes.join(', '));
  const dual = await submit('preview',direct);
  assert.deepEqual(dual.targets[0].fallbacks,routes);
  await capture(direct,'paired-fallbacks-phone');
  const next = 8;
  const proof = sign(null, Buffer.from(JSON.stringify(['crosstown/roster/v1',admin,next,devices])), signer.privateKey).toString('hex');
  const advance = state => writeFileSync(join(state,'identity','roster-00000000000000000008.json'),
    JSON.stringify({revision:next,devices,signature:proof}));
  advance(env.XT_STATE_DIR);
  const staleReview = direct.waitForResponse(r => r.url().endsWith('/apply'));
  await direct.click('#connect-submit');
  assert.equal((await staleReview).status(),409);
  await direct.locator('#connect-error').getByText(/out of date/).waitFor();
  assert(!readFileSync(config,'utf8').includes('[targets.build]'));
  await submit('preview',direct);
  await submit('apply',direct);
  await direct.locator('#machines').getByText('build',{exact:true}).waitFor();
  await direct.close();
  await stop();
  advance(remote);
  // Disposable client counters. The current target uses one worker pin,
  // while historical reports retain all devices used under this name.
  const pin = createHash('sha256').update(worker).digest('hex');
  const now = new Date();
  const month = now.toISOString().slice(0,7);
  const earlierMonth = new Date(Date.UTC(now.getUTCFullYear(),now.getUTCMonth()-1,1)).toISOString().slice(0,7);
  const traffic = {
    direct:{connections:120,launch_channels:7,sent_bytes:1048576,received_bytes:5242880},
    relay:{connections:27,launch_channels:2,sent_bytes:524288,received_bytes:1572864}
  };
  for (const period of [month,earlierMonth]) {
    const history = period === month ? {[pin]:traffic} : {[pin]:traffic,old:traffic};
    writeFileSync(join(env.XT_STATE_DIR,'ssh','traffic-'+period+'.json'),JSON.stringify({build:history}));
  }
  const checks = await launch('--probes');
  checks.setDefaultTimeout(22000);
  const meter = checks.locator('.traffic summary[data-target="build"]');
  await meter.click();
  assert.equal(await meter.textContent(),'Traffic · 2 MiB via relay');
  const details = checks.locator('#machines .traffic[open]');
  assert((await details.innerText()).includes('Direct · 120 connections · 7 launch channels'));
  assert((await details.innerText()).includes('512 KiB sent · 1.5 MiB received'));
  const snapshot = await checks.evaluate(()=>latest);
  validate('Snapshot',snapshot);
  assert.equal(snapshot.spending.traffic.build.relay.launch_channels,2);
  assert(!JSON.stringify(snapshot).includes(pin));
  await checks.setViewportSize({width:320,height:740});
  await meter.scrollIntoViewIfNeeded();
  await capture(checks,'worker-traffic-phone');
  await meter.click();
  await checks.click('#tab-spending');
  await checks.selectOption('#scope','targets');
  await checks.locator('#totals').getByText('Relay · 27 connections · 2 launch channels').waitFor();
  await checks.click('#earlier');
  await checks.locator('#totals').getByText('Relay · 54 connections · 4 launch channels').waitFor();
  await checks.click('#later');
  await checks.click('#tab-targets');
  await checks.setViewportSize({width:1320,height:860});
  const review = checks.getByRole('button',{name:'Check target studio'});
  assert.equal(await checks.locator('[data-section="probe"]').count(),3);
  await checks.getByRole('button',{name:'Check target build'}).click();
  const effect = await checks.textContent('#effect');
  assert(effect.includes(worker) && effect.includes('pinned TLS') && !effect.includes('may install'));
  assert(effect.includes('LAN discovery') && effect.includes('Signed worker address'));
  assert(effect.includes('Private relay') && effect.includes('8 MiB'));
  assert(effect.includes('Direct first') && effect.includes('100.70.1.10:45000'));
  assert(effect.includes(routes[0]) && effect.indexOf(routes[0]) < effect.indexOf(routes[1]));
  await capture(checks,'paired-fallbacks');
  await checks.click('#back');
  const runCheck = async (expected) => {
    const reply = checks.waitForResponse(r => r.url().endsWith('/probe'));
    await checks.click('#apply');
    const r = await reply;
    assert.equal(r.status(),expected);
    if (expected===200) {
      const receipt = await r.json();
      validate('ProbeReceipt',receipt);
      return receipt;
    }
  };
  await review.click();
  assert((await checks.textContent('#effect')).includes(worker));
  await capture(checks,'check-target');
  const previous = await checks.evaluate(() => latest.targets.find(t => t.name==='studio').probe.revision);
  appendFileSync(config,'# revised\n');
  await runCheck(409);
  await checks.locator('#ack').getByText(/review changed/).waitFor();
  assert(!existsSync(join(work,'helpers')));
  await checks.click('#back');
  await checks.waitForFunction(tag => latest.targets.find(t => t.name==='studio').probe.revision !== tag,previous);
  validate('Snapshot',await checks.evaluate(() => latest));
  await checks.setViewportSize({width:320,height:740});
  await review.click();
  await capture(checks,'check-target-phone');
  assert.equal((await runCheck(200)).roster_revision,'8');
  await checks.locator('#ack').getByText(/Worker has signed list revision 8/).waitFor();
  await checks.click('#back');
  await checks.locator('#machines .sync').getByText(/Worker had list revision 8 at its last check/).waitFor();
  if (ownerRule) {
    const remote = await checks.evaluate(() => latest.targets.find(t => t.name==='studio'));
    assert.match(remote.owner_wait,/idle/);
    assert.deepEqual(remote.free_slots,[]);
    await checks.locator('#machines').getByText(remote.owner_wait,{exact:true}).waitFor();
    assert.equal(await checks.textContent('[data-machine="studio"] small'),'Waiting');
  }
  assert(!existsSync(join(work,'app.git')));
  await checks.getByRole('button',{name:'Check target desk'}).click();
  assert(!(await checks.textContent('#effect')).includes('builder@studio'));
  assert((await checks.textContent('#effect')).includes('approved by the machine owner'));
  assert.equal((await runCheck(200)).roster_revision,null);
  await checks.click('#back');
  await checks.waitForFunction(() => latest.targets.filter(t => t.software).length === 2);
  assert.equal(await checks.evaluate(() => latest.targets.find(t => t.name === 'desk').software.inventory.available[0].version),'52.8.1');
  assert(!await checks.evaluate(() => JSON.stringify(latest).includes('/never-open-me')));
  const desk = await checks.evaluate(() => latest.targets.find(t => t.name === 'desk'));
  assert.equal(desk.software.inventory.tools['acme-build'],'3.2.4');
  assert(desk.observed_tags.includes('acme-build=3.2.4'));
  assert(!JSON.stringify(desk).includes(custom) && !JSON.stringify(desk).includes('hidden-output'));
  assert((await checks.textContent('#machines')).includes('acme-build=3.2.4'));
  assert(!existsSync(join(env.XT_STATE_DIR,'toolchain-cache')));
  assert((await checks.textContent('#machines')).includes('Available on demand · node 52.8.1'));
  validate('Snapshot',await checks.evaluate(() => latest));
  assert.equal(await checks.evaluate(() => latest.runs.length),0);
  writeFileSync(join(work,'queue.toml'),'slots=2\n');
  await review.click();
  await runCheck(502);
  await checks.locator('#ack').getByText(/Check failed/).waitFor();
  await checks.click('#back');
  await checks.waitForFunction(() => {
    const worker = latest.targets.find(t => t.name==='studio');
    return !worker.reading && !worker.free_slots.length && !!worker.software;
  });
  await checks.getByText('Availability unknown',{exact:true}).first().waitFor();
  assert.equal(await checks.locator('#machines .sync').count(),0);
  await checks.close();
  console.log('Owned local and signed worker checks, phone review, stale target refusal and inventory verified.');
  assert.deepEqual(errors,[]);
  console.log('36 grant filters, keyboard search, phone details, first-run setup with tailnet machines, SSH host and tailnet finders, new-machine notices, and new provider verified.');
} finally {
  await stop();
  for (const proc of sessionConsoles) if (proc.exitCode == null && proc.signalCode == null) proc.kill();
  await browser?.close();
  rmSync(root,{recursive:true,force:true});
}
