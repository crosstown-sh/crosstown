// Disposable public rosters for the two worker pilots. No keychain access.
import {generateKeyPairSync, sign} from 'node:crypto';
import {mkdirSync, writeFileSync} from 'node:fs';
import {join} from 'node:path';

function pair() {
  const {privateKey, publicKey} = generateKeyPairSync('ed25519');
  const key = Buffer.from(publicKey.export({format:'jwk'}).x, 'base64url').toString('hex');
  return {key,privateKey};
}

export function roster(root, clients, computers) {
  const admin = pair();
  const host = pair();
  const devices = Array.from({length:computers},pair);
  const members = [host,...devices].map(p=>p.key).sort();
  const callers = Array.from({length:clients},pair);
  const agents = callers.map(({key},i)=>({
    budget_usd_micros:0, expires:Math.floor(Date.now()/1000)+600,
    issuer:devices[i%computers].key, key, name:'builder-'+i, secrets:[],targets:['pool']
  })).sort((a,b)=> a.key < b.key ? -1 : 1);
  const identity = join(root,'worker-state','identity');
  function signed(revision,agents) {
    const data = ['crosstown/roster/v2',admin.key,revision,members,agents];
    const signature = sign(null,Buffer.from(JSON.stringify(data)),admin.privateKey).toString('hex');
    return JSON.stringify({revision,devices:members,agents,signature});
  }
  const first = signed(1,agents);
  for (const [i,key] of [host,...devices].entries()) {
    const dir = i===0 ? identity : join(root,'device-'+(i-1),'identity');
    mkdirSync(dir,{mode:0o700,recursive:true});
    writeFileSync(join(dir,'pin.json'),JSON.stringify({admin:admin.key,device:key.key}));
    writeFileSync(join(dir,'roster-00000000000000000001.json'),first);
  }
  const revoke = () => writeFileSync(join(identity,'roster-00000000000000000002.json'),
    signed(2,agents.filter(agent=>agent.key!==callers[0].key)));
  return {admin:admin.key,device:host.key,member:devices[0],callers,agents,revoke};
}

// Only the Python driver uses this private pipe. Keys stay in memory.
if (process.argv[2]==='--fixture') {
  const {device,callers} = roster(process.argv[3],Number(process.argv[4]),Number(process.argv[5]));
  const keys = callers.map(({privateKey})=>'xt1_'+Buffer.from(
    privateKey.export({format:'jwk'}).d,'base64url').toString('hex'));
  process.stdout.write(JSON.stringify({device,keys}));
}
