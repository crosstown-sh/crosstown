// Render only the public service catalogue. Never read installed targets or run a client at build time.
import {readFileSync} from 'node:fs';

const routes={
  local:['Local','choose-slots-and-placement','Choose slots and placement'],
  container:['Docker','choose-a-route','Check Docker requirements'],
  ssh:['SSH','ssh-and-tailnet-devices','Choose an SSH destination'],
  github:['GitHub Actions','choose-a-runner','Choose a runner'],
  circleci:['CircleCI','choose-a-route','Check CI requirements'],
  external:['Machine protocol','review-limits-and-machine-settings','Review machine settings'],
  executor:['Job protocol','choose-adapter-offers','Choose adapter offers'],
};
// A card that names a built-in driver needs no adapter, so it has its own guide.
const drivers={
  boat:['Built-in API','rent-a-sandbox-with-a-built-in-driver','Rent a sandbox'],
  aws:['Built-in API','rent-a-sandbox-with-a-built-in-driver','Rent an instance'],
};
const services=JSON.parse(readFileSync(new URL('../src/onboard/catalog.json',import.meta.url),'utf8'));
function check({id,kind,driver}){
  if(!/^[a-z0-9][a-z0-9-]*$/.test(id) || !Object.hasOwn(routes,kind))throw Error('Unknown connection route for '+id);
  if(driver!==undefined && (kind!=='external' || !Object.hasOwn(drivers,driver)))throw Error('Unknown driver for '+id);
}

export function catalogue(escape){
  const categories=[...new Set(services.map(s=>s.category))];
  const cards=services.map(service=>{
    const {id,title,kind,category,summary,runner,cloud,guidance,driver}=service;
    check(service);
    const [route,section,label]=driver?drivers[driver]:routes[kind];
    const link=cloud?'cloud-hosts':section;
    const intro=cloud?'List running machines through your provider CLI or enter an SSH alias.':guidance;
    const words=title.split(/\s+/);
    const mark=(words.length>1?words[0][0]+words[1][0]:title.slice(0,2)).toUpperCase();
    return `<details class="service" id="service-${id}" data-category="${escape(category)}" name="services">
      <summary><span aria-hidden="true" class="monogram">${escape(mark)}</span><span><strong>${escape(title)}</strong><small>${escape(route)}</small></span></summary>
      <p>${escape(summary)}${intro?' '+escape(intro):''}</p>
      ${runner?'<p>Default runner · <code>'+escape(runner)+'</code></p>':''}
      <a href="#${link}">${cloud?'Find running hosts':label} →</a>
      <div class="sample"><div><span>Inspect setup fields</span><button class="copy" aria-label="Copy command for ${escape(title)}">Copy</button></div><pre><code>xt connections --search ${id} --json</code></pre></div>
    </details>`;
  });
  return `<section id="library" aria-labelledby="library-title">
    <h2 id="library-title">Browse connections</h2>
    <p>Choose a service to see its route and setup instructions. Connect it in the app. SSH uses an existing machine.</p>
    <div class="service-tools" hidden><label class="search"><input type="search" placeholder="Find a service or route" aria-label="Find a service or route"><output aria-live="polite"></output></label>
      <div role="group" aria-label="Filter by category"><button aria-pressed="true" data-group="">All</button>${categories.map(c=>'<button aria-pressed="false" data-group="'+escape(c)+'">'+escape(c)+'</button>').join('')}</div></div>
    <div class="services">${cards.join('')}</div>
    <button class="expand-list" hidden></button>
    <p class="no-services" hidden>No matching connections. <button>Clear filters</button></p>
  </section>`;
}

// The home page lists the same entries. A new category needs a group here, so the build stops
// instead of leaving a service out.
const groups=[
  ['machines','Your machines',['Local','Machines','Networks']],
  ['ci','CI runners',['CI']],
  ['clouds','Clouds',['Sandboxes','Cloud hosts']],
  ['adapters','Any other provider',['Adapters']],
];
// Describe each entry by how it connects, never by its vendor. The first match wins.
const reach=[
  ['On this computer',s=>s.kind==='local' || s.kind==='container'],
  ['Rented for each job · nothing to install',s=>s.kind==='external' && s.driver],
  ['Sent to the provider · nothing to install',s=>s.kind==='executor' && s.driver],
  ['Existing machines over SSH',s=>s.kind==='ssh'],
  ['Through GitHub Actions',s=>s.kind==='github'],
  ['Through CircleCI',s=>s.kind==='circleci'],
  ['Needs an adapter you install',s=>s.kind==='external' || s.kind==='executor'],
];
const link=id=>'/docs/connections/#service-'+id;

export function worksWith(escape,entries=services){
  entries.forEach(check);
  const byId=new Map(entries.map(s=>[s.id,s]));
  const boat=byId.get('boat'),boatCi=byId.get('boat-ci');
  // The featured line says boat needs no adapter and boat CI uses GitHub Actions. Stop if either stops being true.
  if(boat && !(boat.kind==='external' && boat.driver==='boat'))throw Error('The boat line needs the built-in boat connector');
  if(boatCi && boatCi.kind!=='github')throw Error('The boat CI line needs a GitHub Actions route');
  const featured=new Set(boat?['boat','boat-ci']:[]);
  const placed=new Set();
  const columns=groups.map(([key,title,categories])=>{
    const members=entries.filter(s=>categories.includes(s.category));
    if(!members.length)return '';
    const rows=reach.map(([label,matches])=>{
      const items=members.filter(s=>!placed.has(s.id) && matches(s));
      items.forEach(s=>placed.add(s.id));
      return items.length?`<p class="reach">${escape(label)}</p><ul class="chips">${items.map(({id,title})=>
        `<li><a href="${link(id)}"${featured.has(id)?' class="featured"':''}>${escape(title)}</a></li>`).join('')}</ul>`:'';
    });
    const name=key==='clouds' && members.some(s=>s.category==='Sandboxes')?'Clouds and sandboxes':title;
    return `<div class="works-group"><h3 id="works-${key}">${escape(name)} <span>${members.length}</span></h3>${rows.join('')}</div>`;
  });
  const missing=entries.filter(s=>!placed.has(s.id));
  if(missing.length)throw Error('Add a Works with group for '+[...new Set(missing.map(s=>s.category))].join(', '));
  const callout=boat?`<div class="works-featured">
      <div class="eyebrow"><i class="dot"></i>Built in</div>
      <h3 id="works-boat">Your machine first, then ${escape(boat.title)}.</h3>
      <p>Crosstown prefers your own machines. If you give ${escape(boat.title)} automatic placement, the next job can go to a sandbox when they are busy. Each sandbox is rented for one job with your own ${escape(boat.title)} API key, and you don’t need to install an adapter.${boatCi?' '+escape(boatCi.title)+' runners work through GitHub Actions.':''}</p>
      <div class="works-links"><a href="${link('boat')}">Set up ${escape(boat.title)} →</a>${boatCi?`<a href="${link('boat-ci')}">Set up ${escape(boatCi.title)} →</a>`:''}</div>
    </div>`:'';
  return `<section id="works-with" class="wrap works" aria-labelledby="works-title">
  <div class="works-head${boat?'':' plain'}"><div class="section-heading">
    <div class="eyebrow">Works with</div>
    <h2 id="works-title">Start with your machine.<br>Add what you already use.</h2>
    <p>Crosstown sends builds and tests to this computer, your other machines, your CI runners and the clouds below. Choose one to see what it needs.</p>
  </div>${callout}</div>
  <div class="works-groups">${columns.join('')}</div>
  <a class="works-all" href="/docs/connections/#library">See all ${entries.length} connections →</a>
</section>`;
}
