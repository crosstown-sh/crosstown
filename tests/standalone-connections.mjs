// Exercise the actual bundled UI with no credentials or remote providers.
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {spawn,execFileSync} from 'node:child_process';
import {once} from 'node:events';
import {createHash,generateKeyPairSync} from 'node:crypto';
import {appendFileSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {xt,tray} from './common/ui-binaries.mjs';
const require = createRequire(import.meta.url);
const {chromium} = require('playwright');
const root = realpathSync(mkdtempSync(join(tmpdir(),'xt-library-')));
const env = {HOME:root,PATH:'/bin:/usr/bin',TMPDIR:root,XT_CONFIG:join(root,'targets.toml'),XT_STATE_DIR:join(root,'state'),
  XT_TAILSCALE_FALLBACKS:''};
const opts = {cwd:root,env,stdio:['ignore','pipe','pipe']};
const cli = (...args) => JSON.parse(execFileSync(xt,[...args,'--json'],opts));
const servers = [], errors = [];
let browser, lastLink;
async function launch(args) {
  const ui = spawn(xt,['ui',...args],opts);
  servers.push(ui);
  const link = await new Promise((resolve,reject) => {
    ui.stdout.once('data',b => resolve(b.toString().trim()));
    ui.once('exit',() => reject(Error('Failed to start UI')));
  });
  lastLink = link;
  const page = await browser.newPage({viewport:{width:1320,height:885}});
  page.setDefaultTimeout(8000);
  page.on('pageerror',e => errors.push(e.message));
  await page.goto(link + '/connections',{waitUntil:'domcontentloaded'});
  await page.locator('#connection.live').waitFor();
  await page.locator('[data-service=github]').waitFor();
  assert.equal(new URL(page.url()).hash,'');
  return page;
}
try {
  // Start the first-run path with neither a configuration nor a credential.
  assert.throws(()=>lstatSync(env.XT_CONFIG),{code:'ENOENT'});
  mkdirSync(join(root,'bin'));
  env.PATH = join(root,'bin') + ':' + env.PATH;
  // A machine check asks for the platform, cores, memory and home in one call.
  writeFileSync(join(root,'bin','ssh'),`#!/bin/sh
echo "$*" >> "$HOME/ssh-calls"
case "$*" in
  *getconf*studio*|*studio*getconf*) printf 'Darwin arm64\\n10\\n34359738368\\n/Users/ci\\n' ;;
  *getconf*) printf 'Linux aarch64\\n8\\n17179869184\\n/home/ci\\n' ;;
  *) echo "Linux aarch64" ;;
esac
`,{mode:0o700});
  // An OpenSSH public key made here, so no fixture key is checked in.
  const raw = generateKeyPairSync('ed25519').publicKey.export({format:'der',type:'spki'}).subarray(-32);
  const sshString = b => Buffer.concat([Buffer.from([0,0,0,b.length]),b]);
  const hostKey = 'ssh-ed25519 ' + Buffer.concat([sshString(Buffer.from('ssh-ed25519')),sshString(raw)]).toString('base64');
  writeFileSync(join(root,'tailscale.json'),JSON.stringify({BackendState:'Running',
    Self:{HostName:'here',DNSName:'here.private.example.',OS:'macOS',Online:true},
    Peer:{one:{HostName:'box',DNSName:'box.private.example.',OS:'linux',Online:true,Tags:['tag:crosstown','tag:arm'],sshHostKeys:[hostKey]},
      two:{HostName:'studio',DNSName:'studio.private.example.',OS:'macOS',Online:true},
      three:{HostName:'phone',DNSName:'phone.private.example.',OS:'iOS',Online:true}}}));
  writeFileSync(join(root,'bin','tailscale'),`#!/bin/sh
test "$*" = "status --json" || exit 1
exec /bin/cat "$HOME/tailscale.json"
`,{mode:0o700});
  const cloudData = join(root,'cloud-data');
  const cloudCalls = join(root,'cloud-calls');
  const cloudHost = id => JSON.stringify({Reservations:[{Instances:[{InstanceId:id,State:{Name:'running'},
    PublicIpAddress:'203.0.113.25',Tags:[{Key:'Name',Value:'lab'},{Key:'owner',Value:'sensitive'}]}]}]});
  writeFileSync(cloudData,cloudHost('i-001'));
  for (const program of ['aws','linode-cli','vultr-cli']) writeFileSync(join(root,'bin',program),'#!/bin/sh\necho "$*" >> "$HOME/cloud-calls"\n/bin/cat "$HOME/cloud-data"\n',{mode:0o700});
  mkdirSync(join(root,'.ssh'));
  writeFileSync(join(root,'.ssh','config'),'Host builder\n');
  browser = await chromium.launch({headless:true,executablePath:process.env.XT_TEST_CHROMIUM});
  const firstSetup = await launch(['--connections']);
  assert.throws(()=>lstatSync(env.XT_CONFIG),{code:'ENOENT'});
  await firstSetup.click('[data-service=local]');
  await firstSetup.fill('#connect-fields [name=name]','desk');
  await firstSetup.fill('#connect-fields [name=slots]','2');
  await firstSetup.selectOption('#connect-fields [name=placement]','automatic');
  await firstSetup.getByRole('button',{name:'Preview',exact:true}).click();
  await firstSetup.locator('#connect-review').filter({hasText:'2 slots · Automatic placement'}).waitFor();
  assert.throws(()=>lstatSync(env.XT_CONFIG),{code:'ENOENT'});
  await firstSetup.getByRole('button',{name:'Save connection',exact:true}).click();
  await firstSetup.locator('#connection-result').filter({hasText:'Saved desk'}).waitFor();
  await firstSetup.close();
  const list = cli('connections');
  assert.deepEqual(list.targets.map(t=>[t.name,t.slots,t.auto]),[['desk',2,true]]);
  const hello = execFileSync(xt,['run','--no-source','--','echo "hello from slot $XT_SLOT"'],opts);
  assert.match(hello.toString(),/^hello from slot [12]\n$/);
  if (tray) {
    const link = join(root,'.local/bin/xt');
    assert.throws(()=>lstatSync(link),{code:'ENOENT'});
    execFileSync(tray,['--link-xt'],opts);
    assert.equal(realpathSync(link),realpathSync(xt));
    assert.deepEqual(JSON.parse(execFileSync(link,['connections','--json'],opts)),list);
    execFileSync(tray,['--unlink-xt'],opts);
    assert.throws(()=>lstatSync(link),{code:'ENOENT'});
  }
  const proposal = cli('connect','tesser','--name','fast','--set','repo=team/runs','--set','tags=render,sdk=16.10','--request');
  assert.equal(proposal.written,false);
  const reader = await launch([]);
  assert.equal(await reader.locator('.proposal').count(),0);
  // A view-only console keeps the form readable and says where adding lives.
  assert(await reader.isDisabled('#add-target'));
  assert.match(await reader.textContent('#add-unlock'),/Connections… in the Crosstown menu or run xt ui --connections/);
  await reader.click('[data-service=github]');
  assert(await reader.isDisabled('#connect-submit'));
  assert.match(await reader.textContent('#connect-unlock'),/xt ui --connections.*xt connect github/);
  await reader.close();
  assert.equal(cli('check-connection','desk','--request').status,'pending_review');
  const page = await launch(['--connections']);
  const Ajv = require('ajv/dist/2020.js');
  const {components} = require('../docs/local-api.json');
  const ajv = new Ajv({strict:false});
  const validate = (name,data) => {
    const check = ajv.compile({components,$ref:'#/components/schemas/' + name});
    assert(check(data),JSON.stringify(check.errors));
  };
  const library = await page.evaluate(async () => (await request('/v1/connections')).json());
  validate('ConnectionLibrary',library);
  assert.deepEqual(library.services,list.services.map(({configured,...rest}) => rest));
  validate('Snapshot',await page.evaluate(() => latest));
  await page.getByText('Open request · Local client wants to test desk').click();
  assert((await page.textContent('#effect')).includes('capacity'));
  assert.equal(cli('connections').targets[0].last_check,null);
  const checked = page.waitForResponse(r => r.url().endsWith('/desk/test-connection'));
  await page.click('#apply');
  const report = await (await checked).json();
  validate('ConnectionCheck',report);
  assert.equal(report.passed,true);
  await page.locator('#ack').filter({hasText:'Passed'}).waitFor();
  await page.click('#back');
  await page.locator('#machines .connection-ok').waitFor();
  assert.equal(await page.locator('.proposal').count(),1);
  assert.deepEqual(cli('connections').targets[0].last_check,report);
  const cards = page.locator('.service-card');
  // The catalogue plus paired workers, the SSH host finder and raw TOML.
  assert.equal(await cards.count(),list.services.length + 3);
  assert.equal(await page.locator('[data-service=tailnet-find]').count(),0);
  if (process.env.XT_TEST_SCREENSHOT) await page.screenshot({path:process.env.XT_TEST_SCREENSHOT});
  const contents = () => readFileSync(env.XT_CONFIG,'utf8');
  const before = contents();
  await page.click('[data-service=local]');
  await page.fill('#connect-fields [name=hours]','19:00-08:00');
  await page.fill('#connect-fields [name=idle_for]','10m');
  await page.selectOption('#connect-fields [name=power]','mains-only');
  await page.click('#connect-submit');
  await page.locator('#connect-edit').waitFor();
  for (const condition of ['19:00-08:00 UTC','Idle time · 10m','Mains power only']) {
    assert((await page.textContent('#connect-review')).includes(condition));
  }
  await page.click('#connect-close');
  assert.equal(contents(),before);
  await page.click('[data-category=Networks]');
  assert.equal(await cards.count(),3);
  await page.click('[data-category=""]');
  await page.keyboard.press('/');
  await page.keyboard.type('tesser');
  assert.equal(await cards.count(),1);
  await page.click('.proposal');
  assert.equal(await page.inputValue('#connect-fields [name=slots]'),'1');
  assert.equal(await page.inputValue('#connect-fields [name=placement]'),'explicit');
  assert.equal(await page.inputValue('#connect-fields [name=included_minutes]'),'0');
  await page.fill('#connect-fields [name=included_minutes]','75');
  assert.equal(await page.inputValue('#connect-fields [name=tags]'),'render,sdk=16.10');
  await page.fill('#connect-fields [name=provider_tags]','region=west');
  assert.equal(await page.inputValue('#connect-fields [name=repo]'),'team/runs');
  await page.click('#connect-submit');
  await page.locator('#connect-edit').waitFor();
  for (const tag of ['render','sdk=16.10','region=west','pool=tesser']) assert((await page.textContent('#connect-review')).includes(tag));
  validate('TargetChange',{target:{source:'catalog',setup:{name:'fast',service:'tesser',fields:{repo:'team/runs'}}}});
  assert.equal(contents(),before);
  appendFileSync(env.XT_CONFIG,'# concurrent change\n');
  await page.click('#connect-submit');
  await page.locator('#connect-error').filter({hasText:'changed'}).waitFor();
  assert(!contents().includes('fast'));
  await page.click('#connect-submit');
  await page.locator('#connect-edit').waitFor();
  await page.click('#connect-submit');
  await page.locator('#machines').getByText('fast',{exact:true}).waitFor();
  assert.equal(await page.locator('.proposal').count(),0);
  assert.deepEqual(cli('connections','--search','tesser').services[0].configured,['fast']);
  assert(contents().includes('# concurrent change'));
  assert(contents().includes('included_minutes = 75'));
  // Each target is listed once, under Targets, with its tags by source.
  const fastCard = page.locator('#machines > .item').filter({has:page.getByText('fast',{exact:true})});
  assert.equal(await fastCard.count(),1);
  const fastTags = await fastCard.locator('.capabilities').textContent();
  assert(fastTags.includes('Provider tags') && fastTags.includes('region=west'));
  assert(fastTags.includes('Target tags') && fastTags.includes('sdk=16.10'));
  const fast = cli('connections','--search','tesser').targets[0];
  assert.equal(fast.slots,1);
  assert.equal(fast.auto,false);
  assert.deepEqual(fast.provider_tags,['region=west']);
  assert(fast.target_tags.includes('render') && fast.target_tags.includes('pool=tesser'));
  await page.fill('#library-query','');
  await page.setViewportSize({width:390,height:810});
  await page.click('[data-service=aws]');
  assert(await page.isVisible('#connect-fields [name=platform]'));
  await page.getByRole('button',{name:'Choose an SSH alias'}).click();
  await page.getByLabel('Available destinations').selectOption({label:'builder'});
  const host = page.locator('#connect-fields [name=host]');
  const platform = page.locator('#connect-fields [name=platform]');
  assert.equal(await host.inputValue(),'builder');
  assert.throws(()=>readFileSync(join(root,'ssh-calls')),{code:'ENOENT'});
  const platformAction=page.getByRole('button',{name:'Detect platform on builder'});
  const inspection=page.waitForResponse(r=>r.url().endsWith('/onboarding/discover'));
  await platformAction.click();
  const observed = await (await inspection).json();
  validate('ConnectionDestinations',observed);
  if (tray && process.platform==='darwin') assert.equal(observed.items[0].worker,'available');
  await page.locator('.platform-lookup').filter({hasText:'linux-arm64'}).waitFor();
  assert.equal(await platform.inputValue(),'linux-arm64');
  assert.match(readFileSync(join(root,'ssh-calls'),'utf8'),/-- builder uname -sm\n$/);
  await page.fill('#connect-fields [name=work_dir]','/home/ci/crosstown');
  await page.fill('#connect-fields [name=tags]','graphics, sim:ios');
  await page.click('#connect-submit');
  await page.locator('#connect-review').filter({hasText:'builder · linux-arm64 · /home/ci/crosstown'}).waitFor();
  assert((await page.textContent('#connect-review')).includes('graphics · sim:ios'));
  assert.equal(contents().includes('[targets.aws]'),false);
  await page.click('#connect-edit');
  await host.fill('manual');
  assert(await platformAction.isHidden());
  assert.equal(await page.getByLabel('Available destinations').inputValue(),'');
  assert.equal(await platform.inputValue(),'');
  await page.click('#connect-close');
  assert.throws(()=>readFileSync(cloudCalls),{code:'ENOENT'});
  await page.click('[data-service=aws]');
  assert((await page.textContent('.cloud-lookup')).includes('aws ec2 describe-instances'));
  const providerLookup = page.waitForResponse(r=>r.url().endsWith('/onboarding/discover'));
  await page.getByRole('button',{name:'Find running hosts'}).click();
  const listedCloud = await (await providerLookup).json();
  validate('ConnectionDestinations',listedCloud);
  assert(!JSON.stringify(listedCloud).includes('sensitive'));
  await page.getByLabel('Available destinations').selectOption({label:'lab · i-001 · 203.0.113.25'});
  await page.getByLabel('SSH user (optional)').fill('builder');
  assert.equal(await host.inputValue(),'builder@203.0.113.25');
  const sshBefore = readFileSync(join(root,'ssh-calls'),'utf8');
  const identify = page.getByRole('button',{name:'Detect platform on builder@203.0.113.25',exact:true});
  writeFileSync(cloudData,cloudHost('i-changed'));
  await identify.click();
  await page.locator('.platform-lookup').filter({hasText:'Instance or address changed'}).waitFor();
  assert.equal(readFileSync(join(root,'ssh-calls'),'utf8'),sshBefore);
  assert.equal(await platform.inputValue(),'');
  writeFileSync(cloudData,cloudHost('i-001'));
  await identify.click();
  await page.locator('.platform-lookup').filter({hasText:'linux-arm64'}).waitFor();
  assert.equal(await platform.inputValue(),'linux-arm64');
  assert.equal(readFileSync(cloudCalls,'utf8').trim().split('\n').length,3);
  assert(await page.locator('#connect-dialog').evaluate(el=>el.scrollWidth<=el.clientWidth));
  await page.getByLabel('SSH user (optional)').fill('other');
  assert.equal(await platform.inputValue(),'');
  await page.getByRole('button',{name:'Choose an SSH alias'}).click();
  await page.getByLabel('Available destinations').selectOption({label:'builder'});
  assert.equal(await host.inputValue(),'builder');
  assert(await page.getByLabel('SSH user (optional)').isHidden());
  assert.equal(await platform.inputValue(),'');
  await page.click('#connect-close');
  for (const [service, response, expected] of [
    ['linode',[{id:42,label:'desk',status:'running',ipv4:['10.0.0.1','203.0.113.27'],tags:['sensitive']}],'desk · 42 · 203.0.113.27'],
    ['vultr',{instances:[{id:'id-7',label:'desk',status:'active',power_status:'running',main_ip:'203.0.113.27',tags:['sensitive']}],meta:{total:1}},'desk · id-7 · 203.0.113.27']
  ]) {
    writeFileSync(cloudData,JSON.stringify(response));
    await page.click('[data-service='+service+']');
    if (service==='vultr') {
      writeFileSync(cloudData,JSON.stringify({...response,meta:{total:501}}));
      await page.getByRole('button',{name:'Find running hosts'}).click();
      await page.locator('.destinations').filter({hasText:'Check the Vultr CLI'}).waitFor();
      assert.equal(await page.getByLabel('Available destinations').count(),0);
      assert.equal(await host.inputValue(),'');
      writeFileSync(cloudData,JSON.stringify(response));
    }
    const lookup = page.waitForResponse(r=>r.url().endsWith('/onboarding/discover'));
    await page.getByRole('button',{name:'Find running hosts'}).click();
    const inventory = await (await lookup).json();
    validate('ConnectionDestinations',inventory);
    assert(!JSON.stringify(inventory).includes('sensitive'));
    await page.getByLabel('Available destinations').selectOption({label:expected});
    assert.equal(await host.inputValue(),'203.0.113.27');
    assert.equal(readFileSync(cloudCalls,'utf8').trim().split('\n').at(-1),
      service==='linode' ? 'linodes list --json --all-rows' : 'instance list --per-page 500 --output json');
    assert(await page.locator('#connect-dialog').evaluate(el=>el.scrollWidth<=el.clientWidth));
    await page.click('#connect-close');
  }
  // The Tailscale card finds every machine, checks them and adds the chosen ones.
  const beforeFinder = contents();
  const machinesFound = page.waitForResponse(r=>r.url().endsWith('/onboarding/machines'));
  await page.click('[data-service=tailscale]');
  const found = await machinesFound;
  assert.deepEqual(found.request().postDataJSON(),{source:'tailnet',check:true});
  const machines = await found.json();
  validate('Machines',machines);
  assert.deepEqual(machines.machines.map(m=>[m.device,m.skip ?? m.check.status]),
    [['box','reachable'],['studio','reachable'],['phone','unsupported_os']]);
  const finder = page.locator('#connect-fields .machine-finder');
  await finder.filter({hasText:'Found 2 machines on your tailnet, 2 new.'}).waitFor();
  const boxRow = page.getByRole('checkbox',{name:/^box · linux-arm64 · 8 cores · 16 GiB · Tailscale SSH/});
  const studioRow = page.getByRole('checkbox',{name:/^studio · macos-arm64/});
  assert(await boxRow.isChecked(),'tag:crosstown starts selected');
  assert(!await studioRow.isChecked());
  assert.equal(await page.getByLabel('Slots for box').inputValue(),'2');
  assert.match(await finder.textContent(),/Tags · crosstown, arm/);
  assert.match(await finder.textContent(),/Skipped · 1/);
  await studioRow.check();
  await page.getByLabel('Target name for studio').fill('mac');
  await page.getByRole('button',{name:'Preview',exact:true}).click();
  const machineReview = page.locator('#connect-review');
  await machineReview.filter({hasText:'Host key from your tailnet · SHA256:'}).waitFor();
  assert.match(await machineReview.textContent(),/^Add 2 targets[\s\S]*boxssh · 2 slots · Named runs only[\s\S]*Host key from your tailnet[\s\S]*macssh · 2 slots/);
  assert(await page.locator('#connect-dialog').evaluate(el=>el.scrollWidth<=el.clientWidth));
  assert.equal(contents(),beforeFinder,'a review writes nothing');
  await page.click('#connect-close');
  // The tray's “new machines” item opens the finder directly.
  const fromTray = await browser.newPage({viewport:{width:390,height:844}});
  fromTray.setDefaultTimeout(8000);
  fromTray.on('pageerror',e => errors.push(e.message));
  await fromTray.goto(lastLink + '/tailnet',{waitUntil:'domcontentloaded'});
  await fromTray.locator('#connect-dialog[open] .machine-finder').filter({hasText:'Found 2 machines'}).waitFor();
  assert.equal(await fromTray.textContent('#connect-title'),'Tailscale');
  assert.equal(new URL(fromTray.url()).hash,'');
  await fromTray.close();
  // A name typed by hand still works, for a device this computer can't list.
  await page.click('[data-service=tailscale]');
  await page.getByRole('button',{name:'Enter a tailnet name instead'}).click();
  await page.getByRole('button',{name:'Choose a tailnet device'}).click();
  await page.getByLabel('Available destinations').selectOption({label:'box'});
  assert.equal(await host.inputValue(),'box.private.example');
  let release;
  const gate = new Promise(resolve=>{release=resolve;});
  const endpoint = '**/v1/onboarding/discover';
  const delayed = async route=>{
    await gate;
    await route.fulfill({json:{version:1,items:[{label:'box',fields:{host:'box.private.example',platform:'linux-x64'},worker:'available'}],next:null}});
  };
  await page.route(endpoint,delayed);
  const inspecting = page.waitForRequest(r=>r.url().endsWith('/onboarding/discover'));
  const inspected = page.waitForResponse(r=>r.url().endsWith('/onboarding/discover'));
  await page.getByRole('button',{name:'Detect platform on box.private.example'}).click();
  assert.deepEqual((await inspecting).postDataJSON(),{service:'tailscale',inspect:'box.private.example'});
  await host.fill('manual');
  await platform.selectOption('macos-arm64');
  release();
  await (await inspected).finished();
  await page.unroute(endpoint,delayed);
  assert.equal(await platform.inputValue(),'macos-arm64');
  await page.click('#connect-close');
  assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  await page.locator('#tabs button').first().click();
  await page.locator('#activity').waitFor();
  assert(await page.isHidden('#connections'));
  await page.click('#connections-nav');
  await page.click('[data-service=github]');
  const lookup = page.getByRole('button',{name:'Find private repositories'});
  // No ambient GITHUB_TOKEN, so the real route must stop before network I/O.
  await lookup.click();
  await page.locator('.destinations').filter({hasText:'gh auth login'}).waitFor();
  const queries = [];
  await page.route('**/v1/onboarding/discover',async route => {
    const args = route.request().postDataJSON();
    queries.push(args);
    const repo = 'team/builds-' + args.page;
    await route.fulfill({json:{version:1,items:[{label:repo,fields:{repo,branch:'release/jobs'}}],next:args.page === 1 ? 2 : null}});
  });
  await page.selectOption('#connect-fields [name=auth]','github-cli');
  await lookup.click();
  await page.locator('.destinations').getByText('Next',{exact:true}).click();
  await page.getByLabel('Available destinations').selectOption({label:'team/builds-2'});
  assert.deepEqual(queries,[1,2].map(page => ({service:'github',auth:'github-cli',page})));
  assert.equal(await page.inputValue('#connect-fields [name=repo]'),'team/builds-2');
  assert.equal(await page.inputValue('#connect-fields [name=branch]'),'release/jobs');
  await page.selectOption('#connect-fields [name=auth]','keychain');
  assert(await lookup.isHidden());
  await page.click('#connect-submit');
  await page.locator('#connect-edit').waitFor();
  await page.click('#connect-submit');
  await page.locator('#machines').getByText('xt login github-login --token-stdin').waitFor();
  assert(contents().includes('release/jobs'));
  await page.getByRole('button',{name:'Test connection to fast',exact:true}).click();
  await page.click('#apply');
  await page.locator('#ack').filter({hasText:'Failed'}).waitFor();
  await page.click('#back');
  await page.locator('#machines .connection-failed').waitFor();
  await page.click('[data-service=executor]');
  const field = name => page.locator('#connect-fields [name=' + name + ']');
  assert(await field('client_id').isHidden());
  await field('auth').selectOption('oauth');
  assert.equal(await field('port').inputValue(),'28711');
  for (const [name,value] of Object.entries({adapter:'/opt/unused',account:'team',token_env:'BUILD_TOKEN',
    included_minutes:'55',max_job_minutes:'10',client_id:'public',authorize_url:'https://accounts.example.org/authorize',
    token_url:'https://accounts.example.org/token',scopes:'jobs:read jobs:run'})) await field(name).fill(value);
  await field('runtime').selectOption('container');
  await field('slots').fill('0');
  assert(await field('slots').evaluate(el=>!el.checkValidity()));
  await field('slots').fill('3');
  await field('placement').selectOption('automatic');
  const first = page.getByLabel('First choice',{exact:true});
  const alternative = page.getByLabel('Fallback 1',{exact:true});
  const fallbackButton = page.getByRole('button',{name:'Add fallback'});
  assert(await fallbackButton.isDisabled());
  await first.fill('size=large,region=north');
  await fallbackButton.click();
  await alternative.fill('region=south');
  await page.click('#connect-submit');
  await page.locator('#connect-error').filter({hasText:'same keys'}).waitFor();
  assert(!contents().includes('fallback_offers'));
  await alternative.fill('size=large,region=south');
  await page.getByRole('button',{name:'Move fallback 1 up'}).click();
  assert.equal(await first.inputValue(),'size=large,region=south');
  assert(await page.locator('#connect-dialog').evaluate(el=>el.scrollWidth<=el.clientWidth));
  const offerPlan = page.waitForResponse(r => r.url().endsWith('/onboarding/preview'));
  await field('auth').selectOption('keychain');
  assert(await field('token_url').isDisabled());
  await page.click('#connect-submit');
  await page.locator('#connect-edit').waitFor();
  const offerReceipt = await (await offerPlan).json();
  validate('TargetReview',offerReceipt);
  assert.equal(offerReceipt.targets[0].slots,3);
  assert.equal(offerReceipt.targets[0].auto,true);
  assert((await page.textContent('#connect-review')).includes('3 slots · Automatic placement'));
  assert((await page.textContent('#connect-review')).includes('send project files'));
  const order = ['region=south,size=large','region=north,size=large'];
  assert.deepEqual(offerReceipt.targets[0].offers,order);
  assert.deepEqual(await page.locator('.offer-order li').allTextContents(),order);
  assert(!(await page.textContent('#connect-review')).includes('Browser sign-in'));
  await page.click('#connect-edit');
  await field('auth').selectOption('oauth');
  await page.click('#connect-submit');
  await page.locator('#connect-review').filter({hasText:'Browser sign-in'}).waitFor();
  await page.click('#connect-submit');
  await page.locator('#machines').getByRole('button',{name:'Sign in for adapter-executor',exact:true}).click();
  assert((await page.textContent('#effect')).includes('jobs:read'));
  assert((await page.textContent('#effect')).includes('https://accounts.example.org/token'));
  await page.click('#back');
  validate('Snapshot',await page.evaluate(() => latest));
  // Review agent-suggested edits in the same form as direct member changes.
  assert.equal(cli('edit-connection','fast','--set','branch=review/jobs','--request').written,false);
  await page.getByText('Open request · Local client wants to edit fast').click();
  assert.equal(await field('name').getAttribute('readonly'),'');
  assert.equal(await field('branch').inputValue(),'review/jobs');
  assert.equal(await field('tags').inputValue(),'render,sdk=16.10');
  assert.equal(await field('provider_tags').inputValue(),'region=west');
  await field('provider_tags').fill('');
  assert.equal(await field('included_minutes').inputValue(),'75');
  validate('Snapshot',await page.evaluate(() => latest));
  const reviewed = page.waitForResponse(r => r.url().endsWith('/manage-preview'));
  await page.click('#connect-submit');
  const response = await reviewed;
  validate('ConnectionUpdate',response.request().postDataJSON());
  validate('ConnectionReview',await response.json());
  await page.locator('#connect-review').filter({hasText:'main → review/jobs'}).waitFor();
  assert(!contents().includes('review/jobs'));
  await page.click('#connect-submit');
  await page.locator('#connection-result').filter({hasText:'Saved fast'}).waitFor();
  assert(contents().includes('review/jobs'));
  assert(!contents().includes('region=west'));
  await page.waitForFunction(()=>!latest.manage_requests.length);
  const manageButton = (action,name) => page.getByRole('button',{name:action+' connection '+name,exact:true});
  assert((await page.textContent('#machines')).includes('3 slots · Automatic placement'));
  // Reuse an account from the UI, then review an agent-shaped request on a phone.
  const reuseFast=page.getByRole('button',{name:'Reuse provider from fast',exact:true});
  await reuseFast.click();
  assert.equal(await field('name').inputValue(),'');
  assert.equal(await field('slots').inputValue(),'1');
  assert.equal(await field('placement').inputValue(),'explicit');
  assert.equal(await field('repo').inputValue(),'team/runs');
  assert.equal(await field('included_minutes').count(),0);
  assert.equal(await field('provider_tags').count(),0);
  await field('name').fill('batch');
  await field('repo').fill('team/other');
  const sharing=page.waitForResponse(r=>r.url().endsWith('/manage-preview'));
  await page.click('#connect-submit');
  const shareResponse=await sharing;
  validate('ConnectionUpdate',shareResponse.request().postDataJSON());
  const sharePlan=await shareResponse.json();
  validate('ConnectionReview',sharePlan);
  assert.deepEqual(sharePlan.shared_with,['fast']);
  assert.equal(sharePlan.target,'batch');
  await page.locator('#connect-review').filter({hasText:'One shared allowance of 75'}).waitFor();
  assert(!contents().includes('[targets.batch]'));
  // Saving a review after an unrelated configuration change must fail.
  appendFileSync(env.XT_CONFIG,'# newer than the reuse preview\n');
  await page.click('#connect-submit');
  await page.locator('#connect-error').filter({hasText:'changed'}).waitFor();
  assert(!contents().includes('[targets.batch]'));
  await page.keyboard.press('Escape');
  assert.equal(cli('reuse-connection','fast','batch','--set','repo=team/other','--request').written,false);
  const oldSize=page.viewportSize();
  await page.setViewportSize({width:390,height:800});
  await page.getByText('Open request · Local client wants to reuse the provider of fast').click();
  validate('Snapshot',await page.evaluate(()=>latest));
  assert.equal(await field('name').inputValue(),'batch');
  assert.equal(await field('repo').inputValue(),'team/other');
  await page.click('#connect-submit');
  await page.locator('#connect-review').filter({hasText:'No agent grants copied'}).waitFor();
  assert(await page.locator('#connect-review').evaluate(el=>el.scrollWidth<=el.clientWidth+1));
  await page.click('#connect-submit');
  await page.locator('#machines').getByText('Shares ci-fast with fast').waitFor();
  assert.deepEqual(cli('connections','--search','tesser').targets.find(t=>t.name==='batch').reuse.shared_with,['fast']);
  await manageButton('Edit','batch').click();
  assert.equal(await field('included_minutes').count(),0);
  await page.keyboard.press('Escape');
  await manageButton('Disconnect','batch').click();
  await page.click('#connect-submit');
  await page.locator('#connect-review').filter({hasText:'Provider ci-fast stays with fast'}).waitFor();
  assert(!(await page.textContent('#connect-review')).includes('and provider'));
  await page.click('#connect-submit');
  await manageButton('Disconnect','batch').waitFor({state:'hidden'});
  assert(contents().includes('[providers.ci-fast]'));
  await page.setViewportSize(oldSize);
  await manageButton('Edit','executor').click();
  assert.equal(await field('slots').inputValue(),'3');
  assert.equal(await field('placement').inputValue(),'automatic');
  await field('slots').fill('2');
  await field('placement').selectOption('explicit');
  assert.equal(await first.inputValue(),order[0]);
  assert.equal(await alternative.inputValue(),order[1]);
  await page.getByRole('button',{name:'Remove fallback 1'}).click();
  await page.click('#connect-submit');
  await page.locator('#connect-review .offer-order').waitFor();
  assert.deepEqual(await page.locator('.offer-order li').allTextContents(),[order[0]]);
  assert((await page.textContent('#connect-review')).includes('2 slots · Excluded from automatic placement'));
  await page.click('#connect-submit');
  await page.locator('#connection-result').filter({hasText:'Saved executor'}).waitFor();
  assert(!contents().includes('fallback_offers'));
  await page.waitForFunction(() => latest.targets.find(t=>t.name==='executor').management.setup.fields.offer === 'region=south,size=large');
  const updatedTarget = cli('connections').targets.find(t=>t.name==='executor');
  assert.equal(updatedTarget.slots,2);
  assert.equal(updatedTarget.auto,false);
  await manageButton('Edit','fast').click();
  await field('branch').fill('another');
  const previous = await page.evaluate(()=>latest.targets.find(t=>t.name==='executor').management.revision);
  appendFileSync(env.XT_CONFIG,'# edited elsewhere\n');
  await page.click('#connect-submit');
  await page.locator('#connect-error').filter({hasText:'Reopen'}).waitFor();
  await page.click('#connect-close');
  assert(!contents().includes('another'));
  await page.waitForFunction(rev=>latest.targets.find(t=>t.name==='executor').management.revision!==rev,previous);
  await manageButton('Disconnect','executor').click();
  await page.click('#connect-submit');
  await page.locator('#connect-review:not(:empty),#connect-error:not(:empty)').waitFor();
  assert((await page.textContent('#connect-review')).includes('xt login adapter-executor --forget'),await page.textContent('#connect-error'));
  await page.click('#connect-close');
  assert(contents().includes('adapter-executor'));
  await manageButton('Disconnect','executor').click();
  await page.click('#connect-submit');
  await page.locator('#connect-submit.danger').waitFor();
  await page.click('#connect-submit');
  await manageButton('Disconnect','executor').waitFor({state:'hidden'});
  assert(!contents().includes('adapter-executor'));
  await page.click('[data-service=external]');
  assert(await field('watchdog_socket').isHidden());
  assert(await field('warm_hours').isHidden());
  await field('platform').selectOption('linux-arm64');
  await field('host_keys').selectOption('provider');
  await field('watchdog').selectOption('required');
  await field('warm').selectOption('one-slot');
  for (const [name,value] of Object.entries({adapter:'/opt/unused',account:'team',token_env:'BUILD_TOKEN',
    user:'builder',work_dir:'/srv/xt',included_minutes:'29',max_job_minutes:'10',minute_rate:'2',
    minimum_minutes:'15',watchdog_xtd:'/opt/crosstown/xtd',watchdog_socket:'/var/lib/xt-watch/beat',
    lease_ttl:'30s',uptime_max:'12m',warm_hours:'22:00-06:00'})) await field(name).fill(value);
  await page.click('#connect-submit');
  await page.locator('#connect-error').filter({hasText:'exceeds the included allowance'}).waitFor();
  assert(!contents().includes('adapter-external'));
  await field('included_minutes').fill('30');
  const rentalPlan = page.waitForResponse(r=>r.url().endsWith('/onboarding/preview'));
  await page.click('#connect-submit');
  const rental = await (await rentalPlan).json();
  validate('TargetReview',rental);
  assert.equal(rental.targets[0].adapter_limits.maximum_reservation,30);
  const summary = page.locator('#connect-review .adapter-review');
  await summary.filter({hasText:'Maximum reservation · 30 included minutes'}).waitFor();
  for (const detail of ['authenticated provider','30s timeout','22:00-06:00 UTC','Idle time uses minutes']) {
    assert((await summary.textContent()).includes(detail),detail);
  }
  assert(await page.locator('#connect-dialog').evaluate(el=>el.scrollWidth<=el.clientWidth));
  await page.click('#connect-submit');
  await manageButton('Edit','external').click();
  assert.equal(await field('watchdog_socket').inputValue(),'/var/lib/xt-watch/beat');
  await field('host_keys').selectOption('known-hosts');
  await field('watchdog').selectOption('off');
  await field('warm').selectOption('off');
  assert(await field('watchdog_socket').isDisabled());
  assert(await field('warm_hours').isDisabled());
  const rentalChange = page.waitForResponse(r=>r.url().endsWith('/manage-preview'));
  await page.click('#connect-submit');
  const revised = await (await rentalChange).json();
  validate('ConnectionReview',revised);
  assert.equal(revised.adapter_limits.machine.warm,0);
  await summary.filter({hasText:'Image watchdog off'}).waitFor();
  assert((await summary.textContent()).includes('known hosts'));
  await page.click('#connect-submit');
  await page.locator('#connection-result').filter({hasText:'Saved external'}).waitFor();
  await page.waitForFunction(()=>latest.targets.find(t=>t.name==='external').management.setup.fields.warm==='off');
  assert(!contents().includes('/var/lib/xt-watch/beat'));
  await manageButton('Disconnect','external').click();
  await page.click('#connect-submit');
  await page.locator('#connect-submit.danger').waitFor();
  await page.click('#connect-submit');
  await manageButton('Disconnect','external').waitFor({state:'hidden'});
  assert(!contents().includes('adapter-external'));
  assert(contents().includes('# edited elsewhere'));
  assert(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth));
  await page.click('[data-service=tesser]');
  await field('name').fill('project');
  await field('auth').selectOption('github-app');
  assert(await lookup.isHidden());
  await field('client_id').fill('Iv1.trial');
  await field('installation_id').fill('42');
  await field('repo').fill('team/project');
  await page.selectOption('#connect-fields select:not([name])','tesser-4vcpu-no-snapshot');
  assert.equal(await field('runs_on').inputValue(),'tesser-4vcpu-no-snapshot');
  const projectReview=page.waitForResponse(r=>r.url().endsWith('/onboarding/preview'));
  await page.click('#connect-submit');
  const reviewedApp=await (await projectReview).json();
  validate('TargetReview',reviewedApp);
  assert.equal(reviewedApp.targets[0].github.client_id,'Iv1.trial');
  await page.locator('#connect-review').filter({hasText:'vcpus=4'}).waitFor();
  await page.click('#connect-submit');
  await page.getByRole('button',{name:'Runner setup for project',exact:true}).click();
  const steps=page.locator('#runner-steps');
  assert((await steps.textContent()).includes('xt setup github --target project --store-key'));
  assert(await page.evaluate(()=>document.querySelector('#runner-dialog').scrollWidth<=document.querySelector('#runner-dialog').clientWidth));
  validate('Snapshot',await page.evaluate(()=>latest));
  let lookups=0;
  await page.route('**/project/app-installation',async route=>{
    lookups++;
    assert.equal(route.request().method(),'POST');
    assert.match(route.request().headers()['if-match'],/^"[0-9a-f]{64}"$/);
    await route.fulfill({json:{version:1,target:'project',slug:'trial-app'}});
  });
  const generated=page.waitForResponse(r=>r.url().endsWith('/github-workflow'));
  await steps.getByText('View workflow',{exact:true}).click();
  const payload=await (await generated).json();
  validate('GitHubWorkflow',payload);
  const expected=execFileSync(xt,['setup','github'],opts);
  assert.equal(payload.sha256,createHash('sha256').update(expected).digest('hex'));
  const downloaded=page.waitForEvent('download');
  await steps.getByRole('link',{name:'Download xt.yml'}).click();
  const download=await downloaded;
  assert.equal(download.suggestedFilename(),'xt.yml');
  assert.deepEqual(readFileSync(await download.path()),expected);
  assert.equal(lookups,0);
  await steps.getByText('Find installation link').click();
  const install=steps.getByRole('link',{name:/Install trial-app/});
  assert.equal(await install.getAttribute('href'),'https://github.com/apps/trial-app/installations/new');
  assert.equal(lookups,1);
  await page.click('#runner-close');
  cli('connect','ssh','--name','trusted','--set','host=builder','--set','platform=linux-arm64','--set','work_dir=/srv/xt');
  cli('overflow','--target','trusted','--apply');
  await page.waitForFunction(()=>latest.targets.find(t=>t.name==='trusted')?.overflow?.selected);
  await manageButton('Edit','trusted').click();
  await field('host').fill('replacement');
  const changedHost=page.waitForResponse(r=>r.url().endsWith('/manage-preview'));
  await page.click('#connect-submit');
  const update=await (await changedHost).json();
  validate('ConnectionReview',update);
  assert.equal(update.receives_overflow,true);
  await page.locator('#connect-review').filter({hasText:'Worker overflow is on'}).waitFor();
  await page.click('#connect-close');
  assert(!contents().includes('replacement'));
  // This adapter only lists inventory. Its fixture logs every operation.
  const machineProgram = realpathSync(new URL('./fake-machine.py',import.meta.url));
  appendFileSync(env.XT_CONFIG,`
[providers.lab.machine]
account="test"
protocol=["/usr/bin/python3",${JSON.stringify(machineProgram)},${JSON.stringify(root)}]
[targets.lab]
provider="lab"
kind="external"
work_dir="/srv/xt"
included_minutes=30
max_job_minutes=5
auto=false
offer={size="full"}
fallback_offers=[{size="medium"}]
`);
  assert(cli('connections').targets.some(t=>t.name==='lab'));
  await page.getByRole('button',{name:'Test connection to lab',exact:true}).click();
  const offerCheck = page.waitForResponse(r=>r.url().endsWith('/lab/test-connection'));
  await page.click('#apply');
  const inventory = await (await offerCheck).json();
  validate('ConnectionCheck',inventory);
  assert.equal(inventory.passed,true);
  assert.deepEqual(inventory.offer_available,[false,true]);
  await page.locator('#ack').filter({hasText:'Offer 1 full · Offer 2 available'}).waitFor();
  await page.click('#back');
  await page.locator('#machines').filter({hasText:'Offer 1 full · Offer 2 available'}).waitFor();
  assert.equal(readFileSync(join(root,'calls'),'utf8'),'list\nlist\n');
  validate('Snapshot',await page.evaluate(()=>latest));
  await page.close();
  // No token, no default API endpoint. This exercises the fallback without
  // using the developer's accounts or asking for a real provider reading.
  writeFileSync(env.XT_CONFIG,`[targets.checks]
kind='github'
api_url='http://127.0.0.1:1'
repo='team/runs'
runs_on='linux'
included_minutes=30
price_per_minute='0.006usd'
[providers.github]
billing='org:team'
reconcile_usage=true
`);
  const billing = await launch(['--billing']);
  validate('Snapshot',await billing.evaluate(() => latest));
  await billing.getByRole('button',{name:'Refresh usage'}).click();
  assert((await billing.textContent('#effect')).includes('127.0.0.1:1'));
  const done = billing.waitForResponse(r => r.url().endsWith('/refresh-usage'));
  await billing.click('#apply');
  const receipt = await (await done).json();
  validate('BillingReceipt',receipt);
  assert.equal(receipt.current,false);
  await billing.locator('#ack').filter({hasText:'Conservative estimates'}).waitFor();
  assert.deepEqual(errors,[]);
  console.log('Verified first-run local setup, placement and slots, shared providers, catalogue, cloud inventory and instance binding, ordered adapter offers, target and provider tags, browse-only access, requests, stale review, saving, keychain instructions, adapter sign-in, SSH platform detection, tailnet machine finder and selection, runner profiles, App setup, workflow download and mobile navigation.');
} finally {
  await browser?.close();
  await Promise.all(servers.map(async p => {
    if (p.exitCode != null) return;
    const closed = once(p,'close');
    p.kill();
    await closed;
  }));
  rmSync(root,{recursive:true,force:true});
}
