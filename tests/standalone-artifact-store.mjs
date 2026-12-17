// Exercise both presigned requests and the actual console using a disposable bucket.
import { createHash, createHmac } from 'node:crypto';
import { createServer } from 'node:http';
import { execFile, spawn } from 'node:child_process';
import { once } from 'node:events';
import { promisify } from 'node:util';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { createRequire } from 'node:module';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import assert from 'node:assert/strict';
import { xt } from './common/ui-binaries.mjs';

const require = createRequire(import.meta.url);
const { chromium } = require('playwright');
const Ajv = require('ajv/dist/2020.js');
const { components } = require('../docs/local-api.json');
const check = new Ajv({strict:false,formats:{uri:value => URL.canParse(value)}}).compile(components.schemas.Detail.properties.results);
const secret = 'disposable-test-secret';
const hash = data => createHash('sha256').update(data).digest('hex');
const mac = (key,value) => createHmac('sha256',key).update(value).digest();
const requests = [];
let object;
const server = createServer(async (req,res) => {
  const url = new URL(req.url, 'http://' + req.headers.host);
  const query = url.searchParams;
  const date = query.get('X-Amz-Date');
  const signature = query.get('X-Amz-Signature');
  const scope = date.slice(0,8) + '/fixture/s3/aws4_request';
  const headers = query.get('X-Amz-SignedHeaders');
  assert.equal(query.get('X-Amz-Credential'), 'FAKEID/' + scope);
  assert.equal(headers, req.method === 'PUT' ? 'host;if-none-match' : 'host');
  assert.equal(query.get('X-Amz-Expires'), req.method === 'PUT' ? '3600' : '300');
  query.delete('X-Amz-Signature');
  query.sort();
  const canonical = headers.split(';').map(key => key + ':' + req.headers[key].trim() + '\n').join('');
  const request = [req.method,url.pathname,query.toString(),canonical,headers,'UNSIGNED-PAYLOAD'].join('\n');
  const key = scope.split('/').reduce(mac,'AWS4' + secret);
  const expected = mac(key,['AWS4-HMAC-SHA256',date,scope,hash(request)].join('\n')).toString('hex');
  assert.equal(signature,expected);
  requests.push(req.method + ' ' + url.pathname);
  if (req.method === 'PUT') {
    assert.equal(req.headers['if-none-match'],'*');
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    object = Buffer.concat(chunks);
    return res.end();
  }
  assert.equal(req.method,'GET');
  res.end(object);
});
const root = mkdtempSync(join(tmpdir(),'xt-artifacts-'));
const env = {HOME:root, TMPDIR:root, PATH:'/usr/bin:/bin', XT_STATE_DIR:join(root,'state'), XT_CONFIG:join(root,'targets.toml'), XT_TAILSCALE_FALLBACKS:''};
const opts = {cwd:root,env};
const run = async (...args) => (await promisify(execFile)(xt,args,opts)).stdout.trim();
let ui, browser;
try {
  server.listen(0,'127.0.0.1');
  await once(server,'listening');
  const endpoint = 'http://127.0.0.1:' + server.address().port + '/builds/project';
  writeFileSync(join(root,'key'),secret,{mode:0o600});
  writeFileSync(env.XT_CONFIG,[
    '[artifact_stores.outputs]','endpoint=' + JSON.stringify(endpoint),'region="fixture"','access_key_id="FAKEID"',
    'secret_file="~/key"','threshold_bytes=0','[targets.here]','kind="local"','artifact_store="outputs"'
  ].join('\n'));
  await run('run','-t','here','--artifact','bundle=out','--','printf example > out');
  const id = JSON.parse(await run('ps','--all','--json')).runs[0].id;
  const record = JSON.parse(await run('record',id)).record;
  assert(check(record.results),JSON.stringify(check.errors));
  assert.equal(record.results.object.sha256,hash(object));
  const invalid = structuredClone(record.results);
  invalid.object.location = 'relative/file.zip';
  assert.equal(check(invalid),false);
  assert(check.errors.some(error => error.instancePath==='/object/location' && error.keyword==='format'));
  const path = await run('artifact',id,'bundle');
  assert.equal(readFileSync(join(path,'out'),'utf8'),'example');
  assert.deepEqual(requests,['PUT','GET'].map(method => method + ' /builds/project/' + id + '.zip'));
  ui = spawn(xt,['ui'],opts);
  const [url] = await once(ui.stdout,'data');
  browser = await chromium.launch({headless:true,executablePath:process.env.XT_TEST_CHROMIUM});
  const page = await browser.newPage({ viewport: {width:320,height:760} });
  page.setDefaultTimeout(10000);
  await page.goto(url.toString().trim() + '/' + id);
  await page.locator('#results').filter({hasText:'Artifact store · outputs'}).waitFor();
  const text = await page.textContent('#results');
  assert(text.includes(endpoint + '/' + id + '.zip') && text.includes(hash('example')));
  assert(!/X-Amz-|FAKEID|disposable-test-secret/.test(text + JSON.stringify(record)));
  assert(await page.locator('#detail').evaluate(el => el.scrollWidth <= el.clientWidth + 1));
  console.log('Verified PUT and GET signatures, conditional creation, record, exported content and mobile run detail.');
} finally {
  await browser?.close();
  if (ui && ui.exitCode == null) {
    const closed = once(ui,'exit');
    ui.kill();
    await closed;
  }
  server.close();
  rmSync(root,{force:true,recursive:true});
}
