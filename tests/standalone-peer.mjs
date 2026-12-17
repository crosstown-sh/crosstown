// Optional Rust trial feeds the actual serializer output and release CLI report on stdin.
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import assert from 'node:assert/strict';
const require = createRequire(import.meta.url);
const Ajv = require('ajv/dist/2020.js');
const ajv = new Ajv({strict:false});
ajv.addSchema(require('../docs/local-protocol.json'),'local-protocol.json');
const {components} = require('../docs/local-api.json');
ajv.addSchema({components},'local-api.json');
const validate = ajv.compile(require('../docs/peer-protocol.json'));
const {frames,report} = JSON.parse(readFileSync(0,'utf8'));
assert(ajv.validate('local-api.json#/components/schemas/PeerReport',report));
for (const frame of frames) assert(validate(frame),JSON.stringify(validate.errors));
const [member,current,agent,,sync,,refresh,refused,worker,scoped,session,forward] = frames;
assert.equal(scoped.request.operation.op,'worker');
assert.equal(forward.request.operation.channel.args[0],'port');
const permit = session.request.operation.channel.session;
assert.equal(permit.agent,session.request.caller);
assert.notEqual(permit.public,permit.agent);
function changedChannel(fields) {
  const {operation} = worker.request;
  const channel = {...operation.channel,...fields};
  return {...worker,request:{...worker.request,operation:{...operation,channel}}};
}
assert.equal(member.request.membership.role,'device');
assert.equal(refresh.result,'refresh');
assert.equal(current.result,'current');
assert.equal(refused.result,'refused');
const listing = {helper:permit.helper,args:['sessions','/work']};
const attachment = {helper:permit.helper,args:['attach','/work',permit.lease]};
const keyboard = {helper:permit.helper,args:['keys-view','/work','sample','1',permit.run]};
assert(validate(changedChannel({helper:permit.helper,args:['managed-inventory','/work','2','node']})),JSON.stringify(validate.errors));
assert(validate(changedChannel(keyboard)),JSON.stringify(validate.errors));
const restoration = {helper:permit.helper,args:['restore','/work',permit.lease,'200','500']};
assert(validate(changedChannel(restoration)),JSON.stringify(validate.errors));
assert(validate(changedChannel(listing)),JSON.stringify(validate.errors));
assert(validate(changedChannel(attachment)),JSON.stringify(validate.errors));
const checkImage = {helper:null,args:['container-check','/work','sha256:'+'a'.repeat(64)]};
assert(validate(changedChannel(checkImage)),JSON.stringify(validate.errors));
assert(validate(changedChannel({helper:null,args:['container-plan','/work',checkImage.args[2]]})),JSON.stringify(validate.errors));
assert(!validate(changedChannel({helper:null,args:['container-plan','/work','latest']})));
assert(!validate(changedChannel({helper:null,args:['container-plan','/work',checkImage.args[2],'untrusted']})));
assert(validate(changedChannel({helper:null,args:['vm-check','/work',checkImage.args[2]]})),JSON.stringify(validate.errors));
assert(!validate(changedChannel({helper:null,args:['vm-check','/work','latest']})));
assert(!validate(changedChannel({helper:null,args:['vm-check','/work',checkImage.args[2],'/disk']})));
for (const op of ['run-vm','run-container','guest-files','guest-files-ack']) {
  const job = {helper:permit.helper,args:[op,'/work','sample','1',permit.run]};
  assert(validate(changedChannel(job)),JSON.stringify(validate.errors));
  assert(!validate(changedChannel({...job,helper:null})));
  assert(!validate(changedChannel({...job,session:permit})));
  assert(!validate(changedChannel({...job,args:[op,'/work','sample','0',permit.run]})));
}
for (const invalid of [
  changedChannel({...checkImage,args:['container-check','/work','latest']}),
  changedChannel({...checkImage,args:[...checkImage.args,'/socket']}),
  changedChannel({...keyboard,session:permit}),
  changedChannel({...keyboard,helper:null}),
  changedChannel({...keyboard,args:['keys-view','/work','sample','0',permit.run]}),
  changedChannel({...keyboard,args:['keys-view','/work','sample','1']}),
  changedChannel({...restoration,session:permit}),
  changedChannel({...restoration,args:['restore','/work',permit.lease,'0','80']}),
  changedChannel({...restoration,args:['restore','/work',permit.lease,'24','501']}),
  changedChannel({...listing,helper:null}),
  changedChannel({...listing,args:['sessions','/work','all']}),
  changedChannel({...attachment,args:['attach','/work','not-a-lease']}),
  changedChannel({...attachment,session:permit}),
  {...session,request:{...session.request,membership:member.request.membership}},
  {...session,request:{...session.request,operation:{op:'worker',channel:{...session.request.operation.channel,args:['queue-signed','/work']}}}},
  {...session,request:{...session.request,operation:{op:'worker',channel:{...session.request.operation.channel,session:{...permit,seed:'forbidden'}}}}},
  changedChannel({helper:'invalid'}),
  changedChannel({args:['bash','/work']}),
  changedChannel({args:['probe','relative','2']}),
  changedChannel({extra:'unexpected'}),
  {...member,secret:'private'},
  {...member,request:{...member.request,version:2}},
  {...agent,request:{...agent.request,operation:sync.request.operation}},
  {...agent,request:{...agent.request,membership:{...agent.request.membership,roster:refresh.roster}}},
  {...agent,signature:'0'},
  {...sync,request:{...sync.request,operation:{op:'sync',target:'here'}}},
  {...current,capacity:{...current.capacity,workspace:'example'}},
  {...refused,roster:refresh.roster}
]) assert(!validate(invalid));
