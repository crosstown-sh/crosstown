// Invoked by the optional Rust unit test with two ephemeral in-memory vaults.
// URLs arrive on stdin. Never print them, save the one-time code or use a real keychain.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { join } from 'node:path';
const require = createRequire(import.meta.url);
const {chromium} = require('playwright');
const Ajv = require('ajv/dist/2020.js');
const {components} = require('../docs/local-api.json');
const ajv = new Ajv({strict:false});
function check(name,data) {
  const validator = ajv.compile({components,$ref:'#/components/schemas/'+name});
  if (!validator(data)) throw Error('Pairing contract mismatch in '+name);
}
const [adminLink,newLink,peerAddress] = JSON.parse(readFileSync(0,'utf8'));
const browser = await chromium.launch({headless:true,executablePath:process.env.XT_TEST_CHROMIUM});
let phase = 'startup';
async function snapshot(link) {
  const url = new URL(link);
  const response = await fetch(url.origin+'/v1/snapshot',{headers:{Authorization:'Bearer '+url.hash.slice(1)}});
  const data = await response.json();
  check('Snapshot',data);
  return data;
}
async function capture(page,name) {
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth),page.viewportSize().width);
  if (process.env.XT_TEST_SCREENSHOTS) await page.screenshot({path:join(process.env.XT_TEST_SCREENSHOTS,name+'.png')});
}
try {
  let errors = 0;
  async function open(url,width) {
    const page = await browser.newPage({viewport:{width,height:860}});
    page.setDefaultTimeout(10000);
    page.on('pageerror',() => errors++);
    page.on('request',r => {
      if (r.url().endsWith('/v1/pairing')) check('PairRequest',r.postDataJSON());
    });
    await page.goto(url,{waitUntil:'domcontentloaded'});
    await page.locator('#pair-init').waitFor();
    return page;
  }
  const admin = await open(adminLink,1260);
  const joining = await open(newLink,390);
  phase = 'admin initialization';
  await admin.click('#pair-init');
  await capture(admin,'create-roster');
  await admin.click('#pair-submit');
  await admin.locator('#pair-title').getByText('Roster created').waitFor();
  await admin.click('#pair-back');
  await admin.locator('#pair-approve').waitFor();
  async function invitation() {
    await joining.click('#pair-join');
    await joining.click('#pair-submit');
    await joining.locator('#pair-secret').waitFor();
    const address = await joining.textContent('#pair-endpoint');
    const code = await joining.textContent('#pair-secret');
    assert(/^127\.0\.0\.1:\d+$/.test(address));
    assert(/^[a-f0-9]{5}-[a-f0-9]{5}$/.test(code));
    assert(!JSON.stringify(await snapshot(newLink)).includes(code));
    assert(!joining.url().includes(code));
    return {address,code};
  }
  phase = 'cancel waiting';
  const first = await invitation();
  await joining.click('#pair-back');
  await joining.waitForFunction(() => !document.getElementById('pair-secret').textContent);
  assert.equal((await snapshot(newLink)).roster.status,'local');
  phase = 'retry after cancellation';
  const next = await invitation();
  assert(first.code !== next.code);
  phase = 'approval';
  await admin.click('#pair-approve');
  await admin.fill('#pair-address',next.address);
  await admin.fill('#pair-code',next.code);
  const reply = admin.waitForResponse(r => r.url().endsWith('/v1/pairing'));
  await admin.click('#pair-submit');
  check('PairReceipt',await (await reply).json());
  await admin.locator('#pair-title').getByText('Device approved').waitFor();
  await joining.locator('#pair-title').getByText('Device paired').waitFor();
  assert.equal(await admin.inputValue('#pair-code'),'');
  assert.equal(await joining.textContent('#pair-secret'),'');
  await capture(joining,'joined-phone');
  await capture(admin,'paired-desktop');
  phase = 'verify public keys';
  const a = (await snapshot(adminLink)).roster;
  const b = (await snapshot(newLink)).roster;
  assert.equal(a.admin,b.admin);
  assert.notEqual(a.device,b.device);
  assert.deepEqual(a.devices,b.devices);
  assert.equal(a.devices.length,2);
  for (const page of [admin,joining]) {
    const keys = await page.locator('#pair-keys code').allTextContents();
    assert.deepEqual(keys,[b.device,b.admin]);
    await page.click('#pair-back');
    await page.locator('#roster').getByText('2 trusted devices on the signed list').waitFor();
  }
  phase = 'peer check';
  await joining.click('#peer-check');
  assert.equal(await joining.textContent('#peer-public'),a.device);
  await joining.fill('#peer-address',peerAddress);
  const checkPeer = async () => {
    const pending = joining.waitForResponse(r => r.url().endsWith('/v1/pairing'));
    await joining.click('#peer-submit');
    const response = await pending;
    if (response.ok()) {
      const report = await response.json();
      check('PeerReport',report);
      assert.equal(report.device,a.device);
      return report;
    }
    assert.equal(response.status(),409);
  };
  assert.equal((await checkPeer()).capacity,null);
  await joining.locator('#peer-status').getByText(/Device verified/).waitFor();
  await joining.fill('#peer-target','wrong-target');
  assert.equal(await checkPeer(),undefined);
  await joining.locator('#peer-status.warn').waitFor();
  await joining.fill('#peer-target','here');
  assert.equal((await checkPeer()).capacity.free,3);
  await joining.locator('#peer-result').getByText('3 of 3').waitFor();
  assert((await joining.textContent('#peer-result')).includes('toolchain:blue'));
  await capture(joining,'peer-phone');
  await joining.setViewportSize({width:1260,height:900});
  await capture(joining,'peer-desktop');
  await joining.fill('#peer-target','');
  assert(await joining.locator('#peer-result').isHidden());
  await joining.click('#peer-close');
  assert.equal(errors,0);
} catch (e) {
  // Playwright failures may contain private URLs or typed text.
  throw Error('Pairing pilot failed during '+phase+' ('+e.name+')');
} finally {
  await browser.close();
}
