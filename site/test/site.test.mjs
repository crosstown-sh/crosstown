import {test} from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync, mkdtempSync, writeFileSync, rmSync} from 'node:fs';
import {execFileSync} from 'node:child_process';
import {createPublicKey} from 'node:crypto';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {serve} from '../preview.mjs';
import {packages} from '../packages.mjs';
import {pose,fleet,signal,period} from '../src/traffic.mjs';
import {worksWith} from '../catalogue.mjs';
import worker from '../worker.mjs';

test('every command waits, moves on green and returns continuously to its first pose',()=>{
  const rate=50, states=fleet.map(()=>({departures:0,waiting:false}));
  const at=t=>fleet.map(c=>pose(t,c));
  let previous=at(-1/rate);
  for(let i=0;i<period*rate;i++){
    const t=i/rate, current=at(t);
    assert(!(signal(t,0)==='green' && signal(t,1)==='green'));
    current.forEach(({position,side,distance},j)=>{
      const delta=position.distanceTo(previous[j].position);
      assert(delta<.12,'jump at '+t);
      if(delta<.0001 && signal(t,side)==='red')states[j].waiting=true;
      if(distance<previous[j].distance){
        states[j].departures++;
        assert.equal(signal(t,side),'green');
      }
      for(const other of current.slice(0,j))
        assert(position.distanceTo(other.position)>1.5,'overlap at '+t);
    });
    previous=current;
  }
  for(const [i,car] of fleet.entries()){
    assert.equal(states[i].departures,car.slot===2?3:2);
    assert(states[i].waiting);
    assert(pose(period,car).position.distanceTo(pose(0,car).position)<1e-6);
  }
});

const read=path=>readFileSync(new URL('../dist'+path,import.meta.url),'utf8');
const docs=JSON.parse(read('/assets/search.json'));
test('the installation guide covers adding, checking and removing the terminal link',()=>{
  const guide=read('/docs/index.html');
  for(const label of ['Terminal link','command -v xt','xt-tray --link-xt','xt-tray --unlink-xt'])
    assert(guide.includes(label),label);
});
test('a new installation can set up a first target before listing targets',()=>{
  const guide=read('/docs/index.html');
  const mac=guide.slice(guide.indexOf('id="get-the-mac-app"'),guide.indexOf('id="get-the-linux-app"'));
  const linux=guide.slice(guide.indexOf('id="get-the-linux-app"'),guide.indexOf('id="use-xt-in-future-terminals"'));
  for(const label of ['Connections','This computer','Concurrent slots','Preview','Save connection'])
    assert(mac.includes(label),label);
  for(const cmd of ['xt --version','xt ui --connections','xt connect local --name here --set slots=2 --set placement=automatic'])
    assert(linux.includes(cmd),cmd);
  assert(linux.indexOf('xt targets')>linux.indexOf('xt connect local'));
});
// Release-status wording must stay off public pages. Preview on its own is a console button.
const prerelease=/\bpreview (?:release|build|version|download|archive)s?\b|\b(?:public|developer|technical|private|early) preview\b|\bin preview\b|-preview\.(?:zip|tar\.gz)|available privately|private archives|public downloads are coming|early access/i;
test('all published links, images and navigation fragments resolve',()=>{
  assert.equal(new Set(docs.map(d=>d.href)).size,19);
  for(const cmd of ['xt setup shims','amp mcp add crosstown','amp skill add','xt agent new amp'])
    assert(read('/docs/amp/index.html').includes(cmd),cmd);
  for(const route of ['/',...docs.map(d=>d.href)]){
    const html=read(route+'index.html');
    assert.doesNotMatch(html,prerelease,route);
    assert.equal((html.match(/<h1\b/g)||[]).length,1,route);
    const ids=Array.from(html.matchAll(/ id="([^"]+)"/g),m=>m[1]);
    assert.equal(ids.length,new Set(ids).size,route);
    for(const [,link] of html.matchAll(/(?:href|src)="([^"]+)"/g)){
      const url=new URL(link,'https://example.invalid'+route);
      if(url.origin!=='https://example.invalid'){
        assert.equal(url.protocol,'https:');
        assert(!link.startsWith('//'));
        continue;
      }
      const target=read(url.pathname+(url.pathname.endsWith('/')?'index.html':''));
      if(url.hash)assert(target.includes('id="'+url.hash.slice(1)+'"'),route+' → '+link);
    }
  }
});
test('the still, software checks, logs and hosted status are in the static output',()=>{
  assert.equal(read('/assets/junction.webp').slice(8,12),'WEBP');
  assert.match(read('/index.html'),/Coming soon/);
  assert.doesNotMatch(read('/assets/search.json'),prerelease);
  assert.match(read('/docs/software/index.html'),/env\.PATH/);
  assert.match(read('/docs/connections/index.html'),/xt_connections/);
  assert.match(read('/docs/connections/index.html'),/href="\/docs\/sign-in\/"/);
  assert.match(read('/docs/sign-in/index.html'),/Renew sign-in/);
  assert.match(read('/docs/sign-in/index.html'),/href="\/docs\/connections\/#sign-in-to-an-adapter"/);
  assert.match(read('/docs/logs/index.html'),/--search/);
  assert.doesNotMatch(read('/assets/search.json'),/cargo build --locked|standalone-check|build from source/i);
  assert.match(read('/docs/shims/index.html'),/xt setup shims/);
  assert.match(read('/docs/shims/index.html'),/xt overflow --off --apply/);
  assert(read('/docs/shims/index.html').includes('xt shims capture on --apply'));
  assert(read('/docs/monitor/index.html').includes('Output capture'));
  assert(read('/docs/connections/index.html').includes('href="/docs/shims/#choose-overflow-workers"'));
  assert.match(read('/docs/monitor/index.html'),/href="\/docs\/shims\/"/);
  assert.match(read('/docs/cloud/index.html'),/Coming soon/);
  assert.match(read('/docs/index.html'),/Get the Linux app/);
  assert.match(read('/docs/index.html'),/--no-source/);
  assert.doesNotMatch(read('/docs/index.html')+read('/assets/search.json'), /\/downloads\/|Crosstown-[0-9.]+-[\w-]+-preview\.(zip|tar\.gz)/);
  for(const d of docs)assert(d.search.length>380,d.href);
});


test('a filename alone cannot identify an Apple-notarised download',()=>{
  const folder=mkdtempSync(join(tmpdir(),'crosstown-site-'));
  try {
    const file=join(folder,'Crosstown-0.1.0-macOS-arm64.zip');
    writeFileSync(file,'not the approved release');
    assert.throws(()=>serve(0,file),/digest mismatch/);
    const local=join(folder,'Crosstown-0.1.0-macOS-arm64-preview.zip');
    writeFileSync(local,'local build');
    assert.throws(()=>packages(local,null,null,true),/notarised Mac app/);
    assert.throws(()=>packages(null,null,null,true),/Missing archive/);
    const intel=join(folder,'Crosstown-0.1.0-macOS-x64.zip');
    writeFileSync(intel,'no Apple ticket');
    assert.throws(()=>packages(null,null,null,false,intel),/Unknown Mac release/);
    assert.throws(()=>packages(intel,null,null),/Expected a Crosstown archive/);
    const linux=join(folder,'Crosstown-0.1.0-linux-x64.tar.gz');
    writeFileSync(linux,'local Linux build');
    const page=packages(null,null,linux).inject('<h2 id="get-the-linux-app">Get the Linux app</h2>');
    assert.match(page,/v0\.1\.0 · .* · Unsigned/);
    assert.doesNotMatch(page,/preview/i);
  } finally {
    rmSync(folder,{recursive:true,force:true});
  }
});

test('the public library lists every app connection with a working guide and inspection command',()=>{
  const entries=JSON.parse(readFileSync(new URL('../../src/onboard/catalog.json',import.meta.url),'utf8'));
  const html=read('/docs/connections/index.html');
  assert(read('/index.html').includes('href="/docs/connections/#library"'));
  const cards=[...html.matchAll(/<details class="service" id="service-([^"]+)"[^>]*>([\s\S]*?)<\/details>/g)];
  assert.deepEqual(cards.map(c=>c[1]),entries.map(c=>c.id));
  for(const [,id,body] of cards){
    assert(body.includes('xt connections --search '+id+' --json'));
    const anchor=body.match(/href="#([^"]+)"/)[1];
    assert(html.includes('id="'+anchor+'"'),id+' links to missing '+anchor);
  }
});

test('every page links to one source repository, its licence and the studio',()=>{
  const home=read('/index.html');
  const repo=home.match(/<a class="github-stars" href="([^"]+)"/)[1];
  assert.match(repo,/^https:\/\/github\.com\/[\w.-]+\/[\w.-]+$/);
  const licence=home.match(/Open source under ([^,<]+), by /)[1];
  const actions=home.slice(home.indexOf('<div class="actions">'),home.indexOf('</div>',home.indexOf('<div class="actions">')));
  assert.match(actions,new RegExp('Download for Mac <span>↓</span></a><a class="quiet" href="'+repo+'">View source <span>↗</span></a>'));
  for(const route of ['/',...docs.map(d=>d.href)]){
    const html=read(route+'index.html');
    // The count stays hidden until GitHub answers, so a private repository shows just "Star".
    assert(html.includes('<a class="github-stars" href="'+repo+'" data-github-stars="'+new URL(repo).pathname.slice(1)+'"'),route);
    assert(html.includes('<span class="star-word">Star</span></span><span class="github-stars-count" aria-hidden="true" hidden>'),route);
    assert(html.includes('<a href="'+repo+'#licence">'+licence+'</a><a href="'+repo+'">GitHub ↗</a>'),route);
    assert(html.includes('Open source under '+licence+', by <a href="https://tinytiger.studio">Tiny Tiger Studio</a>'),route);
    const chrome=html.slice(html.indexOf('<header'),html.indexOf('</header>'))+html.slice(html.indexOf('<footer'));
    assert.deepEqual([...new Set(Array.from(chrome.matchAll(/https:\/\/github\.com\/[^"/]+\/[^"/#]+/g),m=>m[0]))],[repo],route);
    assert(!/%[A-Z]+%/.test(html),route);
  }
});

test('the home page and quickstart link straight to the files a release publishes',()=>{
  const script=readFileSync(new URL('../../scripts/release.sh',import.meta.url),'utf8');
  for(const name of ['Crosstown-macOS-$1.zip','Crosstown-linux-$1.tar.gz'])assert(script.includes(name),name);
  const packages=['macOS-arm64.zip','macOS-x64.zip','linux-arm64.tar.gz','linux-x64.tar.gz'].map(n=>'Crosstown-'+n);
  const base='https://github.com/crosstown-sh/crosstown/releases/latest/download/';
  const linked=html=>[...new Set(Array.from(html.matchAll(/href="([^"]+\/releases\/[^"]+)"/g),m=>m[1]))].sort();
  const home=read('/index.html'),guide=read('/docs/index.html');
  assert.deepEqual(linked(home),packages.map(n=>base+n).sort());
  assert.deepEqual(linked(guide),[...packages,'SHA256SUMS','SHA256SUMS.sshsig'].map(n=>base+n).sort());
  for(const command of ['brew install --cask crosstown-sh/tap/crosstown','curl -fsSL https://crosstown.sh/install | sh'])
    for(const html of [home,guide])assert(html.includes(command+'</code>'),command);
});

const escape=s=>s.replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;').replaceAll('"','&quot;');
// Each chip with the route label above it.
const chipsOf=html=>[...html.matchAll(/<p class="reach">([^<]+)<\/p><ul class="chips">([\s\S]*?)<\/ul>/g)].flatMap(([,reach,list])=>
  [...list.matchAll(/<a href="\/docs\/connections\/#service-([^"]+)"[^>]*>([^<]+)<\/a>/g)].map(([,id,title])=>({id,title,reach})));
// What the page may say about a route. SSH entries reach only machines that already exist.
const reachOf=({kind,driver})=>({local:'On this computer',container:'On this computer',ssh:'Existing machines over SSH',
  github:'Through GitHub Actions',circleci:'Through CircleCI'})[kind]
  ?? (!driver?'Needs an adapter you install':kind==='external'?'Rented for each job · nothing to install':'Sent to the provider · nothing to install');

test('the home page lists every catalogue connection once, by how it connects',()=>{
  const entries=JSON.parse(readFileSync(new URL('../../src/onboard/catalog.json',import.meta.url),'utf8'));
  const home=read('/index.html');
  const start=home.indexOf('<section id="works-with"'),end=home.indexOf('<section id="cloud"');
  assert(home.indexOf('<section id="workflow"')<start && start<end);
  const section=home.slice(start,end);
  const chips=chipsOf(section);
  assert.deepEqual(chips.map(c=>c.id).sort(),entries.map(e=>e.id).sort());
  for(const chip of chips){
    const entry=entries.find(e=>e.id===chip.id);
    assert.equal(chip.title,escape(entry.title),chip.id);
    assert.equal(chip.reach,reachOf(entry),chip.id);
  }
  assert(section.includes('See all '+entries.length+' connections'));
  assert.equal(section.includes('works-featured'),entries.some(e=>e.id==='boat'));
  assert.doesNotMatch(section,/<img|<svg|logo|\bfree\b|fast|cheap|price|certified|partner/i);
});

test('the Works with section features boat only when the catalogue has its built-in connector',()=>{
  const fixture=[
    {id:'local',title:'This computer',kind:'local',category:'Local',summary:'Run commands in your current workspace.'},
    {id:'aws',cloud:'ec2',title:'Amazon EC2',kind:'ssh',category:'Cloud hosts',summary:'Use your existing EC2 instance over SSH.'},
    {id:'external',title:'Machine adapter',kind:'external',category:'Adapters',summary:'Use an installed adapter to request temporary SSH workers.'},
    {id:'boat-ci',title:'boat CI',kind:'github',category:'CI',summary:'Run on boat CI runners through GitHub Actions.',runner:'boat'},
    {id:'boat',title:'boat',kind:'external',driver:'boat',category:'Sandboxes',summary:'Rent a boat sandbox for each job with your API key. No adapter to install.',guidance:'Sign in with your boat API key.'},
  ];
  const html=worksWith(escape,fixture);
  assert.deepEqual(chipsOf(html).map(c=>[c.id,c.reach]),[
    ['local','On this computer'],
    ['boat-ci','Through GitHub Actions'],
    ['boat','Rented for each job · nothing to install'],
    ['aws','Existing machines over SSH'],
    ['external','Needs an adapter you install'],
  ]);
  assert.match(html,/Your machine first, then boat\./);
  assert.match(html,/you don’t need to install an adapter\. boat CI runners work through GitHub Actions\./);
  assert(html.includes('<a href="/docs/connections/#service-boat">Set up boat →</a>'));
  assert(html.includes('<a href="/docs/connections/#service-boat-ci">Set up boat CI →</a>'));
  assert.match(html,/Clouds and sandboxes <span>2<\/span>/);
  assert.match(html,/See all 5 connections/);
  // Without the boat connector there is no featured line to link to a missing entry.
  const plain=worksWith(escape,fixture.filter(s=>s.id!=='boat'));
  assert.doesNotMatch(plain,/works-featured|#service-boat"|Sandboxes|sandboxes/);
  assert(plain.includes('#service-boat-ci'));
  assert.doesNotMatch(worksWith(escape,fixture.slice(0,3)),/boat/);
  // The build stops when a claim on the page would be false or an entry would be left out.
  assert.throws(()=>worksWith(escape,fixture.map(s=>s.id==='boat'?{...s,driver:undefined}:s)),/built-in boat connector/);
  assert.throws(()=>worksWith(escape,fixture.map(s=>s.id==='boat-ci'?{...s,kind:'circleci'}:s)),/GitHub Actions route/);
  assert.throws(()=>worksWith(escape,[...fixture,{id:'mainframe',title:'Mainframe',kind:'ssh',category:'Mainframes',summary:''}]),/Works with group for Mainframes/);
});

test('every page has its canonical address and share card, and the sitemap lists them all',()=>{
  const origin='https://crosstown.sh';
  const routes=['/',...docs.map(d=>d.href)];
  for(const route of routes){
    const html=read(route+'index.html');
    assert(html.includes('<link rel="canonical" href="'+origin+route+'">'),route);
    assert(html.includes('<meta property="og:url" content="'+origin+route+'">'),route);
    assert(html.includes('<meta property="og:image" content="'+origin+'/assets/share.jpg">'),route);
    assert(html.includes('<meta name="twitter:card" content="summary_large_image">'),route);
    // Only a deploy built with XT_SITE_NOINDEX=1 asks search engines to skip pages.
    assert.doesNotMatch(html,/name="robots"/,route);
  }
  const jpeg=readFileSync(new URL('../dist/assets/share.jpg',import.meta.url));
  assert.equal(jpeg.readUInt16BE(0),0xffd8);
  const sitemap=read('/sitemap.xml');
  assert.deepEqual(Array.from(sitemap.matchAll(/<loc>([^<]+)<\/loc>/g),m=>m[1]),routes.map(r=>origin+r));
  assert.equal(read('/robots.txt'),'User-agent: *\nAllow: /\n\nSitemap: '+origin+'/sitemap.xml\n');
  const missing=read('/404.html');
  assert.doesNotMatch(missing,/rel="canonical"|<script/);
  assert.match(missing,/<h1>Wrong turn\.<\/h1>/);
});

test('the Worker sends HTTP and www to https://crosstown.sh and adds security headers',async()=>{
  const env={ASSETS:{fetch:async()=>new Response('page',{status:200,headers:{'content-type':'text/html'}})}};
  for(const from of ['http://crosstown.sh/docs/?q=1','https://www.crosstown.sh/docs/?q=1','http://www.crosstown.sh/docs/?q=1']){
    const res=await worker.fetch(new Request(from),env);
    assert.equal(res.status,301,from);
    assert.equal(res.headers.get('location'),'https://crosstown.sh/docs/?q=1',from);
  }
  const res=await worker.fetch(new Request('https://crosstown.sh/'),env);
  assert.equal(res.status,200);
  assert.equal(await res.text(),'page');
  assert.equal(res.headers.get('strict-transport-security'),'max-age=31536000; includeSubDomains');
  assert.equal(res.headers.get('x-content-type-options'),'nosniff');
  assert.equal(res.headers.get('content-type'),'text/html');
});

test('the Worker serves the install script as uncached plain text at /install and /install.sh',async()=>{
  const script=readFileSync(new URL('../install.sh',import.meta.url),'utf8');
  const asked=[];
  const env={ASSETS:{fetch:async request=>{
    asked.push(new URL(request.url).pathname+' '+request.method);
    return new Response(request.method==='HEAD'?null:script,{status:200,headers:{'content-type':'application/x-sh','cache-control':'public, max-age=14400'}});
  }}};
  for(const path of ['/install','/install.sh','/install?from=docs'])
    for(const method of ['GET','HEAD']){
      const res=await worker.fetch(new Request('https://crosstown.sh'+path,{method}),env);
      assert.equal(res.status,200,path);
      assert.equal(res.headers.get('content-type'),'text/plain; charset=utf-8',path);
      assert.equal(res.headers.get('cache-control'),'no-cache',path);
      assert.equal(res.headers.get('x-content-type-options'),'nosniff',path);
      assert.equal(res.headers.get('strict-transport-security'),'max-age=31536000; includeSubDomains',path);
      assert.equal(await res.text(),method==='HEAD'?'':script,path);
    }
  assert.deepEqual(new Set(asked),new Set(['/install.sh GET','/install.sh HEAD']));
  const insecure=await worker.fetch(new Request('http://crosstown.sh/install'),env);
  assert.equal(insecure.status,301);
  assert.equal(insecure.headers.get('location'),'https://crosstown.sh/install');
  // Nothing else is relabelled, and a missing script keeps its error page.
  const page=await worker.fetch(new Request('https://crosstown.sh/installer'),env);
  assert.equal(page.headers.get('cache-control'),'public, max-age=14400');
  const missing={ASSETS:{fetch:async()=>new Response('missing',{status:404,headers:{'content-type':'text/html'}})}};
  const res=await worker.fetch(new Request('https://crosstown.sh/install'),missing);
  assert.equal(res.status,404);
  assert.equal(res.headers.get('content-type'),'text/html');
  assert.equal(res.headers.get('cache-control'),null);
});

test('the published install script is the checked-in POSIX script with one consistent release key',()=>{
  const path=new URL('../install.sh',import.meta.url);
  const source=readFileSync(path,'utf8');
  assert.equal(read('/install.sh'),source);
  assert(source.startsWith('#!/bin/sh\n'));
  // A partial download must not run: the only top-level command is the last line.
  assert.equal(source.trimEnd().split('\n').at(-1),'main "$@"');
  execFileSync('sh',['-n',path.pathname]);
  for(const bashism of [/\[\[/,/^\s*local\s/m,/^\s*function\s/m,/(?:^|[\s=(])\$'/m,/<<</,/^\s*source\s/m,/&>/,/\$\{[^}]*\/\/[^}]*\}/,/\becho -[ne]/])
    assert.doesNotMatch(source,bashism);
  const repo=read('/index.html').match(/<a class="github-stars" href="([^"]+)"/)[1];
  assert(source.includes("base_default='"+repo+"/releases'"));
  const signer=readFileSync(new URL('../../scripts/release-key.py',import.meta.url),'utf8');
  for(const [pattern,value] of [[/^DOMAIN = b"([^"]+)\\0"$/m,"printf 'VALUE\\000'"],[/^NAMESPACE = "([^"]+)"$/m,"namespace='VALUE'"],[/^PRINCIPAL = "([^"]+)"$/m,"principal='VALUE'"]])
    assert(source.includes(value.replace('VALUE',signer.match(pattern)[1])),value);
  const pinned=name=>source.match(new RegExp('^'+name+"='([^']*)'$",'m'))[1];
  const [hex,ssh,pem]=['release_key','release_ssh_key','release_pem_key'].map(pinned);
  if(hex==='UNSET'){
    assert.deepEqual([ssh,pem],['UNSET','UNSET']);
    return;
  }
  assert.match(hex,/^[0-9a-f]{64}$/);
  const key=Buffer.from(hex,'hex');
  const field=bytes=>Buffer.concat([Buffer.from([0,0,0,bytes.length]),bytes]);
  assert.equal(ssh,'ssh-ed25519 '+Buffer.concat([field(Buffer.from('ssh-ed25519')),field(key)]).toString('base64'));
  assert.equal(pem,Buffer.concat([Buffer.from('302a300506032b6570032100','hex'),key]).toString('base64'));
  assert.equal(createPublicKey({key:Buffer.from(pem,'base64'),format:'der',type:'spki'}).asymmetricKeyType,'ed25519');
});
