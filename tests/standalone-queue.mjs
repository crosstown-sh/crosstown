// Check the queue schema, lost offers and replay against a disposable native worker.
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import { createSocket } from 'node:dgram';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';

import {createHash,sign} from 'node:crypto';
import {roster} from './worker-roster.mjs';

const require = createRequire(import.meta.url);
const Ajv = require('ajv/dist/2020.js');
const validate = new Ajv({strict:false}).compile(require('../docs/worker-queue.json'));
const worker = process.env.XT_TEST_BINS ? join(process.env.XT_TEST_BINS,'xtd') : fileURLToPath(new URL('../target/standalone-check/release/xtd', import.meta.url));
const root = mkdtempSync(join(tmpdir(), 'xt-worker-wire-'));
const processes = [];
const opts = {cwd:root,env:{HOME:root,PATH:'/usr/bin:/bin'}};

async function nextMessage(lines) {
  let timeout;
  const deadline = new Promise((_,reject) => {
    timeout = setTimeout(() => reject(Error('worker did not reply')), 10000);
  });
  try {
    const line = await Promise.race([lines.next(),deadline]);
    assert(!line.done,'missing status');
    const msg = JSON.parse(line.value);
    assert(validate(msg),JSON.stringify(validate.errors));
    return msg;
  } finally { clearTimeout(timeout); }
}

// Generate requests independently of the Rust client. The caller knows
// only the pinned keys, public grant and the challenge on this connection.
async function signedTrial() {
  const {admin,device,member,callers,agents,revoke} = roster(root,2,1);
  writeFileSync(join(root,'queue.toml'),'slots=1\n[trust]\nstate_dir='+
    JSON.stringify(join(root,'worker-state'))+'\ntarget="pool"\nallow_agents=true\n');
  const hash = data => createHash('sha256').update(data).digest('hex');
  const signature = (who,op) => {
    const g = agents.find(a=>a.key===who.key);
    const grant = g ? {name:g.name,key:g.key,issuer:g.issuer,expires:g.expires,targets:g.targets,
      secrets:g.secrets,budget_usd_micros:g.budget_usd_micros} : null;
    const scope = hash(JSON.stringify([admin,device,'pool',who.key,grant]));
    const bytes = JSON.stringify(['crosstown/worker/v1',scope,root,op]);
    return sign(null,Buffer.from(bytes),who.privateKey).toString('hex');
  };
  const begin = async (caller,alter=(t)=>t) => {
    const child=spawn(worker,['1','queue-signed',root],opts);
    processes.push(child);
    const lines=createInterface({input:child.stdout})[Symbol.asyncIterator]();
    const read = () => nextMessage(lines);
    const {turn}=await read();
    const request={version:1,id:'l-signed-'+turn,turn,workspace:'sample',cache_key:null,
      agent:caller!==member,class:'pass',needs:{cpu:0,mem:0,disk:0},peak:null,slots:1};
    const ticket=alter({request,signer:caller.key,signature:signature(caller,['queue',request])});
    assert(validate(ticket),JSON.stringify(validate.errors));
    assert(!validate({...ticket,signature:ticket.signature.slice(1)}));
    child.stdin.write(JSON.stringify(ticket)+'\n');
    return {status:await read(),ticket,child};
  };
  const caller=callers[0];
  // A separate implementation signs the relay request. The wire carries
  // the name and timestamp. Only the worker knows the LAN endpoint.
  const receiver=createSocket('udp4');
  try {
    receiver.bind(0,'127.0.0.1');
    await once(receiver,'listening');
    const endpoint='mac="02:11:22:33:44:55",broadcast="127.0.0.1",port='+receiver.address().port;
    writeFileSync(join(root,'queue.toml'),'slots=1\n[trust]\nstate_dir='+
      JSON.stringify(join(root,'worker-state'))+'\ntarget="pool"\nallow_agents=true\n[wake]\nstudio={'+endpoint+'}\n');
    const packets=[];
    receiver.on('message',p=>packets.push(p));
    const now=Math.floor(Date.now()/1000);
    function wake(who,stamp,signedTarget,expected) {
      const proof=signature(who,['wake',signedTarget,stamp]);
      const out=spawnSync(worker,['1','wake',root,'studio',String(stamp),who.key,proof],
        {...opts,encoding:'utf8',timeout:10000});
      assert.equal(out.status,expected,out.stderr);
      return out.stdout.trim();
    }
    wake(member,now-120,'studio',125);
    wake(member,now,'other',125);
    wake(caller,now,'studio',125);
    assert.equal(wake(member,now,'studio',0),'sent');
    assert.equal(wake(member,now,'studio',0),'shared');
    await new Promise(resolve=>setTimeout(resolve,200));
    const expected=Buffer.from('ff'.repeat(6)+'021122334455'.repeat(16),'hex');
    assert.deepEqual(packets,[expected]);
  } finally {
    receiver.close();
  }
  console.log('Signed wake relay, changed target, stale timestamp, grant scope and duplicate packet checks passed.');
  const bad=await begin(caller,t=>({...t,request:{...t.request,workspace:'changed'}}));
  assert.match(bad.status.reason,/invalid signature/);
  const priority=await begin(caller,t=>{
    const request={...t.request,agent:false};
    return {...t,request,signature:signature(caller,['queue',request])};
  });
  assert.match(priority.status.reason,/human priority/);
  const changedRuntime=await begin(caller,t=>({...t,request:{...t.request,runtime:'container'}}));
  assert.match(changedRuntime.status.reason,/invalid signature/);
  const valid=await begin(member);
  assert.deepEqual(valid.status,{state:'ready',slot:1});
  const replay=await begin(member,()=>valid.ticket);
  assert.match(replay.status.reason,/challenge/);
  const reserve=(request,owner,ttl,expected,mode='reserve',signed='reserve')=>{
    const {id,turn,workspace}=request;
    const proof=signature(owner,[signed,workspace,1,id,30000000,30000000,turn]);
    const out=spawnSync(worker,['1',mode,root,workspace,'1',id,String(ttl),'30000000',turn,proof],
      {...opts,encoding:'utf8',timeout:10000});
    assert.equal(out.status,expected,out.stderr);
  };
  const req=valid.ticket.request;
  const control = action => {
    const out = spawnSync(worker,['worker',action,root],{...opts,encoding:'utf8',timeout:10000});
    assert.equal(out.status,0,out.stderr);
    return JSON.parse(out.stdout);
  };
  const closing = control('drain');
  assert.deepEqual(closing.offered,[1]);
  assert.equal(closing.drained,false);
  assert.match((await begin(caller)).status.reason,/draining/);
  reserve(req,member,30000001,125);
  reserve(req,caller,30000000,125);
  reserve(req,member,30000000,125,'reserve-live','reserve');
  reserve(req,member,30000000,125,'reserve','reserve-live');
  reserve(req,member,30000000,0);
  assert.deepEqual(control('status').occupied,[1]);
  const body=JSON.stringify({directory:'.',setup:'',command:'true',env:'',commit:'f'.repeat(40),lease:req.id,
    lease_demand:{class:'pass',needs:{cpu:0,mem:0,disk:0},peak:null}});
  const proof=signature(member,['run','sample',1,'launch',hash(body)]);
  function launch(frame,reason) {
    const out=spawnSync(worker,['1','run',root,'sample','1','launch'],
      {...opts,input:frame+'\0',encoding:'utf8',timeout:10000});
    assert.equal(out.status,125);
    assert.match(out.stderr,reason);
  }
  launch(body,/signed launch/);
  launch('signed-v1 '+proof+'\n'+body.replace('true','false'),/invalid signature/);
  launch('signed-v1 '+signature(caller,['run','sample',1,'launch',hash(body)])+'\n'+body,/invalid signature/);
  // No repository exists. Even a failed checkout must burn this command ID.
  launch('signed-v1 '+proof+'\n'+body,/couldn't check out/);
  launch('signed-v1 '+proof+'\n'+body,/consume signed run ID/);
  operation('release',req,0);
  assert.equal(control('status').drained,true);
  assert.equal(control('resume').draining,false);
  reserve(req,member,30000000,125);
  const configure = minimum => writeFileSync(join(root,'queue.toml'),'slots=1\nminimum_runtime='+
    JSON.stringify(minimum)+'\n[trust]\nstate_dir='+JSON.stringify(join(root,'worker-state'))+
    '\ntarget="pool"\nallow_agents=true\n');
  configure('container');
  assert.equal(control('status').minimum_runtime,'container');
  assert.match((await begin(member)).status.reason,/requires runtime container/);
  const container=await begin(caller,t=>{
    const request={...t.request,runtime:'container'};
    return {...t,request,signature:signature(caller,['queue',request])};
  });
  assert.deepEqual(container.status,{state:'ready',slot:1});
  // A signed container grant cannot be consumed as a host reservation,
  // even if the worker now permits host work.
  configure('host');
  reserve(container.ticket.request,caller,30000000,125);
  const closed=once(container.child,'exit');
  container.child.stdin.end();
  await closed;
  console.log('Worker runtime, changed signature scope and container ticket binding passed.');
  configure('vm');
  const vm = {runtime:'vm',vm_image:'sha256:'+'a'.repeat(64)};
  assert(!validate({...req,runtime:'vm'}));
  assert(!validate({...req,vm_image:vm.vm_image}));
  assert(!validate({...req,...vm,cache_key:'a'.repeat(64)}));
  const changedDisk = await begin(caller,t=>{
    const request={...t.request,...vm};
    const proof=signature(caller,['queue',request]);
    return {...t,request:{...request,vm_image:'sha256:'+'b'.repeat(64)},signature:proof};
  });
  assert.match(changedDisk.status.reason,/invalid signature/);
  const noPolicy=await begin(caller,t=>{
    const request={...t.request,...vm};
    return {...t,request,signature:signature(caller,['queue',request])};
  });
  assert.match(noPolicy.status.reason,/vm\.toml/);
  configure('host');
  console.log('Signed VM ticket, disk substitution and missing worker policy checks passed.');
  const pending=await begin(caller);
  assert.deepEqual(pending.status,{state:'ready',slot:1});
  revoke();
  reserve(pending.ticket.request,caller,30000000,125);
  const missing=await begin(caller);
  assert.match(missing.status.reason,/revoked/);
  console.log('Signed tickets, device and agent keys, priority, replay, changed TTL, command substitution, lease ownership and revocation passed.');
}


const trial = async (i, max = 1) => {
  const req = {version:1, id:'l-queue-' + i, turn:String(i).padStart(32,'0'), workspace:'sample',
    agent:false, class:'pass', slots:max, needs:{cpu:0,mem:0,disk:0}, peak:null, cache_key:null};
  assert(validate(req),JSON.stringify(validate.errors));
  assert(!validate({...req,command:'echo nope'}));
  const child = spawn(worker, ['1','queue',root], opts);
  processes.push(child);
  const lines = createInterface({input:child.stdout})[Symbol.asyncIterator]();
  child.stdin.write(JSON.stringify(req)+'\n');
  const next = () => nextMessage(lines);
  return {req,child,next};
};
function operation(action,req,expected) {
  const args = ['1',action,root,req.workspace,'1',req.id];
  if (action === 'reserve') args.push('30000000','30000000',req.turn);
  const out = spawnSync(worker,args,{...opts,encoding:'utf8',timeout:10000});
  assert.equal(out.status,expected,out.stderr);
}

try {
  mkdirSync(join(root,'run'));
  writeFileSync(join(root,'queue.toml'),'slots=1\n');
  const tooMany = await trial(1,2);
  assert.equal((await tooMany.next()).state,'refused');
  const first = await trial(2);
  const ready = {state:'ready',slot:1};
  assert.deepEqual(await first.next(),ready);
  const second = await trial(3);
  assert.equal((await second.next()).state,'waiting');
  const snapshot = spawnSync(worker,['1','probe',root,'1'],{...opts,encoding:'utf8',timeout:10000});
  assert.equal(snapshot.status,0,snapshot.stderr);
  assert.deepEqual(JSON.parse(snapshot.stdout).worker_queue,{waiting:1,offered:[1]});
  operation('reserve',second.req,125);
  operation('reserve',{...first.req,id:'not-the-holder'},125);
  operation('reserve',{...first.req,workspace:'other'},125);
  const gone = once(first.child,'exit');
  first.child.kill('SIGKILL');
  await gone;
  assert.deepEqual(await second.next(),ready);
  operation('reserve',first.req,125);
  operation('reserve',second.req,0);
  operation('release',second.req,0);
  const empty = spawnSync(worker,['1','probe',root,'1'],{...opts,encoding:'utf8',timeout:10000});
  assert.equal(empty.status,0,empty.stderr);
  assert.deepEqual(JSON.parse(empty.stdout).worker_queue,{waiting:0,offered:[]});
  operation('reserve',second.req,125);
  const final = await trial(4);
  assert.deepEqual(await final.next(),ready);
  const done=once(final.child,'exit');
  final.child.stdin.end();
  await done;
  await signedTrial();
  console.log('Queue wire, offer loss, identity, workspace, slot and single-use handoff checks passed.');
} finally {
  for (const child of processes) {
    child.stdin.end();
    if (child.exitCode === null && child.signalCode === null) await once(child,'exit');
  }
  rmSync(root,{force:true,recursive:true});
}
