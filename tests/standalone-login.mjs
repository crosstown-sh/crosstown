// A browser, the real loopback client and a disposable OAuth service.
// This fixture never uses a native keychain or dispatches a job.
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {createHash} from 'node:crypto';
import {once} from 'node:events';
import {appendFileSync, existsSync, mkdtempSync, readFileSync, readdirSync, realpathSync, rmSync, writeFileSync} from 'node:fs';
import {createServer} from 'node:http';
import {createRequire} from 'node:module';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {createInterface} from 'node:readline';
import {fileURLToPath} from 'node:url';
import {xt} from './common/ui-binaries.mjs';
const require = createRequire(import.meta.url);
const {chromium} = require('playwright');
const Ajv = require('ajv/dist/2020.js');
const {components} = require('../docs/local-api.json');
const ajv = new Ajv({strict:false});
const validate = (name,data) => {
  const schema=ajv.compile({components,$ref:'#/components/schemas/'+name});
  assert(schema(data),JSON.stringify(schema.errors));
};
const root=realpathSync(mkdtempSync(join(tmpdir(),'xt-browser-login-')));
const config=join(root,'targets.toml');
const helper=fileURLToPath(new URL('./fake-login-store.py',import.meta.url));
const secret='temporary-browser-credential';
let challenge,callback,exchanges=0;
const auth=createServer(async (req,res)=>{
  const url=new URL(req.url,base);
  if (url.pathname==='/authorize'){
    const q=url.searchParams;
    assert.equal(q.get('client_id'),'public-app');
    assert.equal(q.get('scope'),'build read:status');
    assert.equal(q.get('code_challenge_method'),'S256');
    assert(!req.headers.authorization && !req.headers.referer);
    challenge=q.get('code_challenge');
    callback=q.get('redirect_uri');
    assert.match(callback,/^http:\/\/127\.0\.0\.1:\d+\/callback$/);
    res.writeHead(302,{Location:callback+'?code=temporary-code&state='+q.get('state')});
  }else if(url.pathname==='/token'){
    let body='';
    for await(const data of req) body+=data;
    const q=new URLSearchParams(body);
    assert.equal(q.get('code'),'temporary-code');
    assert.equal(q.get('redirect_uri'),callback);
    assert.equal(createHash('sha256').update(q.get('code_verifier')).digest('base64url'),challenge);
    exchanges++;
    res.writeHead(200,{'Content-Type':'application/json'});
    res.write(JSON.stringify({access_token:secret,token_type:'Bearer',expires_in:3600}));
  }else res.writeHead(404);
  res.end();
});
auth.listen(0,'127.0.0.1');
await once(auth,'listening');
const base='http://127.0.0.1:'+auth.address().port;
writeFileSync(config,[
  '[providers.fleet.login]',
  'helper='+JSON.stringify(['/usr/bin/python3',helper,root]),
  '[providers.fleet.login.oauth]',
  'port=0','client_id="public-app"','scopes=["build","read:status"]',
  'authorize_url="'+base+'/authorize"','token_url="'+base+'/token"',
  '[targets.batch]','kind="github"','provider="fleet"','repo="company/builds"','runs_on="ubuntu-latest"',
  'auto=false','included_minutes=0',''
].join('\n'));
let browser;
const processes=[],errors=[];
async function start(flags){
  const proc=spawn(xt,['ui',...flags],{cwd:root,env:{HOME:root,XT_CONFIG:config,XT_STATE_DIR:join(root,'state'),PATH:'/usr/bin:/bin',XT_TAILSCALE_FALLBACKS:''},stdio:['ignore','pipe','pipe']});
  processes.push(proc);
  proc.stderr.on('data',bytes=>{if(bytes.toString().includes(secret)) errors.push('secret in output');});
  const [address]=await once(createInterface({input:proc.stdout}),'line');
  const page=await browser.newPage({viewport:{width:390,height:844}});
  page.setDefaultTimeout(12000);
  page.on('pageerror',err=>errors.push(err.message));
  await page.goto(address);
  await page.waitForSelector('#connection.live');
  const target=await page.evaluate(()=>latest.targets[0]);
  validate('Target',target);
  return {page,target,address};
}
const button=(page,label)=>page.getByRole('button',{name:label+' for fleet',exact:true});
const keys=()=>readdirSync(root).filter(n=>n.startsWith('fixture-'));
try {
  browser=await chromium.launch({headless:true,executablePath:process.env.XT_TEST_CHROMIUM});
  const setup=await start(['--onboard']);
  assert.equal(setup.target.login.revision,undefined);
  assert.equal(await button(setup.page,'Sign in').count(),0);
  const {page,target,address}=await start(['--onboard','--submit']);
  assert.match(target.login.revision,/^[a-f0-9]{64}$/);
  assert(!existsSync(join(root,'helper-events')));
  const post=(p,action,revision)=>p.evaluate(async ([action,revision])=>{
    const r=await request('/v1/targets/batch/'+action,'POST',revision?{'If-Match':'"'+revision+'"'}:{});
    return r.status;
  },[action,revision]);
  assert.equal(await post(setup.page,'check-login',target.login.revision),403);
  assert.equal(await post(page,'login'),428);
  await button(page,'Sign in').click();
  await page.getByText('build · read:status',{exact:true}).waitFor();
  if (process.env.XT_TEST_SCREENSHOTS) await page.screenshot({path:join(process.env.XT_TEST_SCREENSHOTS,'login-review.png')});
  assert(await page.evaluate(()=>document.querySelector('#confirm').scrollWidth<=document.querySelector('#confirm').clientWidth));
  appendFileSync(config,'\n# changed while reviewing\n');
  await page.click('#apply');
  await page.getByText(/review changed/).waitFor();
  assert(!existsSync(join(root,'helper-events')));
  await page.click('#back');
  await page.waitForFunction(old=>latest.targets[0].login.revision!==old,target.login.revision);
  async function begin(){
    await button(page,'Sign in').click();
    const waiting=page.waitForResponse(r=>r.url().endsWith('/batch/login'));
    await page.click('#apply');
    const login=await (await waiting).json();
    validate('LoginStart',login);
    await page.locator('.login-link').waitFor();
    return login;
  }
  const first=await begin();
  await page.click('#back');
  await button(page,'Cancel sign-in').click();
  await page.click('#apply');
  await page.getByText('Sign-in cancelled.').waitFor();
  await page.click('#back');
  assert.equal(exchanges,0);
  assert.equal(keys().length,0);
  const second=await begin();
  assert.notEqual(first.attempt,second.attempt);
  assert.equal(await post(page,'cancel-login',first.attempt),409);
  const callbackWindow=page.context().waitForEvent('page');
  await page.click('.login-link');
  const provider=await callbackWindow;
  await provider.getByText(/Authorization received/).waitFor();
  await provider.close();
  await page.locator('#ack').getByText(/Credential stored/).waitFor();
  assert.equal(exchanges,1);
  assert.equal(keys().length,1);
  await page.click('#back');
  await button(page,'Check sign-in').click();
  await page.click('#apply');
  await page.locator('#ack').getByText(/Credential stored/).waitFor();
  const snapshot=await page.evaluate(()=>latest);
  validate('Target',snapshot.targets[0]);
  for(const value of [secret,'temporary-code','code_verifier','code_challenge',helper]) {
    assert(!JSON.stringify(snapshot).includes(value));
    assert(!(await page.content()).includes(value));
  }
  await page.click('#back');
  await button(page,'Renew sign-in').waitFor();
  assert.equal(snapshot.targets[0].login.last_check.status,'stored');
  const key=join(root,keys()[0]);
  const events=()=>readFileSync(join(root,'helper-events'),'utf8');
  const before=events();
  writeFileSync(key,JSON.stringify({...JSON.parse(readFileSync(key,'utf8')),expires:1}));
  // The console removes its secret fragment from history after opening.
  await page.goto('about:blank');
  await page.goto(address);
  await button(page,'Check sign-in').waitFor();
  assert.equal(await page.evaluate(()=>latest.targets[0].login.last_check.status),'stored');
  assert.equal(events(),before);
  await button(page,'Check sign-in').click();
  const checked=page.waitForResponse(r=>r.url().endsWith('/batch/check-login'));
  await page.click('#apply');
  const receipt=await (await checked).json();
  validate('LoginCheck',receipt);
  assert.equal(receipt.status,'expired');
  assert.equal(receipt.expires_at,1);
  await page.click('#back');
  await page.waitForFunction(()=>latest.targets[0].login.last_check?.status==='expired');
  validate('Target',await page.evaluate(()=>latest.targets[0]));
  await button(page,'Renew sign-in').click();
  await page.getByText('build · read:status',{exact:true}).waitFor();
  await page.click('#back');
  assert.equal(exchanges,1);
  appendFileSync(config,'# changed after sign-in\n');
  await page.waitForFunction(()=>!latest.targets[0].login.last_check);
  assert.equal(events(),before+'get\n');
  assert.deepEqual(errors,[]);
  console.log('Verified setup permissions, phone review, changed configuration, cancellation, PKCE, expiry, renewal review, passive reload and redaction.');
}finally{
  await browser?.close();
  for(const p of processes) if(p.exitCode==null && p.signalCode==null){const closed=once(p,'exit');p.kill();await closed;}
  auth.close();
  rmSync(root,{recursive:true,force:true});
}
