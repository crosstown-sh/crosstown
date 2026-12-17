import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { join } from 'node:path';

const require = createRequire(import.meta.url);
const Ajv = require('ajv/dist/2020.js');
const schema = require('../docs/machine-protocol.json');
const validate = new Ajv({ strict: false }).compile(schema);
const root = process.argv[2];
const read = name => readFileSync(join(root, name), 'utf8').trim();
const messages = read('wire.jsonl').split('\n').map(line => JSON.parse(line));
const boot = JSON.parse(read('boot.json'));
const stop = JSON.parse(read('stops'));
const stopped = JSON.parse(read('stop-receipt.json'));
const examples = readFileSync(new URL('../docs/external-machines.md', import.meta.url), 'utf8');
const docs = Array.from(examples.matchAll(/```json\n([^`]+)```/g), m => JSON.parse(m[1]));
assert.equal(docs.length, 3);
for (const msg of [...messages, boot, stop, stopped, ...docs]) {
  assert(validate(msg), JSON.stringify({ msg, errors: validate.errors }));
}
assert.deepEqual(new Set(messages.map(m => m.operation)), new Set(['list', 'acquire', 'inspect', 'release']));
const create = messages.find(m => m.operation === 'acquire' && !m.ok);
assert.deepEqual(create.watchdog, boot.binding.watchdog);
assert.equal(create.expires_at, boot.binding.watchdog.expires_at);
assert.equal(stop.id, boot.binding.id);
assert.equal(stop.lease, create.lease);
assert.equal(stop.reason, 'budget');
const endpoint = messages.find(m => m.operation === 'inspect' && m.state === 'present' && m.address);
assert.equal(endpoint.port,3222);
assert.equal(endpoint.host_keys.length,1);
const release = messages.find(m => m.operation === 'release' && !m.ok);
for (const invalid of [
  { ...endpoint, port: 0 },
  { ...endpoint, port: 65536 },
  { ...endpoint, host_keys: [] },
  { ...endpoint, host_keys: [endpoint.host_keys[0], endpoint.host_keys[0]] },
  { ...endpoint, host_keys: ['ssh-ed25519 wrong\n* added'] },
  { ...create, id: 'preassigned' },
  { ...create, watchdog: { ...create.watchdog, ttl: 0 } },
  { ...create, command: 'untrusted' },
  { ...release, id: null },
  { ...release, watchdog: create.watchdog },
  { ...boot, stop: ['relative'] },
  { ...boot, binding: { ...boot.binding, lease: '' } },
  { ...stop, reason: 'unrecognised' },
  { ...stopped, ok: false },
  { ...stopped, id: null }
]) {
  assert(!validate(invalid), JSON.stringify(invalid));
}
console.log('Machine and watchdog schema verified against release messages, documented examples and invalid inputs');
