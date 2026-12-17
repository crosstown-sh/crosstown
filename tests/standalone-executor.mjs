import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const Ajv = require('ajv/dist/2020.js');
const validate = new Ajv({ strict: false }).compile(require('../docs/executor-protocol.json'));
const messages = readFileSync(process.argv[2], 'utf8').trim().split('\n').map(line => JSON.parse(line));
const operations = new Set();
for (let i = 0; i < messages.length; i += 2) {
  const request = messages[i], reply = messages[i + 1];
  operations.add(request.operation);
  assert(validate(request), JSON.stringify(validate.errors));
  assert(validate(reply), JSON.stringify(validate.errors));
  assert.equal(reply.ok, true);
  for (const key of ['account', 'name', 'lease', 'operation']) assert.equal(reply[key], request[key]);
  if (request.id) assert.equal(reply.id, request.id);
  if (['list','submit'].includes(request.operation)) {
    if (request.secret_names) {
      assert.deepEqual(reply.secret_names,request.secret_names);
      assert.equal(reply[request.operation === 'list' ? 'secrets_available' : 'secrets_bound'],true);
    }
    assert.deepEqual(request.egress,['packages.example']);
    assert.deepEqual(reply.egress,request.egress);
    assert.equal(reply[request.operation === 'list' ? 'egress_supported' : 'egress_enforced'],true);
  } else {
    assert.equal(request.egress,undefined);
    assert.equal(request.secret_names,undefined);
  }
  if (request.operation === 'submit') {
    const preflight = messages[i - 1];
    assert.equal(preflight.operation, 'list');
    assert.equal(preflight.private, true);
    assert.equal(request.data.destination, preflight.destination);
    assert.equal(reply.destination, preflight.destination);
  }
}
assert.deepEqual(operations, new Set(['list', 'submit', 'inspect', 'collect', 'cancel', 'release']));
const submit = messages.find(m => m.operation === 'submit' && !m.ok);
const release = messages.find(m => m.operation === 'release' && !m.ok);
const collect = messages.find(m => m.operation === 'collect' && !m.ok);
const finished = messages.find(m => m.state === 'finished');
for (const invalid of [
  { ...submit, id: 'existing' },
  { ...submit, secret_names: ['XT_KEY'] },
  { ...submit, secret_names: ['PACKAGE_KEY','PACKAGE_KEY'] },
  { ...release, secret_names: [] },
  { ...finished, secrets_bound: true },
  { ...submit, secret_names: ['NAME=value'] },
  { ...submit, egress: ['*'] },
  { ...submit, egress: ['127.0.0.1'] },
  { ...submit, egress: ['a.io','a.io'] },
  { ...submit, runtime: 'host' },
  { ...release, egress: [] },
  { ...finished, egress_enforced: true },
  { ...submit, data: { ...submit.data, destination: '' } },
  { ...submit, data: { ...submit.data, pack: 'relative' } },
  { ...submit, data: { ...submit.data, commit: 'HEAD' } },
  { ...release, id: null },
  { ...release, data: submit.data },
  { ...collect, data: { ...collect.data, sha256: 'invalid' } },
  { ...finished, state: 'unknown' },
  { ...finished, exit: 256 },
  { ...finished, id: null },
  { ...finished, ok: false }
]) {
  assert(!validate(invalid), JSON.stringify(invalid));
}
console.log('Executor schema verified across all operations and invalid messages');
