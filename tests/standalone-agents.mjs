// Exercise the optimised clients with a disposable signed roster. No
// enrolment, Keychain access, user configuration or live agents involved.
import assert from 'node:assert/strict';
import { execFile, spawn } from 'node:child_process';
import { createInterface } from 'node:readline';
import { once } from 'node:events';
import { generateKeyPairSync, sign } from 'node:crypto';
import { mkdtemp, mkdir, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { xt } from './common/ui-binaries.mjs';
import { promisify } from 'node:util';

const root = await mkdtemp(join(tmpdir(), 'xt-agents-'));
const state = join(root, 'state');
const identity = join(state, 'identity');
const config = join(root, 'targets.toml');
const execute = promisify(execFile);
const throughMcp = process.argv.includes('--mcp');
const clients = 36;
const slots = 3;

function pair() {
  const { publicKey, privateKey } = generateKeyPairSync('ed25519');
  const key = Buffer.from(publicKey.export({ format: 'jwk' }).x, 'base64url').toString('hex');
  return { key, privateKey };
}

async function roster() {
  const admin = pair();
  const issuer = pair().key;
  const agents = [];
  const keys = [];
  for (let i = 0; i < clients; i++) {
    const { key, privateKey } = pair();
    const seed = Buffer.from(privateKey.export({ format: 'jwk' }).d, 'base64url');
    keys.push('xt1_' + seed.toString('hex'));
    // Roster v2 serialises the agent object with sorted field names.
    agents.push({ budget_usd_micros: 0, expires: Math.floor(Date.now() / 1000) + 600,
      issuer, key, name: 'worker-' + i, secrets: [], targets: ['here'] });
  }
  agents.sort((a, b) => a.key < b.key ? -1 : 1);
  const message = JSON.stringify(['crosstown/roster/v2', admin.key, 1, [issuer], agents]);
  const signature = sign(null, Buffer.from(message), admin.privateKey).toString('hex');
  await mkdir(identity, { recursive: true, mode: 0o700 });
  const save = (name, value) => writeFile(join(identity, name), JSON.stringify(value), { mode: 0o600 });
  await save('pin.json', { admin: admin.key, device: issuer });
  await save('roster-00000000000000000001.json', { revision: 1, devices: [issuer], agents, signature });
  return keys;
}

function environment(key) {
  const env = { PATH: '/usr/bin:/bin', HOME: root, TMPDIR: root, XT_STATE_DIR: state, XT_CONFIG: config, XT_TAILSCALE_FALLBACKS: '' };
  if (key) env.XT_KEY = key;
  return env;
}

async function invoke(key, ...args) {
  const env = environment(key);
  const { stdout } = await execute(xt, args, { cwd: root, env, timeout: 180000 });
  return stdout.trim();
}

function checkCapacity(raw, expected) {
  const {targets} = JSON.parse(raw);
  assert.deepEqual(targets.map(t => [t.name,t.slots,t.auto]), [['here',expected,true]]);
}

const resize = ['edit-connection','here','--set','slots=1','--apply','--json'];

function checkRules(raw, index) {
  const {version,agent} = JSON.parse(raw);
  assert.equal(version,1);
  assert.equal(agent.name,'worker-' + index);
  assert.equal(agent.period,'lifetime');
  assert.equal(agent.issuing_device,true);
  assert.equal(agent.budget_usd_micros,0);
  assert.deepEqual(agent.usage,{runs:2,spent_usd_micros:0,held_usd_micros:0});
  assert(!raw.includes('xt1_'));
  assert(!raw.includes('"worker-' + ((index+1) % clients) + '"'));
}

// Each agent has a separate stdio connection. A shared connection would
// have just one credential and would miss cross-agent isolation failures.
async function mcpWork(keys, index) {
  const child = spawn(xt, ['mcp', '--require-agent'], {
    cwd: root, env: environment(keys[index]), stdio: ['pipe', 'pipe', 'inherit'], timeout: 180000
  });
  const ended = once(child, 'close');
  const lines = createInterface({input: child.stdout})[Symbol.asyncIterator]();
  let sequence = 0;
  function send(body) {
    child.stdin.write(JSON.stringify({jsonrpc: '2.0', ...body}) + '\n');
  }
  async function request(method, params) {
    send({method, params, id: ++sequence});
    const line = await lines.next();
    assert(!line.done, 'Unexpected MCP disconnect');
    const message = JSON.parse(line.value);
    assert.equal(message.id, sequence);
    assert.equal(message.error, undefined);
    return message.result;
  }
  async function call(name, args) {
    const reply = await request('tools/call', {name, arguments: args});
    const value = reply.structuredContent;
    assert(!reply.isError, value?.stderr || name);
    assert.equal(value.exit, 0);
    return value.stdout.trim();
  }
  try {
    const hello = await request('initialize', {protocolVersion: '2025-11-25',
      capabilities: {}, clientInfo: {name: 'xt-pilot', version: '1'}});
    assert(hello.capabilities.tools);
    send({method: 'notifications/initialized'});
    checkCapacity(await call('xt_connections', {search:'local'}), slots);
    const lease = await call('xt_lease', {target: 'here', ttl: '2m', idle: '1m'});
    try {
      if (index === 0) await assert.rejects(invoke(null,...resize), /queued, running or unsettled work/);
      const mine = JSON.parse(await call('xt_leases', {})).leases;
      assert.deepEqual(mine.map(l => l.id), [lease]);
      assert.equal(mine[0].principal.name, 'worker-' + index);
      await assert.rejects(invoke(keys[(index + 1) % clients], 'release', lease), /another principal/);
      const first = await call('xt_exec', {lease, command: [
        'set -eu; test -z "${XT_KEY-}"; cd "$XT_SLOT_DIR"; mkdir active; trap "rmdir active" EXIT; echo "$XT_LEASE" > owner; echo "$XT_SLOT $XT_RUN"'
      ]});
      const second = await call('xt_exec', {lease, command: [
        'cd "$XT_SLOT_DIR" && test "$(cat owner)" = "$XT_LEASE" && echo "$XT_SLOT $XT_RUN"'
      ]});
      const [slot, run] = first.split(' ');
      const [again, next] = second.split(' ');
      assert.equal(again, slot);
      assert.notEqual(run, next);
      checkRules(await call('xt_rules',{}),index);
      const rows = JSON.parse(await call('xt_ps', {all: true})).runs;
      assert.deepEqual(rows.map(r => r.id), [next, run]);
      const record = JSON.parse(await call('xt_record', {run: next})).record;
      assert.equal(record.lease, lease);
      assert.equal(record.principal.name, 'worker-' + index);
      return {lease, slot};
    } finally {
      await call('xt_release', {lease});
    }
  } finally {
    child.stdin.end();
    const [code] = await ended;
    assert.equal(code, 0);
  }
}

async function work(keys, index) {
  const agent = invoke.bind(null, keys[index]);
  checkCapacity(await agent('connections','--search','local','--json'), slots);
  const lease = await agent('lease', '-t', 'here', '--ttl', '2m', '--idle', '1m');
  try {
    if (index === 0) await assert.rejects(invoke(null,...resize), /queued, running or unsettled work/);
    const mine = JSON.parse(await agent('leases', '--json')).leases;
    assert.deepEqual(mine.map(l => l.id), [lease]);
    assert.equal(mine[0].principal.name, 'worker-' + index);
    const other = keys[(index + 1) % clients];
    await assert.rejects(invoke(other, 'release', lease), /another principal/);
    const shell = 'set -eu; test -z "${XT_KEY-}"; cd "$XT_SLOT_DIR"; ';
    const first = await agent('exec', lease, '--', shell +
      'mkdir active; trap "rmdir active" EXIT; echo "$XT_LEASE" > owner; echo "$XT_SLOT $XT_RUN"');
    const second = await agent('exec', lease, '--', shell +
      'test "$(cat owner)" = "$XT_LEASE"; echo "$XT_SLOT $XT_RUN"');
    const [slot, run] = first.split(' ');
    const [again, next] = second.split(' ');
    assert.equal(again, slot);
    assert.notEqual(run, next);
    checkRules(await agent('rules','--json'),index);
    return { lease, slot };
  } finally {
    await agent('release', lease);
  }
}

try {
  const setup = ['connect','local','--name','here','--set','slots=' + slots,'--set','placement=automatic','--json'];
  const plan = JSON.parse(await invoke(null,...setup,'--dry-run'));
  assert.equal(plan.written,false);
  checkCapacity(JSON.stringify(plan),slots);
  assert.deepEqual(JSON.parse(await invoke(null,...setup)).targets,plan.targets);
  const keys = await roster();
  const start = Date.now();
  const worker = throughMcp ? mcpWork : work;
  const outcomes = await Promise.allSettled(keys.map((_, i) => worker(keys, i)));
  const errors = outcomes.filter(r => r.status === 'rejected');
  if (errors.length) throw errors[0].reason;
  assert.equal(new Set(outcomes.map(r => r.value.lease)).size, clients);
  assert.equal(new Set(outcomes.map(r => r.value.slot)).size, slots);
  assert.deepEqual(JSON.parse(await invoke(null, 'leases', '--json')).leases, []);
  const usage = JSON.parse(await invoke(null, 'agent', 'ls', '--json')).agents;
  assert.equal(usage.length, clients);
  for (const row of usage) assert.equal(row.usage.runs, 2);
  const changed = JSON.parse(await invoke(null,...resize));
  assert.equal(changed.written,true);
  assert.equal(changed.agents.length,clients);
  checkCapacity(await invoke(keys[0],'connections','--json'),1);
  console.log(throughMcp ? 'MCP' : 'CLI', clients, 'signed agents,', slots, 'slots,', clients * 2, 'runs, zero active leases in',
    ((Date.now() - start) / 1000).toFixed(1), 'seconds');
} finally {
  await rm(root, { recursive: true, force: true });
}
