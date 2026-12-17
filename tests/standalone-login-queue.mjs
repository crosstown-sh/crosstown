// Exercise a real review and stale approval. Do not call the OS service manager.
import {chromium} from '../site/node_modules/playwright/index.mjs';
import {xt} from './common/ui-binaries.mjs';
import {spawn} from 'node:child_process';
import {once} from 'node:events';
import {mkdirSync, mkdtempSync, realpathSync, writeFileSync, existsSync, rmSync} from 'node:fs';
import {dirname,join} from 'node:path';
import {tmpdir} from 'node:os';
import assert from 'node:assert/strict';

const root = realpathSync(mkdtempSync(join(tmpdir(), 'xt-login-queue-')));
const config = join(root, "local user's queue.toml");
const env = {HOME: root, XT_CONFIG: config, XT_STATE_DIR:join(root,'state'), PATH:'/usr/bin:/bin', XT_TAILSCALE_FALLBACKS:''};
const ui = spawn(xt,['ui','--login-queue'],{cwd:root,env,stdio:['ignore','pipe','inherit']});
let browser;
try {
  const url = await Promise.race([
    once(ui.stdout,'data').then(([b])=>b.toString().trim()),
    once(ui,'exit').then(()=>{throw Error('login console did not start');})
  ]);
  browser = await chromium.launch({executablePath:process.env.XT_TEST_CHROMIUM});
  const page = await browser.newPage({viewport:{width:1280,height:850}});
  page.setDefaultTimeout(8000);
  const errors = [];
  page.on('pageerror',err=>errors.push(err.message));
  await page.goto(url,{waitUntil:'domcontentloaded'});
  const note = page.locator('#queue-note');
  await note.filter({hasText:'Add a local target'}).waitFor();
  assert(await page.isHidden('#queue-install'));
  // Shim setup is a different link. It stays visible, disabled, under Settings.
  assert(await page.isDisabled('#review-shims'));
  assert.match(await page.textContent('#shim-unlock'),/Workspace setup and shims… in the Crosstown menu or run xt ui --onboard/);
  assert.equal(await page.getAttribute('#tab-settings','aria-selected'),'true');
  writeFileSync(config, "[targets.here]\nkind='local'\nslots=1\n");
  await page.click('#queue-refresh');
  await page.locator('#queue-install').waitFor();
  const file = await page.locator('#queue-info dd').last().textContent();
  assert(file.startsWith(root+'/'));
  assert((await page.locator('#queue-info').textContent()).includes(config));
  const definition = await page.locator('#queue-definition pre').textContent();
  assert(definition.includes('--persistent'));
  for (const width of [1280,390,320]) {
    await page.setViewportSize({width,height:810});
    assert(await page.locator('#queue-dialog').evaluate(d=>d.scrollWidth<=d.clientWidth+1));
    if(process.env.XT_TEST_SCREENSHOTS)
      await page.screenshot({path:join(process.env.XT_TEST_SCREENSHOTS,'queue-login-'+width+'.png')});
  }
  // With no local target the action is forbidden even apart from the stale revision.
  writeFileSync(config, '');
  const response = page.waitForResponse(r=>r.url().endsWith('/v1/login-queue/install'));
  await page.click('#queue-install');
  assert.equal((await response).status(),409);
  await note.filter({hasText:'changed'}).waitFor();
  assert(await page.isHidden('#queue-install'));
  await page.click('#queue-close');
  await page.click('#review-queue');
  await note.filter({hasText:'Add a local target'}).waitFor();
  assert(!existsSync(file));
  // Simulate a matching file left by an unsuccessful activation. No
  // manager runs here, and the browser must distinguish this from a live queue.
  writeFileSync(config, "[targets.here]\nkind='local'\nslots=1\n");
  mkdirSync(dirname(file),{recursive:true,mode:0o700});
  writeFileSync(file,definition,{mode:0o600});
  await page.click('#queue-refresh');
  await page.locator('#queue-remove').waitFor();
  assert.equal(await page.textContent('#queue-install'),'Start now');
  assert((await note.textContent()).includes('service file exists'));
  writeFileSync(file, 'foreign registration');
  await page.click('#queue-refresh');
  await note.filter({hasText:'Unable to check'}).waitFor();
  assert(await page.isHidden('#queue-install'));
  assert(await page.isHidden('#queue-remove'));
  assert.deepEqual(errors,[]);
  console.log('Verified login review, mobile layout and stale approval refusal with no service installed.');
} finally {
  await browser?.close();
  if(ui.exitCode===null && ui.signalCode===null) {
    const closed = once(ui,'exit');
    ui.kill();
    await closed;
  }
  rmSync(root,{recursive:true,force:true});
}
