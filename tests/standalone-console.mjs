// Optional end-to-end console trial. The only provider is a rejecting
// loopback stub. All repositories, credentials and queues are disposable.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { generateKeyPairSync, sign } from 'node:crypto';
import { appendFileSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { xt, tray } from './common/ui-binaries.mjs';

const require = createRequire(import.meta.url);
const { chromium } = require('playwright');
const Ajv = require('ajv/dist/2020.js');
const { components } = require('../docs/local-api.json');
const ajv = new Ajv({ strict: false, formats: { uri: value => URL.canParse(value) } });
const root = realpathSync(mkdtempSync(join(tmpdir(), 'xt-console-')));
const env = {
  HOME: root, TMPDIR: root, PATH: '/usr/bin:/bin', GITHUB_TOKEN: 'test-placeholder',
  XT_CONFIG: join(root, 'targets.toml'), XT_STATE_DIR: join(root, 'state'), XT_TAILSCALE_FALLBACKS: ''
};
const options = { cwd: root, env, stdio: ['ignore', 'pipe', 'pipe'] };
let job, ui, browser, calls = 0, bills = 0;
const stub = createServer((req, res) => {
  if (req.method === 'GET' && req.url.startsWith('/organizations/other/settings/billing/usage?')) {
    bills++;
    res.writeHead(200, {'Content-Type':'application/json'});
    res.end(JSON.stringify({usageItems:[{product:'sandbox', sku:'sandbox_memory', grossAmount:1.5}]}));
    return;
  }
  calls++;
  res.writeHead(403, { 'Content-Type': 'application/json' });
  res.end('{"message":"provider disabled for this test"}');
});

function validate(name, value) {
  const check = ajv.compile({ components, $ref: '#/components/schemas/' + name });
  assert(check(value), JSON.stringify(check.errors));
}

async function exercise(page, link) {
  const { origin, hash } = new URL(link);
  async function capture(name) {
    if (process.env.XT_TEST_SCREENSHOTS) {
      await page.screenshot({path:join(process.env.XT_TEST_SCREENSHOTS, name+'.png')});
    }
  }
  const read = async path => {
    const response = await fetch(origin + '/v1/' + path, {
      headers: { Authorization: 'Bearer ' + hash.slice(1) }, redirect: 'error'
    });
    assert.equal(response.status, 200);
    return response.json();
  };
  async function submit(selector, schema) {
    const pending = page.waitForResponse(r => r.request().method() === 'POST');
    await page.locator(selector).click();
    const response = await pending;
    assert.equal(response.status(), schema === 'Cancellation' ? 202 : 200);
    validate(schema, await response.json());
  }
  async function control(name, ack) {
    await page.getByRole('button', { name, exact: true }).click();
    await page.locator('#confirm').waitFor();
    await submit('#apply', name === 'Cancel run' ? 'Cancellation' : 'Hold');
    await page.locator('#ack').getByText(ack).waitFor();
    await page.locator('#back').click();
  }

  const errors = [];
  const terminalReplies = [], restores = [];
  page.on('request', request => {
    const url = new URL(request.url());
    if (url.pathname.endsWith('/restore')) restores.push(Number(url.searchParams.get('from')));
  });
  page.on('response', response => {
    if (response.url().includes('/v1/terminals/')) {
      terminalReplies.push(response.json().then(value => {
        const packet = response.request().postDataJSON();
        validate('TerminalInput', packet);
        validate('TerminalAck', value);
        assert.equal(value.sequence, packet.sequence);
        return packet;
      }).catch(e => errors.push(e.message)));
    }
  });
  page.on('pageerror', error => errors.push(error.message));
  page.setDefaultTimeout(12000);
  await page.goto(link, { waitUntil: 'domcontentloaded' });
  // The sidebar shows one section at a time: Targets, Spending or Devices.
  await page.click('#tab-spending');
  await page.locator('#totals').getByText('matt').waitFor();
  await page.click('#tab-targets');
  await page.locator('#machines').getByText(/Wake on LAN via this computer/).waitFor();
  const studio = (await read('snapshot')).targets.find(t=>t.name==='studio');
  assert.deepEqual(studio.wake,{relay:false,wait_seconds:40});
  assert.deepEqual(studio.free_slots,[]);
  assert(!JSON.stringify(studio).includes('02:11:22:33:44:55'));
  const build = page.locator('#machines .capabilities summary[data-target="build"]');
  await build.click();
  const fields = page.locator('#machines .capabilities[open]');
  await fields.locator('dt', {hasText:'Provider tags'}).locator('+ dd').getByText('pool=west', {exact:true}).waitFor();
  await fields.locator('dt', {hasText:'Target tags'}).locator('+ dd').getByText('sdk=16.10', {exact:true}).waitFor();
  await build.click();
  await page.locator('#machines .software summary').click();
  await page.locator('#machines .software').getByText('git', { exact:true }).waitFor();
  await page.click('#tab-spending');
  const month = await page.locator('#period').textContent();
  await page.locator('#earlier').click();
  await page.locator('#totals').getByText('No entries for this month').waitFor();
  const previous = await page.locator('#period').textContent();
  assert.notEqual(previous, month);
  validate('Spending', await read('usage/' + previous));
  await page.locator('#later').click();
  await page.selectOption('#scope', 'providers');
  await page.locator('#totals').getByText('17 of 20 included minutes available',{exact:true}).waitFor();
  await page.locator('#totals').getByText(/3 outside · 0 held/).waitFor();
  assert.equal(bills,1);
  await page.selectOption('#scope', 'teams');
  await page.locator('#totals').getByText('tools').waitFor();
  await page.click('#tab-targets');

  execFileSync(xt,['hold','here'],options);
  for (const [action, width] of [['deny', 1260], ['approve', 390]]) {
    job = spawn(xt, ['run', '-t', 'builders', '--paid', 'ask', '--timeout', '5m', '--', 'cargo', 'test', action], options);
    const ended = once(job, 'close');
    await page.setViewportSize({ width, height: 900 });
    await page.locator('#review-next').waitFor();
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), width);
    const snapshot = await read('snapshot');
    validate('Snapshot', snapshot);
    const run = snapshot.runs.find(r => r.review);
    assert(run);
    if (tray) {
      const menu = execFileSync(tray,['--connect','--check'],{
        cwd:root, env, input:link+'\n', encoding:'utf8', timeout:12000
      });
      assert(menu.includes('Spending requests · 1') && menu.includes('→ build · Review… · 18m minimum'));
      assert(!menu.includes(hash.slice(1)) && !menu.includes('cargo test'));
      assert.equal(calls,0);
    }
    validate('Detail', await read('runs/' + run.id));
    if (action === 'deny') {
      await page.goto('about:blank');
      await page.goto(link+'/'+run.id);
      await page.locator('#detail[open]').waitFor();
      assert.equal(await page.textContent('#runid'),run.id);
      assert.equal(new URL(page.url()).hash,'');
      assert.equal(calls,0);
    } else {
      await page.locator('#review-next').click();
    }
    await page.getByRole('button', { name: 'Approve up to $9.00' }).waitFor();
    assert((await page.locator('#quote').textContent()).includes('Minimum billable time 18m 0s'));
    assert.equal(run.review.request.minimum_minutes,18);
    assert.match(await page.textContent('#route-title'),/no slot reserved/);
    assert.equal(await page.textContent('#route-comparison dt.proposed'),'build');
    const comparison = await page.innerText('#route-comparison');
    assert.match(comparison,/here\s+held/);
    assert.match(comparison,/0 included min left · up to 18 min needed/);
    assert(await page.locator('#detail').evaluate(el=>el.scrollWidth <= el.clientWidth));
    if(process.env.XT_TEST_SCREENSHOTS) await page.locator('#detail').screenshot({
      path:join(process.env.XT_TEST_SCREENSHOTS,'placement-review-'+width+'.png')
    });
    assert((await page.locator('#limits').textContent()).includes('$5.00'));
    await submit('#' + action, 'Decision');
    await page.locator('#review-status').getByText(action === 'deny' ? 'Denied.' : 'Approved for this run.').waitFor();
    await page.keyboard.press('Escape');
    if (action === 'deny') await page.locator('#machines .software summary').click();
    await page.locator('#review-next').waitFor({ state: 'hidden' });
    const [code] = await ended;
    job = null;
    assert.equal(code, 125);
    assert.equal(calls > 0, action === 'approve');
  }

  execFileSync(xt,['release','here'],options);
  job = spawn(xt, ['run', '-t', 'here', '--timeout', '40s', '--', 'sleep 35'], options);
  const ended = once(job, 'close');
  await page.locator('#rows').getByText('Running').waitFor();
  await page.locator('#machines .software').getByText('git', { exact:true }).waitFor();
  await control('Hold here', 'Target held.');
  await control('Resume here', 'Target resumed.');
  await page.locator('#rows .row').filter({ hasText: 'sleep 35' }).click();
  await page.click('#watch-details');
  await page.locator('#route-comparison dt.selected').getByText('here',{exact:true}).waitFor();
  assert.equal(await page.locator('#route-comparison dt.proposed').count(),0);
  await control('Cancel run', 'Cancellation requested.');
  const [code] = await ended;
  job = null;
  assert.equal(code, 130);
  await page.locator('#summary').getByText(/cancelled/i).waitFor();
  await page.keyboard.press('Escape');
  async function dispatch(operation, outcome) {
    const pending = page.waitForResponse(r => r.request().method() === 'POST' && r.url().includes('/v1/requests/'));
    await page.locator('#dispatch').click();
    const response = await pending;
    assert([200, 202].includes(response.status()), 'unexpected status ' + response.status());
    const input = response.request().postDataJSON();
    validate('Submission', input);
    assert.equal(input.operation, operation);
    const receipt = await response.json();
    validate('RequestReceipt', receipt);
    const card = page.locator('#submissions .submission').first();
    await card.getByText(outcome).waitFor();
    const done = await read('requests/' + receipt.id);
    validate('RequestReceipt', done);
    assert.equal(done.operation, operation);
    assert.equal(done.state, 'finished');
    return done;
  }
  const screen = async width => {
    await page.setViewportSize({width, height:900});
    await page.locator('#new-work').click();
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), width);
    assert(await page.locator('#composer').evaluate(d => d.scrollWidth <= d.clientWidth));
  };
  if (process.argv.includes('--handback')) {
    const originalConfig = readFileSync(env.XT_CONFIG);
    for (const name of ['lent-a','lent-b']) {
      appendFileSync(env.XT_CONFIG,[
        '', '[targets.'+name+']','kind="ssh"','host="'+name+'.invalid"','ssh=["/usr/bin/false"]',
        'auto=true','work_dir="/work"','runtime="vm"','worker_queue=true','egress=[]',
        'image="sha256:'+'a'.repeat(64)+'"'
      ].join('\n'));
    }
    await page.waitForFunction(()=>latest.targets.some(t=>t.name==='lent-b'));
    await screen(390);
    assert(await page.isVisible('#retry-field'));
    assert.equal(await page.inputValue('#retry-preempted'),'stop');
    await page.selectOption('#retry-preempted','once');
    await page.selectOption('#destination','lent-a');
    assert(await page.isHidden('#retry-field'));
    await page.selectOption('#destination','auto');
    assert.equal(await page.inputValue('#retry-preempted'),'stop');
    await page.selectOption('#retry-preempted','once');
    await page.fill('#needs','kind:local');
    await page.fill('#shell','echo repeatable');
    const receipt=await dispatch('run','Completed');
    const detail=await read('runs/'+receipt.run);
    assert.equal(detail.run.retry_preempted,true);
    assert.equal(detail.run.retry_of,null);
    assert.equal(detail.run.target,'here');
    writeFileSync(env.XT_CONFIG,originalConfig);
    await page.waitForFunction(()=>!latest.targets.some(t=>t.name==='lent-b'));
    await page.locator('#submissions .submission').first().getByRole('button',{name:'Dismiss'}).click();
    console.log('VM handback retry consent and target reset verified at phone width.');
  }
  await screen(390);
  await page.selectOption('#destination','here');
  await page.fill('#shell','echo from-browser; exit 17');
  await page.fill('#duration','10s');
  await capture('submit');
  const submitted = await dispatch('run','Exit 17');
  assert.equal(submitted.exit,17);
  await page.locator('#submissions').getByRole('button',{name:'View run'}).click();
  await page.locator('#log').getByText('from-browser').waitFor();
  await page.keyboard.press('Escape');

  const script = "test ! -e unselected.txt && cat 'trip counts.csv'";
  const data = 'Junction,Trips\nNorth,124\nSouth,286\n';
  writeFileSync(join(root,'summary.sh'),script);
  writeFileSync(join(root,'trip counts.csv'),data);
  writeFileSync(join(root,'unselected.txt'),'local only');
  await screen(390);
  await page.selectOption('#destination','here');
  await page.selectOption('#input-mode','files');
  assert.equal(await page.inputValue('#files-policy'),'own');
  await page.fill('#shell','sh summary.sh');
  await page.fill('#file-patterns','    ');
  await page.click('#dispatch');
  assert(await page.isVisible('#composer'));
  await page.fill('#file-patterns','summary.sh\n*.csv');
  assert(await page.locator('#composer').evaluate(d => d.scrollWidth <= d.clientWidth));
  await capture('files-mobile');
  const fileRun = await dispatch('run','Completed');
  assert.equal(fileRun.exit,0);
  const detail = await read('runs/' + fileRun.run);
  assert.deepEqual(detail.run.files,{count:2,bytes:Buffer.byteLength(script + data)});
  validate('Detail',detail);
  await page.locator('#submissions .submission').first().getByRole('button',{name:'View run'}).click();
  await page.locator('#summary').getByText(/2 input files/).waitFor();
  await page.locator('#log').getByText('North,124').waitFor();
  await page.keyboard.press('Escape');

  await screen(390);
  await page.selectOption('#destination','build');
  await page.selectOption('#input-mode','none');
  assert(!await page.locator('#input-mode').evaluate(c => c.checkValidity()));
  await page.selectOption('#destination','here');
  assert(await page.locator('#input-mode').evaluate(c => c.checkValidity()));
  await page.fill('#shell','uname -sm');
  await capture('machine-phone');
  const machine = await dispatch('run','Completed');
  const report = await read('runs/' + machine.run);
  validate('Detail',report);
  assert.equal(report.run.no_source,true);
  assert.equal(report.run.files,null);
  await screen(1260);
  assert.equal(await page.inputValue('#input-mode'),'default');
  await page.selectOption('#input-mode','files');
  await page.selectOption('#destination','build');
  assert(!await page.locator('#files-policy').evaluate(c => c.checkValidity()));
  await page.selectOption('#files-policy','provider');
  assert(await page.locator('#files-policy').evaluate(c => c.checkValidity()));
  await page.fill('#file-patterns','summary.sh\n*.csv');
  await page.fill('#shell','sh summary.sh');
  await capture('files-desktop');
  await page.selectOption('#task','lease');
  assert(!await page.isVisible('#file-patterns'));
  assert.equal(await page.inputValue('#input-mode'),'default');
  await page.selectOption('#destination','here');
  await page.selectOption('#input-mode','none');
  await page.fill('#duration','60s');
  await capture('reserve');
  const reserved = await dispatch('lease','Completed');
  await page.locator('#leases').getByRole('button',{name:'Run here'}).click();
  await page.fill('#shell','echo held');
  const executed = await dispatch('exec','Completed');
  assert.equal(reserved.lease, executed.lease);
  assert.equal((await read('runs/' + executed.run)).run.no_source,true);
  await page.locator('#submissions .submission').first().getByRole('button',{name:'View run'}).click();
  await page.locator('#summary').getByText(/No source transfer/).waitFor();
  await page.keyboard.press('Escape');
  await page.locator('#leases').getByRole('button',{name:'Release slot'}).click();
  const released = await dispatch('release','Completed');
  assert.equal(reserved.lease,released.lease);
  await page.locator('#reservations').waitFor({state:'hidden'});
  for (const holder of ['foreground','watch']) {
    await page.setViewportSize({width:holder === 'watch' ? 390 : 1260,height:900});
    job = spawn(xt, holder === 'watch' ? ['watch','-t','here','--ttl','45s','--','true']
      : ['lease','--foreground','-t','here','--ttl','45s'],options);
    const stopped = once(job,'exit');
    const leases = page.locator('#leases');
    await leases.getByText(holder === 'watch' ? 'Reserved for xt watch' : /foreground client/).waitFor();
    await leases.getByText(/· ready/).waitFor();
    const snapshot = await read('snapshot');
    const lease = snapshot.leases.find(l=>l.holder===holder);
    validate('Lease',lease);
    assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
    assert.equal(await leases.getByRole('button',{name:'Run here'}).count(),holder === 'watch' ? 0 : 1);
    await leases.getByRole('button',{name:'Release slot'}).click();
    assert.equal((await dispatch('release','Completed')).lease,lease.id);
    assert.equal((await stopped)[0],0);
    await page.locator('#reservations').waitFor({state:'hidden'});
  }
  await screen(390);
  await page.selectOption('#task','session');
  await page.selectOption('#destination','here');
  await page.fill('#shell', 'echo ready; printf "Cafe\u0301 東京 👩🏽‍💻\\n"; read word; printf "\\033[32mgot %s\\033[0m\\n" "$word"; read next; printf "\\033[?1049h\\033[?2004h\\033[32mnext %s\\033[0m\\033]0;%1100000s\\007\\033[3;4Hrestored" "$next" ""; read paste; sleep 30');
  const session = await dispatch('session','Completed');
  async function attach() {
    await page.locator('#leases').getByRole('button',{name:'Attach'}).click();
    await page.locator('#terminal-status').getByText(/Connected/).waitFor();
    await page.locator('#screen').getByText(/ready/).waitFor();
    await page.locator('#screen .double-cell').getByText('👩🏽‍💻').waitFor();
    assert((await page.locator('#screen').textContent()).includes('Cafe\u0301 東京 👩🏽‍💻'));
    const widths = await page.evaluate(() => [document.getElementById('cell'),
      ...document.querySelectorAll('#screen .double-cell')].map(el => el.getBoundingClientRect().width));
    assert.equal(widths.length,4);
    assert(widths.slice(1).every(w => Math.abs(w - 2*widths[0]) < 1));
    assert(await page.locator('#terminal').evaluate(d => d.scrollWidth <= d.clientWidth));
  }
  await attach();
  await page.keyboard.type('crosstown');
  await page.keyboard.press('Enter');
  await page.locator('#screen .fg2').getByText('got crosstown').waitFor();
  await capture('mobile-terminal');
  await page.locator('#detach').click();
  await page.locator('#terminal').waitFor({state:'hidden'});
  await page.setViewportSize({width:1260,height:900});
  await attach();
  await page.locator('#screen .fg2').getByText('got crosstown').waitFor();
  await page.keyboard.type('check');
  await page.keyboard.press('Enter');
  await page.locator('#screen').getByText(/next check/).waitFor();
  await page.locator('#screen').getByText(/restored/).waitFor();
  const beforeDetach = await page.locator('#screen').textContent();
  assert.equal(beforeDetach.trimEnd(),'next check\n\n   restored');
  await page.locator('#detach').click();
  await page.locator('#terminal').waitFor({state:'hidden'});
  await page.locator('#leases').getByRole('button',{name:'Attach'}).click();
  await page.locator('#terminal-status').getByText(/Connected/).waitFor();
  await page.locator('#screen .fg2').getByText('next check').waitFor();
  assert.equal(await page.locator('#screen').textContent(),beforeDetach);
  assert(restores[1]>0 && restores[2]>1100000);
  await page.locator('#detach').click();
  await page.locator('#terminal').waitFor({state:'hidden'});
  // Ask the live API for a checkpoint beyond EOF, which forces the same
  // rewind as a correction to the worker's earlier window history. The
  // browser must discard the saved view and accept the returned offset.
  const streamPath = origin+'/v1/sessions/'+session.lease+'/restore';
  let rewound=false;
  await page.route(url=>url.href.startsWith(streamPath+'?from='),route=>{
    rewound=true;
    return route.continue({url:streamPath+'?from=999999999'});
  },{times:1});
  await page.locator('#leases').getByRole('button',{name:'Attach'}).click();
  await page.locator('#terminal-status').getByText(/Connected/).waitFor();
  await page.locator('#screen .fg2').getByText('next check').waitFor();
  assert(rewound);
  assert.equal(await page.locator('#screen').textContent(),beforeDetach);
  await page.locator('#detach').click();
  await page.locator('#terminal').waitFor({state:'hidden'});
  // Use a fresh document so no previous renderer can help.
  await page.goto('about:blank');
  await page.goto(link, {waitUntil:'domcontentloaded'});
  // Drop one byte before the cutover. Even with a well-formed key, the
  // browser must keep input disabled and discard the incomplete view.
  const lease = (await read('snapshot')).leases.find(l => l.id===session.lease);
  const frame = (name, data) => 'event: '+name+'\ndata: '+JSON.stringify(data)+'\n\n';
  const attempts = terminalReplies.length;
  await page.route(streamPath, route => route.fulfill({
    contentType:'text/event-stream',
    body:frame('restoring',{version:1,run:lease.run,offset:0,length:2})+
      frame('output',{offset:0,data:'YQ=='})+
      frame('attached',{version:1,run:lease.run,offset:2,attachment:'a'.repeat(32)})
  }), {times:1});
  await page.locator('#leases').getByRole('button',{name:'Attach'}).click();
  await page.locator('#terminal-status').getByText(/Connection lost/).waitFor();
  assert(await page.locator('#keyboard').isDisabled());
  assert.equal(await page.locator('#screen').textContent(),'');
  await page.locator('#terminal-keys button').first().click();
  await page.locator('#detach').click();
  await page.locator('#terminal').waitFor({state:'hidden'});
  assert.equal(terminalReplies.length,attempts);
  await page.locator('#leases').getByRole('button',{name:'Attach'}).click();
  await page.locator('#terminal-status').getByText(/Connected/).waitFor();
  await page.locator('#screen .fg2').getByText('next check').waitFor();
  assert.equal(await page.locator('#screen').textContent(),beforeDetach);
  assert.deepEqual(restores.slice(4),[0,0]);
  await capture('desktop-terminal');
  await page.locator('#keyboard').evaluate(input => {
    const clipboardData = new DataTransfer();
    clipboardData.setData('text/plain','Résumé');
    input.dispatchEvent(new ClipboardEvent('paste',{clipboardData, cancelable:true}));
  });
  await page.locator('#detach').click();
  await page.locator('#terminal').waitFor({state:'hidden'});
  await page.setViewportSize({width:390,height:900});
  await page.locator('#leases').getByRole('button',{name:'End session'}).click();
  const stopped = await dispatch('release','Completed');
  assert.equal(session.lease,stopped.lease);
  await page.locator('#reservations').waitFor({state:'hidden'});
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), 390);
  // Send a real request through a disposable worker and a new loopback listener.
  const service = createServer((req,res) => res.end('worker-ready'));
  service.listen(0, '127.0.0.1');
  await once(service, 'listening');
  try {
    const spare = createServer();
    spare.listen(0, '127.0.0.1');
    await once(spare, 'listening');
    const local = spare.address().port;
    await new Promise(resolve => spare.close(resolve));
    const remote = service.address().port;
    await screen(390);
    await page.selectOption('#task','session');
    assert.equal(await page.inputValue('#destination'),'auto');
    assert(await page.isHidden('#ports'));
    await page.selectOption('#destination','studio');
    await page.fill('#shell','npm run dev');
    await page.fill('#duration','2h');
    await page.fill('#ports','8080:80,8080');
    await page.click('#dispatch');
    assert(await page.locator('#ports').evaluate(el => !el.validity.valid));
    await page.selectOption('#destination','here');
    assert(await page.isHidden('#ports'));
    await page.selectOption('#destination','studio');
    assert.equal(await page.inputValue('#ports'),'');
    await page.fill('#ports','8080:3000');
    assert(await page.locator('#composer').evaluate(d => d.scrollWidth <= d.clientWidth));
    await capture('session-ports');
    await page.fill('#shell','sleep 40');
    await page.fill('#duration','45s');
    await page.fill('#ports',local + ':' + remote);
    const tunnel = await dispatch('session','Completed');
    await page.locator('#leases').getByText('127.0.0.1:' + local + ' → ' + remote).waitFor();
    const reply = await fetch('http://127.0.0.1:' + local, {
      signal:AbortSignal.timeout(8000), headers:{Connection:'close'}
    });
    assert.equal(await reply.text(),'worker-ready');
    await page.locator('#leases').getByRole('button',{name:'End session'}).click();
    assert.equal((await dispatch('release','Completed')).lease,tunnel.lease);
    await page.locator('#reservations').waitFor({state:'hidden'});
  } finally {
    service.close();
  }
  // Drop one real submission reply after the server accepted it.
  // The UI must recover the same operation under the same key.
  await screen(1260);
  await page.selectOption('#destination','here');
  await page.fill('#shell','echo ran >>browser-count');
  let lostKey;
  await page.route('**/v1/requests/*',async route => {
    const result = await route.fetch();
    assert(result.ok());
    lostKey = (await result.json()).id;
    await route.abort('failed');
  },{times:1});
  await page.locator('#dispatch').click();
  const firstCard = page.locator('#submissions .submission').first();
  const retry = firstCard.getByRole('button',{name:'Check again'});
  await retry.waitFor();
  const recovered = page.waitForResponse(r => r.request().method() === 'POST' && r.url().endsWith(lostKey));
  await retry.click();
  assert.equal((await (await recovered).json()).id,lostKey);
  await firstCard.getByText(/Completed/).waitFor();
  assert.equal(readFileSync(join(root,'browser-count'),'utf8'),'ran\n');
  // Enrol only after all job tests. A real private key must never be needed.
  await page.click('#tab-devices');
  const roster = page.locator('#roster');
  await roster.getByText('Local only').waitFor();
  const pair = () => generateKeyPairSync('ed25519');
  const id = key => key.publicKey.export({format:'der',type:'spki'}).subarray(-32).toString('hex');
  const signer = pair(), admin = id(signer), device = id(pair()), other = id(pair());
  const dir = join(env.XT_STATE_DIR,'identity');
  mkdirSync(dir,{mode:0o700});
  writeFileSync(join(dir,'pin.json'), JSON.stringify({admin,device}));
  const publish = (revision,devices) => {
    const payload = JSON.stringify(['crosstown/roster/v1',admin,revision,devices]);
    const signature = sign(null, Buffer.from(payload), signer.privateKey).toString('hex');
    writeFileSync(join(dir,'roster-'+String(revision).padStart(20,'0')+'.json'), JSON.stringify({revision,devices,signature}));
  };
  const worker = id(pair());
  appendFileSync(env.XT_CONFIG,[
    '', '[targets.lab]', 'kind="xtd"', 'host="127.0.0.1:' + stub.address().port + '"', 'worker_queue=true',
    'worker_device="'+worker+'"', 'work_dir='+JSON.stringify(join(root,'paired-worker')), 'slots=1','auto=false'
  ].join('\n'));
  publish(1,[device,other,worker].sort());
  await roster.getByText('This device is trusted').waitFor();
  await roster.locator('summary').click();
  await roster.getByText(other).waitFor();
  await page.setViewportSize({width:390,height:900});
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth),390);
  const trusted = await read('snapshot');
  validate('Snapshot',trusted);
  assert.deepEqual(trusted.roster,JSON.parse(execFileSync(xt,['device','status','--json'],options)));
  // The browser only reviews a simulated direct worker. Intercept the
  // submission before dispatch so no keychain or worker is needed here.
  async function reviewShare() {
    await screen(390);
    await page.selectOption('#task','session');
    await page.selectOption('#destination','lab');
    await page.fill('#shell','bash -i');
    assert.equal(await page.inputValue('#share-device'),'');
    assert.equal(await page.locator('#share-device option').count(),2);
    await page.selectOption('#share-device',other);
    assert.equal(await page.locator('#share-key').textContent(),other);
    assert(await page.locator('#composer').evaluate(d => d.scrollWidth <= d.clientWidth));
  }
  await reviewShare();
  await page.selectOption('#destination','here');
  assert(await page.isHidden('#share-device'));
  await page.selectOption('#destination','lab');
  assert.equal(await page.inputValue('#share-device'),'');
  await page.selectOption('#share-device',other);
  assert(await page.locator('#dispatch').evaluate(el => {
    const rect = el.getBoundingClientRect();
    return document.elementFromPoint(rect.x + rect.width/2,rect.y + rect.height/2) === el;
  }));
  await capture('terminal-share');
  const shared = page.waitForRequest(r => r.method()==='POST' && r.url().includes('/v1/requests/'));
  await page.route('**/v1/requests/*',route=>route.fulfill({status:403,body:''}),{times:1});
  await page.click('#dispatch');
  const proposed = (await shared).postDataJSON();
  validate('Submission',proposed);
  assert.deepEqual(proposed.arguments.share,[other]);
  assert.equal(proposed.arguments.target,'lab');
  await page.getByText(/Request refused/).first().waitFor();
  await reviewShare();
  publish(2,[other]);
  await roster.getByText('This device was revoked').waitFor();
  assert(await page.isDisabled('#dispatch'));
  assert(await page.isVisible('#share-changed'));
  assert.equal(await page.locator('#share-key').textContent(),'');
  await page.click('#abandon');
  const changed = (await read('snapshot')).roster;
  validate('Roster',changed);
  assert.deepEqual(changed.devices,[other]);
  assert.equal(changed.status,'revoked');
  assert.equal(changed.revision,'2');
  writeFileSync(join(dir,'roster-00000000000000000003.json'),'{}');
  await roster.getByText('Cannot verify device trust').waitFor();
  assert.equal(await roster.locator('code').count(),0);
  const packets = await Promise.all(terminalReplies);
  assert.deepEqual(errors, []);
  assert(packets.some(p => p.action.rows > 0 && p.action.columns > 0));
  assert.equal(packets.filter(p => p.action.data &&
    Buffer.from(p.action.data,'base64').toString() === '\x1b[200~Résumé\x1b[201~').length,1);
  assert.equal(packets.filter(p => p.action.detach).length, 5);
}

const timeout = setTimeout(() => {
  job?.kill();
  ui?.kill();
  browser?.close();
  process.exitCode = 1;
}, 90000);
try {
  stub.listen(0, '127.0.0.1');
  await once(stub, 'listening');
  const git = args => execFileSync('git', args, options);
  git(['init', '-q']);
  git(['-c', 'user.name=test', '-c', 'user.email=example@example.invalid', '-c', 'commit.gpgsign=false',
    'commit', '--allow-empty', '-qm', 'sample']);
  writeFileSync(join(root, '.git/info/exclude'), '*\n');
  writeFileSync(env.XT_CONFIG, [
    '[targets.here]', 'kind="local"', 'slots=1',
    '[targets.studio]', 'kind="ssh"', 'host="stand-in.invalid"', 'auto=false', 'slots=1',
    'wake={mac="02:11:22:33:44:55",broadcast="127.0.0.1",wait="40s"}',
    'ssh=[' + JSON.stringify(fileURLToPath(new URL('./fake-ssh',import.meta.url))) + ']',
    'work_dir=' + JSON.stringify(join(root,'owned-worker')),
    '[providers.github]', 'tags=["pool=west"]',
    '[targets.build]', 'tags=["sdk=16.10"]', 'kind="github"', 'repo="only/test"', 'runs_on="test"',
    'minimum_minutes=18', 'price_per_minute="0.50usd"', 'api_url="http://127.0.0.1:' + stub.address().port + '"',
    'push_url=' + JSON.stringify(join(root, 'offline.git')),
    '[providers.shared]', 'billing="org:other"', 'reconcile_usage=true',
    '[targets.metered]', 'kind="github"', 'repo="other/runs"', 'runs_on="test"', 'provider="shared"', 'auto=false',
    'included_minutes=20', 'price_per_minute="0.50usd"', 'api_url="http://127.0.0.1:' + stub.address().port + '"',
    '[members.matt]', 'devices=["local"]', 'budget="5usd"', 'team="tools"',
    '[teams.tools]', 'budget="7usd"',
    '[groups]', 'builders=["here","build"]'
  ].join('\n'));
  const client = spawn(xt, ['left','metered','--timeout','1m'],options);
  assert.equal((await once(client,'close'))[0],0);
  assert.equal(bills,1);
  const probe = JSON.parse(execFileSync(xt, ['targets', '--probe', 'here'], options));
  assert(probe.software.tools.git);
  ui = spawn(xt, ['ui', '--approvals', '--controls', '--submit'], options);
  const link = await new Promise((resolve, reject) => {
    ui.stdout.once('data', chunk => resolve(chunk.toString().trim()));
    ui.once('error', reject);
    ui.once('exit', () => reject(Error('console exited before startup')));
  });
  browser = await chromium.launch({ headless: true, executablePath: process.env.XT_TEST_CHROMIUM });
  await exercise(await browser.newPage(), link);
  assert.equal(bills,1);
  console.log('Console passed at 1260 and 390 px. History, approvals, holds, cancellation, selected inputs, submission, leases, terminal reattachment, loopback forwarding and device trust verified.');
} finally {
  clearTimeout(timeout);
  for (const proc of [job, ui]) {
    if (proc?.pid && proc.exitCode == null && proc.signalCode == null) {
      const stopped = once(proc, 'exit');
      proc.kill();
      await stopped;
    }
  }
  await browser?.close();
  stub.close();
  rmSync(root, { recursive: true, force: true });
}
