'use strict';
const $ = id => document.getElementById(id);
// The key arrives in the link fragment, which leaves the address bar at once.
// This tab keeps a copy in sessionStorage so that a reload keeps the session.
// Each console run has its own port and key, so an old copy opens nothing.
const [linkKey, initialRun] = location.hash.slice(1).split('/');
function storedKey(value) {
  try {
    if (value === undefined) return sessionStorage.getItem('crosstown-key');
    if (value) sessionStorage.setItem('crosstown-key', value);
    else sessionStorage.removeItem('crosstown-key');
  } catch { /* Storage disabled: a reload needs the link again. */ }
  return null;
}
let token = /^[0-9a-f]{64}$/.test(linkKey) ? linkKey : storedKey();
if (token === linkKey) storedKey(token);
let focusRun = /^(?:[0-9]{6}-[0-9]{6}-[0-9a-f]{8}|demo-[0-9]+)$/.test(initialRun) ? initialRun : null;
history.replaceState(null, '', '/');
// A link pasted into this tab changes only the fragment. Start again with it.
addEventListener('hashchange', () => {
  if (/^#[0-9a-f]{64}(?:\/|$)/.test(location.hash)) location.reload();
});
let openedLoginQueue = false;
let latest, selected, filter = 'all';
const request = (path, method = 'GET', extra = {}, body, signal) => fetch(path, {
  method, body, signal,
  headers: {Authorization: 'Bearer ' + token, ...extra}, credentials: 'omit', redirect: 'error'
});
function node(tag, text, cls) {
  const el = document.createElement(tag);
  if (text != null) el.textContent = text;
  if (cls) el.className = cls;
  return el;
}
// Each console has only the powers it started with. An action it lacks stays
// in place, disabled, with one line naming the menu item or flag that has it.
const access = {
  onboard:['Connections…','--connections'], connections:['Connections…','--connections'],
  shims:['Workspace setup and shims…','--onboard'], probes:['Check targets…','--probes'],
  billing:['Refresh billing…','--billing'], login_queue:['Local queue at login…','--login-queue'],
  approvals:[null,'--approvals'], controls:[null,'--controls'], submit:[null,'--submit'], pairing:[null,'--pairing']
};
function howTo(power, goal) {
  const [item, flag] = access[power];
  if (latest?.demo) return 'To ' + goal + ' in your own workspace, run xt ui ' + flag + '.';
  return 'To ' + goal + ', ' + (item ? 'choose ' + item + ' in the Crosstown menu or ' : '') + 'run xt ui ' + flag + '.';
}
// Enable a button when allowed. Otherwise disable it and show its hint line.
function gate(button, allowed, hint, power, goal) {
  button.disabled = !allowed;
  button.title = allowed ? '' : howTo(power, goal);
  if (hint) {
    hint.hidden = allowed;
    hint.textContent = allowed ? '' : howTo(power, goal);
  }
}
function ownerReview(box,t) {
  if (t.hours) box.append(node('div','Hours · ' + t.hours + ' UTC','sub'));
  if (t.idle_for) box.append(node('div','Idle time · ' + t.idle_for,'sub'));
  if (t.on_battery === false || t.power === 'mains-only') box.append(node('div','Mains power only','sub'));
}
function adapterReview(box,limits) {
  if (!limits) return;
  const {max_job_minutes,minute_rate,minimum_minutes,maximum_reservation,included_minutes,machine} = limits;
  const summary = node('div',null,'adapter-review');
  summary.append(node('strong','Maximum reservation · ' + maximum_reservation + ' included minutes'),
    node('div',max_job_minutes + ' min limit · ' + minimum_minutes + ' min minimum · rate ×' + minute_rate),
    node('div','Pool allowance · ' + (included_minutes ?? 0) + ' included minutes. Existing usage still counts.'));
  if (machine) {
    summary.append(node('div',machine.pinned_ssh ? 'Trust SSH keys and port from the authenticated provider. Local SSH configuration is ignored.' :
      'Verify SSH using your known hosts or host CA.'));
    summary.append(node('div',machine.watchdog ? 'Watchdog required · ' + machine.lease_ttl + ' timeout · uptime up to ' +
      (machine.uptime_max || 'the reserved lifetime') : 'Image watchdog off.'));
    summary.append(node('div','The provider must enforce absolute expiry even if the machine never boots.'));
    if (machine.warm) summary.append(node('div','Warm pool · ' + machine.warm + ' slot · ' +
      (machine.warm_hours || 'all day') + ' UTC. Start separately with xt warm. Idle time uses minutes.','warn'));
  }
  box.append(summary);
}
function offerCapacity(check) {
  if (!check.offer_available?.length) return '';
  return 'Capacity at check time · ' + check.offer_available.map((v,i) =>
    'Offer ' + (i+1) + ' ' + (v === true ? 'available' : v === false ? 'full' : 'unreported')).join(' · ');
}
function pair(main, sub, cls) {
  const el = node('span', null, 'clip');
  el.append(node('span', main, 'clip ' + (cls || '')), node('span', sub, 'clip sub'));
  el.title = main + ' · ' + sub;
  return el;
}
function duration(seconds) {
  const s = Math.max(0, Math.floor(seconds));
  return s < 60 ? s + 's' : s < 3600 ? Math.floor(s/60) + 'm ' + s%60 + 's' :
    Math.floor(s/3600) + 'h ' + Math.floor(s/60)%60 + 'm';
}
function count(n, singular) {
  return n + ' ' + singular + (n === 1 ? '' : 's');
}
function status(r) {
  if (r.orphaned) return ['Orphaned', 'failed'];
  if (r.state === 'done') return r.exit === 0 ? ['Passed', ''] : ['Exit ' + r.exit, 'failed'];
  if (r.state === 'preempted') return ['Preempted', 'wait'];
  if (r.review) return ['Needs approval', 'wait'];
  if (r.state === 'queued') return ['Queued', 'wait'];
  if (r.state === 'running') {
    if (r.joined_to) return ['Reusing', 'joined'];
    if (r.pressure?.paused) return ['Paused', 'wait'];
    return ['Running', 'running'];
  }
  return [r.state[0].toUpperCase() + r.state.slice(1), 'failed'];
}
const caller = $('by-caller');
function callerId(run) {
  return run.principal?.key || (run.agent ? 'unsigned' : 'other');
}
function callerName(run) {
  return run.principal ? run.principal.name + ' · ' + run.principal.key.slice(0,8) :
    run.agent ? 'Unidentified agent' : 'Other callers';
}
function callerFilters(runs) {
  const names = new Map(runs.map(r => [callerId(r),callerName(r)]));
  const items = [['','All callers'], ...Array.from(names).sort((a,b) => a[1].localeCompare(b[1]))];
  caller.hidden = !runs.some(r => r.principal || r.agent);
  // Keep the native menu open across clock ticks and preserve the grant
  // selection even when names repeat or a fresh snapshot changes the order.
  if (caller.length !== items.length || items.some(([id,name],i) =>
    caller.options[i].value !== id || caller.options[i].text !== name)) {
    const selectedKey = caller.value;
    caller.replaceChildren(...items.map(([id,name]) => new Option(name,id)));
    caller.value = names.has(selectedKey) ? selectedKey : '';
  }
}
caller.onchange = () => renderRows();
let machineFilter;
function filterBy(name) {
  machineFilter = name;
  $('mobile-target').value = name || '';
  $('clear-target').hidden = !name;
  $('clear-target').textContent = name ? name + '  ×' : '';
  for (const button of $('by-target').children) button.setAttribute('aria-pressed', String(button.dataset.machine === name));
  renderRows();
}
$('clear-target').onclick = () => filterBy(null);
$('mobile-target').onchange = event => filterBy(event.target.value || null);
function unknownSlots(t) {
  return !!t.probe_failure || (t.capabilities.delivery === 'worker' && t.capabilities.trust === 'own' && !t.reading) ||
    ((t.worker_vm_image || t.vm_image) && t.reading?.image_cached !== true) ||
    (t.capabilities.features.includes('worker_queue') && !t.reading?.worker_queue) || (!!t.wake && !t.reading);
}
function machineFilters(targets) {
  const mobile = $('mobile-target');
  mobile.hidden = !targets.length;
  if (mobile.options.length !== targets.length + 1 || targets.some((t,i) => mobile.options[i+1].value !== t.name)) {
    mobile.replaceChildren(new Option('All targets',''), ...targets.map(t => new Option(t.name,t.name)));
    mobile.value = machineFilter || '';
  }
  const menu = $('by-target');
  const existing = new Map(Array.from(menu.children, el => [el.dataset.machine, el]));
  for (const target of targets) {
    let button = existing.get(target.name);
    existing.delete(target.name);
    if (!button) {
      button = node('button');
      button.dataset.machine = target.name;
      button.append(node('span',target.name,'clip'), node('small'));
      button.onclick = () => filterBy(machineFilter === target.name ? null : target.name);
      menu.append(button);
    }
    const free = target.free_slots.length;
    const state = target.hold != null ? 'Held' : target.reading?.worker_queue?.draining ? 'Draining' : target.owner_wait ? 'Waiting' : target.probe_failure ? 'Check' : '';
    button.lastChild.textContent = state || (unknownSlots(target) ? '—' : free + '/' + target.slots);
    button.title = target.name + ' · ' + (state || (unknownSlots(target) ? 'Worker availability unknown' : free + ' free slots'));
    button.className = 'station' + (state ? ' held' : !free ? ' busy' : '');
    button.setAttribute('aria-pressed', String(machineFilter === target.name));
  }
  for (const old of existing.values()) old.remove();
  if (existing.has(machineFilter)) filterBy(null);
  $('target-nav').hidden = !targets.length;
}
function renderRows() {
  if (!latest) return;
  const term = $('find').value.trim().toLowerCase();
  caller.classList.toggle('active', !!caller.value);
  const matches = latest.runs.filter(r => (!caller.value || callerId(r) === caller.value) && (!machineFilter || machineFilter === r.target) &&
    [r.command, r.id, r.target, r.workspace, r.summary, r.joined_to, r.retry_of, r.lease, r.principal?.name, r.principal?.key].join(' ').toLowerCase().includes(term));
  const includes = (r, key) => {
    if (key === 'failed') return r.failed;
    if (key === 'finished') return !!r.ended;
    return key === 'all' || key === r.state;
  };
  for (const button of $('tabs').children) {
    const key = button.dataset.filter;
    button.querySelector('small').textContent = matches.filter(r => includes(r,key)).length;
    button.setAttribute('aria-pressed', String(key === filter));
    if (key === filter) $('crumb').textContent = button.querySelector('span').textContent;
  }
  const rows = matches.filter(r => includes(r,filter));
  $('visible-count').textContent = rows.length;
  // Keep buttons stable while the clock ticks so keyboard focus survives updates.
  const list = $('rows');
  const previous = new Map(Array.from(list.children, child => [child.dataset.run, child]));
  rows.forEach((r, i) => {
    const button = previous.get(r.id) || node('button', null, 'row');
    previous.delete(r.id);
    button.dataset.run = r.id;
    const [label, cls] = status(r);
    const target = r.shard?.index === 0 ? r.shard.total + ' shards' : r.target ? r.target + (r.slot ? ' / ' + r.slot : '') : 'Waiting';
    button.replaceChildren(pair(r.command, r.workspace + (r.retry_of ? ' · Retry of ' + r.retry_of : '') + (r.shard?.index ? ' · shard ' + r.shard.index + '/' + r.shard.total : '') + (r.principal ? ' · ' + r.principal.name : r.agent ? ' · agent' : ''), 'code'),
      node('span', label, 'badge ' + cls), pair(target, r.summary || r.id),
      node('span', duration((r.ended || latest.at) - (r.started || r.created)), 'elapsed'));
    if (list.children[i] !== button) list.insertBefore(button, list.children[i] || null);
  });
  for (const old of previous.values()) old.remove();
  updateWatch(rows);
  updateLogScope(rows, JSON.stringify([term,caller.value,machineFilter,filter]));
  if (!rows.length) list.append(node('div', latest.runs.length ? 'No matching runs' : 'No runs yet', 'empty'));
  $('count').textContent = rows.length + (rows.length === 1 ? ' run' : ' runs') + ' · Includes up to 100 finished runs';
}
function disclosure(t, section, label) {
  const list = node('details', null, 'machine-info ' + section);
  const title = node('summary', label);
  title.dataset.target = t.name;
  title.dataset.section = section;
  title.setAttribute('aria-label', label + ' for ' + t.name);
  list.append(title);
  return list;
}
function trafficSize(bytes) {
  let amount = bytes, unit = 0;
  const units = ['B','KiB','MiB','GiB','TiB','PiB'];
  while (amount >= 1024 && unit < units.length - 1) {
    amount /= 1024;
    unit++;
  }
  return Number(amount.toFixed(1)).toLocaleString() + ' ' + units[unit];
}
function trafficDetails(block, traffic) {
  for (const [title,row] of [['Direct',traffic.direct],['Relay',traffic.relay]]) {
    if (!(row.connections || row.sent_bytes || row.received_bytes || row.launch_channels)) continue;
    const bytes = node('span',trafficSize(row.sent_bytes) + ' sent · ' + trafficSize(row.received_bytes) + ' received','sub');
    bytes.title = row.sent_bytes + ' bytes sent · ' + row.received_bytes + ' bytes received';
    block.append(node('div',title + ' · ' + count(row.connections,'connection') + ' · ' + count(row.launch_channels,'launch channel'),'sub'),bytes);
  }
}
function trafficList(t) {
  const {month,direct,relay} = t.traffic;
  const relayed = relay.sent_bytes + relay.received_bytes;
  const total = relayed + direct.sent_bytes + direct.received_bytes;
  const label = !relayed ? 'Direct only' : relayed === total ? 'Relay only' : trafficSize(relayed) + ' via relay';
  const list = disclosure(t,'traffic','Traffic · ' + label);
  list.append(node('div', month + ' UTC · Encrypted traffic on this client','sub'));
  trafficDetails(list,t.traffic);
  return list;
}
function capabilityList(t) {
  const list = disclosure(t, 'capabilities', 'Capabilities · ' + (t.provider || t.kind));
  const table = node('dl');
  function group(source, values) {
    if (!values?.length) return;
    const row = node('dd');
    for (const value of values) row.append(node('code', value));
    table.append(node('dt', source), row);
  }
  group('Provider tags', t.provider_tags);
  group('Target tags', t.target_tags);
  const declared = new Set([...(t.provider_tags || []), ...(t.target_tags || [])]);
  group(t.target_tags ? 'Platform' : 'Other tags', t.tags?.filter(tag => !declared.has(tag)));
  const age = t.software && latest.at - t.software.received;
  group(age == null ? 'Measured' : 'Measured · ' + duration(age) + ' ago', t.observed_tags);
  const { trust, runtime, features } = t.capabilities;
  if (features.includes('signed_worker') && latest.roster.status === 'trusted' && t.worker_device) {
    group('Worker public key', [t.worker_device]);
  }
  group('Features', [trust && 'trust:' + trust, runtime && 'runtime:' + runtime,
    ...features.map(f => 'cap:' + f)].filter(Boolean));
  list.append(table);
  if (age > 30) list.append(node('div', 'Placement rechecks measured versions before use.', 'sub'));
  return list;
}
function softwareList(t) {
  const observed = t.software;
  const inv = observed.inventory;
  const label = inv.requested?.length ? 'Checked tools' : 'Software';
  const list = disclosure(t, 'software', label + ' · ' + duration(latest.at - observed.received) + ' ago');
  if (inv.os_version) list.append(node('div', [t.os, inv.os_version].filter(Boolean).join(' '), 'sub'));
  for (const [name, version] of Object.entries(inv.tools)) {
    const row = node('div', null, 'split');
    row.append(node('span', name), node('span', version, 'code'));
    list.append(row);
  }
  for (const offer of inv.available || []) {
    list.append(node('div', 'Available on demand · ' + offer.tool + ' ' + offer.version, 'sub'));
  }
  for (const name of inv.unverified || []) list.append(node('div', name + ' · Version check failed', 'sub'));
  for (const name of inv.requested || []) {
    if (name === 'simulators' && inv.simulator_runtimes.length) continue;
    if (!Object.hasOwn(inv.tools, name) && !inv.unverified?.includes(name)) {
      list.append(node('div', name + ' · No version detected', 'sub'));
    }
  }
  if (inv.xcode_versions.length) list.append(node('div', 'Installed Xcode · ' + inv.xcode_versions.join(', '), 'sub'));
  for (const sim of inv.simulator_runtimes) list.append(node('div', sim, 'sub'));
  for (const g of inv.gpus) list.append(node('div', [g.model,g.driver,g.driver_version].filter(Boolean).join(' · '), 'sub'));
  if (latest.at - observed.received > 30) list.append(node('div', 'Placement will check again before using these versions.', 'sub'));
  return list;
}
function vmImage(item, image) {
  item.append(node('div','Offline VM · ' + image.engine,'sub'),
    node('div',image.cpus + ' vCPUs · ' + trafficSize(image.memory_mib * 1048576) +
      ' memory · ' + trafficSize(image.disk_bytes) + ' disposable disk','sub'),
    node('div','Image · ' + image.id,'sub code'));
}
function targetCard(t) {
  const item = node('div', null, 'item');
  const top = node('div', null, 'split');
  const free = t.free_slots.length;
  const held = t.hold != null;
  const unknown = unknownSlots(t);
  const draining = t.reading?.worker_queue?.draining;
  top.append(node('b', t.name), node('span', held ? 'Held' : draining ? 'Draining' : t.owner_wait ? 'Waiting' : unknown ? 'Availability unknown' : free + ' of ' + t.slots + ' free'));
  const slots = node('div', null, 'slots');
  const visibleSlots = Math.min(64, t.slots);
  const queue = t.reading?.worker_queue;
  for (let i=1; i<=visibleSlots; i++) {
    const closed = (draining || t.owner_wait) && !t.reading?.slots?.some(s => s.slot === i && s.busy);
    const style = unknown ? 'unknown' : queue?.offered.includes(i) ? 'offered' : closed ? 'closed' : t.free_slots.includes(i) ? '' : 'busy';
    slots.append(node('i', null, style));
  }
  const reading = t.reading;
  const mem = reading?.free_memory_bytes;
  item.append(top, node('span', [t.kind, t.os, t.arch].filter(Boolean).join(' · '), 'sub'), slots,
    node('span', mem == null ? 'No recent memory reading' : (mem/1073741824).toFixed(1) + ' GiB free · ' + reading.cpus + ' CPUs', 'sub'));
  if (t.probe_failure) {
    const failure = t.probe_failure;
    const helper = failure.reason === 'helper_unavailable';
    const issue = helper ? 'xtd unavailable' : failure.reason === 'unreachable' ? 'Worker unreachable' : 'Worker check failed';
    item.append(node('span', issue + ' · ' + duration(latest.at - failure.received) + ' ago', 'sub check-failure'));
    if (helper) item.append(node('span', 'Check worker builds with xt doctor --ssh', 'sub'));
    if (!t.probe) item.append(node('span', 'Retry with xt targets --probe ' + t.name, 'sub'));
  }
  if (t.project_repository) {
    item.append(node('span', 'Project · ' + t.project_repository, 'sub'));
  }
  if (queue?.yield_seconds) item.append(node('span', 'Lent VM · owner can reclaim it after ' + queue.yield_seconds + 's of activity', 'sub'));
  if (t.owner_wait) item.append(node('span', t.owner_wait, 'sub'));
  if (draining) item.append(node('span', 'Finishing registered work. New tickets are closed.', 'sub'));
  if (queue) item.append(node('span', 'Shared queue · ' + queue.waiting + ' waiting · ' + queue.offered.length + ' being handed over', 'sub'));
  if (t.capabilities.features.includes('signed_worker')) {
    const roster = latest.roster;
    const known = roster.status === 'trusted' && t.worker_device;
    const listed = known && roster.devices.includes(t.worker_device);
    const note = listed ? 'Worker is on this computer’s signed list (revision ' + roster.revision + ')' :
      known ? 'Worker key isn’t on this computer’s signed list' : 'Can’t read this computer’s signed list';
    item.append(node('span', 'Signed launches · ' + note, 'sub signing' + (listed ? '' : ' attention')));
    if (listed && queue?.roster_revision) {
      const mismatch = queue.roster_revision !== roster.revision;
      const label = 'Worker had list revision ' + queue.roster_revision + ' at its last check';
      item.append(node('span', label + (mismatch ? ' · Check again' : ''), 'sub sync' + (mismatch ? ' attention' : '')));
    }
  }
  if (held && t.hold) item.append(node('span', t.hold, 'sub'));
  if (t.wake) {
    const via = t.wake.relay ? 'a worker relay' : 'this computer';
    item.append(node('span', 'Wake on LAN via ' + via + ' · Wait up to ' + duration(t.wake.wait_seconds), 'sub'));
  }
  if (!t.probe_failure && t.startup && t.startup.source !== 'in place') {
    const source = t.startup.samples ? 'median of ' + count(t.startup.samples, 'run') : t.startup.source;
    item.append(node('span', 'Estimated start in ' + duration(t.startup.seconds) + ' · ' + source, 'sub'));
  }
  if (t.vm_image) vmImage(item,t.vm_image);
  else if (t.worker_vm_image) item.append(node('span','Offline worker VM requested · ' + t.worker_vm_image,'sub code'));
  if (t.container_image) {
    item.append(node('span', 'Image · ' + t.container_image, 'sub code'));
    if (t.image_manifest) {
      const cache = t.reading?.image_cached;
      const status = cache === true ? 'Image cached' : cache === false ? 'Download needed' : 'Cache unchecked';
      item.append(node('span', status + ' · Approved manifest ' + t.image_manifest, 'sub code'));
    }
    if (!Array.isArray(t.egress)) item.append(node('span','Network · engine bridge','sub'));
  }
  if (t.provider_secrets) {
    item.append(node('span', 'Provider secrets · ' + (t.provider_secrets.allowed.join(', ') || 'none'), 'sub'));
    if (t.provider_secrets.defaults.length) item.append(node('span', 'Every run · ' + t.provider_secrets.defaults.join(', '), 'sub'));
  }
  if (queue?.minimum_runtime && queue.minimum_runtime === t.minimum_runtime) {
    item.append(node('span', 'Client and worker minimum · ' + t.minimum_runtime, 'sub'));
  } else {
    if (t.minimum_runtime) item.append(node('span', (queue?.minimum_runtime ? 'Client minimum runtime · ' : 'Minimum runtime · ') + t.minimum_runtime, 'sub'));
    if (queue?.minimum_runtime) item.append(node('span', 'Worker minimum runtime · ' + queue.minimum_runtime, 'sub'));
  }
  if (Array.isArray(t.egress)) item.append(node('span', 'Outbound hosts · ' + (t.egress.join(', ') || 'none'), 'sub'));
  if (t.warm_pool) {
    const pool = t.warm_pool;
    item.append(node('span', 'Warm pool · ' + pool.ready.length + ' of ' + pool.configured + ' ready · ' + pool.active + ' active · ' + (pool.hours_utc || 'all day') + ' UTC','sub'));
  }
  if (t.included_only) item.append(node('span', 'Included minutes only', 'sub'));
  if (t.minimum_minutes) item.append(node('span', 'Minimum billable time · ' + duration(t.minimum_minutes*60), 'sub'));
  if (t.traffic) item.append(trafficList(t));
  item.append(capabilityList(t));
  if (t.software) item.append(softwareList(t));
  else if (!t.probe_failure && !t.probe && t.capabilities.features.includes('software')) item.append(node('span', 'Inspect with xt targets --probe ' + t.name, 'sub'));
  window.connectionDetails?.(item,t);
  if (t.login) providerLogin(item,t);
  const actions = node('div', null, 'target-actions');
  const add = (label, aria, section, allowed, power, goal, run) => {
    const btn = node('button', label, 'control');
    btn.type = 'button';
    btn.dataset.target = t.name;
    btn.dataset.section = section;
    btn.setAttribute('aria-label', aria);
    if (allowed) btn.onclick = run;
    else {
      lacking.add(power + '|' + goal);
      gate(btn, false, null, power, goal);
      btn.setAttribute('aria-describedby', 'target-unlock');
    }
    actions.append(btn);
    return btn;
  };
  const checkable = t.capabilities.trust === 'own';
  if (latest.probes ? t.probe : checkable) {
    add('Check target', 'Check target ' + t.name, 'probe', latest.probes, 'probes', 'check targets', () => confirmAction('probe', t));
  }
  if (latest.controls ? t.hold_revision : true) {
    add(held ? 'Resume target' : 'Hold target', (held ? 'Resume ' : 'Hold ') + t.name, 'hold', latest.controls, 'controls',
      'hold or resume targets', () => confirmAction(held ? 'unhold' : 'hold', t));
  }
  window.connectionActions?.(t, add);
  if (actions.children.length) item.append(actions);
  return item;
}
// Powers missing from this console, gathered while drawing target cards.
const lacking = new Set();
let displayedRoster;
function renderRoster(roster) {
  const current = JSON.stringify(roster);
  if (displayedRoster === current) return;
  displayedRoster = current;
  const box = $('roster');
  $('roster-revision').textContent = roster.revision ? 'Revision ' + roster.revision : '';
  if (roster.status === 'local') {
    box.replaceChildren(node('b', 'Local only'), node('div', latest.pairing ? 'Join an existing roster or create one on this computer.' : 'Pair a device with xt pair.', 'sub'));
    return;
  }
  if (roster.status === 'invalid') {
    box.replaceChildren(node('b', 'Cannot verify device trust'), node('div', 'Spending limits unavailable. Check xt device status.', 'sub'));
    return;
  }
  const revoked = roster.status === 'revoked';
  box.replaceChildren(node('b', revoked ? 'This device was revoked' : 'This device is trusted'),
    node('div', count(roster.devices.length, 'trusted device') + ' on the signed list', 'sub'));
  const list = node('details', null, 'software');
  list.append(node('summary', 'Public keys'));
  function showKey(label, key) {
    list.append(node('div', label, 'sub'), node('code', key));
  }
  showKey('Admin', roster.admin);
  showKey(revoked ? 'This device (revoked)' : 'This device', roster.device);
  for (const key of roster.devices) {
    if (key !== roster.device) showKey('Paired device', key);
  }
  box.append(list);
}
function paint(snapshot) {
  latest = snapshot;
  window.connectionsUpdated?.(snapshot);
  if (control?.attempt) showLoginResult(snapshot.targets.find(t => t.name === control.id)?.login);
  renderRoster(snapshot.roster);
  if ($('composer').open && chosenAction === 'session' && shareReview !== sharingOptions().revision) {
    const selected = !!$('share-device').value || !$('share-changed').hidden;
    configureSharing();
    if (selected) {
      $('share-changed').hidden = false;
      $('dispatch').disabled = true;
    }
  }
  const pairable = ['local','trusted'].includes(snapshot.roster.status);
  $('pair-actions').hidden = !latest.pairing || !pairable;
  $('pair-unlock').hidden = latest.pairing || !pairable;
  $('pair-unlock').textContent = howTo('pairing', 'pair or check devices');
  $('pair-init').hidden = $('pair-join').hidden = snapshot.roster.status !== 'local';
  $('pair-approve').hidden = snapshot.roster.status !== 'trusted';
  $('peer-check').hidden = snapshot.roster.status !== 'trusted' || snapshot.roster.devices.length < 2;
  const {targets, runs} = latest;
  if (focusRun) {
    const id = focusRun;
    focusRun = null;
    if (runs.some(run => run.id === id)) openRun(id);
  }
  $('new-work').hidden = !targets.length;
  gate($('new-work'), latest.submit, null, 'submit', 'run commands from here');
  // The header has room for the flag only. The button's title has the sentence.
  $('new-work-unlock').hidden = latest.submit || !targets.length;
  $('new-work-unlock').textContent = 'Needs xt ui --submit';
  gate($('add-target'), latest.onboard, $('add-unlock'), 'onboard', 'add targets');
  gate($('first-add'), latest.onboard, $('first-unlock'), 'onboard', 'add targets');
  gate($('review-shims'), latest.onboard, $('shim-unlock'), 'shims', 'set up shims');
  $('choose-overflow').hidden = !latest.onboard || !targets.some(t => t.overflow);
  $('login-queue').hidden = !latest.login_queue && !targets.some(t => t.kind === 'local');
  gate($('review-queue'), latest.login_queue, $('queue-unlock'), 'login_queue', 'start the queue at login');
  if (latest.login_queue && !openedLoginQueue && !document.querySelector('dialog[open]')) {
    openedLoginQueue = true;
    openLoginQueue();
  }
  $('first').hidden = !!targets.length;
  $('workspace').classList.toggle('first-run', !targets.length && !runs.length);
  $('fleet-note').textContent = targets.length ? count(targets.reduce((n, t) => n + (t.hold == null ? t.free_slots.length : 0), 0), 'free slot') :
    'No targets yet';
  $('location-label').textContent = latest.demo ? 'Demo workspace' : 'Local workspace';
  $('target-count').textContent = targets.length;
  callerFilters(runs);
  machineFilters(targets);
  const modes = [latest.onboard && 'Add targets', latest.connections && 'Edit and test connections', latest.billing && 'Refresh billing',
    latest.login_queue && 'Queue at login', latest.pairing && 'Pair devices', latest.submit && 'Run commands', latest.probes && 'Check targets',
    latest.controls && 'Hold and cancel', latest.approvals && 'Approve spending'].filter(Boolean);
  $('mode').textContent = latest.demo ? 'Demo · view only' : modes.join(' · ') || 'View only';
  const reviews = runs.filter(r => r.review);
  $('review-notice').hidden = !reviews.length;
  $('review-next').textContent = count(reviews.length, 'spending request') + ' waiting for approval →';
  $('review-next').onclick = () => { if (reviews.length) openRun(reviews[0].id); };
  renderCompute(latest.spending);
  $('budget').hidden = !latest.spending || !targets.length;
  if (!latest.spending) {
    chosenMonth = spending = null;
    $('totals').replaceChildren();
  }
  if (latest.spending && !chosenMonth) renderSpending(latest.spending);
  $('connection').textContent = 'Live';
  $('connection').className = 'live';
  $('clock').textContent = 'Updated ' + new Date(latest.at*1000).toLocaleTimeString();
  const reusing = runs.filter(r => r.joined_to && !r.ended && !r.orphaned).length;
  const metrics = [
    ['Running', runs.filter(r => r.state === 'running' && !r.joined_to && !r.orphaned).length],
    ['Queued', runs.filter(r => r.state === 'queued' && !r.orphaned).length],
    ...(reusing ? [['Reusing a run', reusing]] : []),
    ['Free slots', targets.reduce((n, t) => n + (t.hold == null ? t.free_slots.length : 0), 0)]
  ];
  $('metrics').replaceChildren(...metrics.map(([label,value]) => {
    const block = node('div', label, 'metric');
    block.append(node('b', value));
    return block;
  }));
  const machines = $('machines');
  const focused = machines.contains(document.activeElement) && document.activeElement.dataset;
  const key = el => el.dataset.section + '/' + el.dataset.target;
  const expanded = new Set(Array.from(machines.querySelectorAll('details[open] > summary'), key));
  lacking.clear();
  machines.replaceChildren(...targets.map(targetCard));
  const unlock = $('target-unlock');
  unlock.hidden = !lacking.size;
  unlock.replaceChildren(...Array.from(lacking, entry => node('span', howTo(...entry.split('|')), 'sub')));
  for (const el of machines.querySelectorAll('summary,button')) {
    if (el.dataset.section && expanded.has(key(el))) el.parentElement.open = true;
    if (focused && el.dataset.target === focused.target && el.dataset.section === focused.section) {
      el.focus({preventScroll:true});
    }
  }
  const leases = latest.leases || [];
  if (typeof expireTerminalView==='function') expireTerminalView(leases);
  $('reservations').hidden = !leases.length;
  $('lease-count').textContent = leases.length;
  $('leases').replaceChildren(...leases.map(l => {
    const el = node('div', null, 'item');
    const remaining = l.deadline - latest.at;
    const label = (l.session ? 'Session · ' + l.session : l.workspace) + (l.no_source ? ' · No source' : '');
    const time = remaining > 0 && ['ready', 'busy'].includes(l.state) ? ' · ' + duration(remaining) + ' left' : '';
    el.append(pair(label, l.target + ' / ' + l.slot + ' · ' + l.state + time),
      node('span', l.id, 'clip sub code'));
    if (l.holder === 'watch') el.append(node('div', 'Reserved for xt watch', 'sub'));
    if (l.holder === 'foreground') el.append(node('div', 'Ends when the foreground client disconnects', 'sub'));
    if (l.principal) el.append(node('div', 'Agent · ' + l.principal.name, 'sub'));
    if (l.state === 'busy' && l.ports?.length) {
      el.append(node('div', l.ports.map(p => '127.0.0.1:' + p.local + ' → ' + p.remote).join(', '), 'code'));
    }
    if (l.session && l.state === 'busy') {
      el.append(node('div', 'xt attach ' + l.session, 'code'));
      if (l.invited) {
        el.append(node('div',count(l.invited,'invited device') + ' · Attach from another machine', 'sub'),
          node('div','xt attach -t ' + l.target + ' ' + l.id,'code'));
      }
    }
    if (latest.submit && !l.principal && ['ready','busy'].includes(l.state)) {
      if (l.state === 'busy' && l.session) el.append(actionButton('Attach', () => attachTerminal(l)));
      if (l.state === 'ready' && !l.session && l.holder !== 'watch') el.append(actionButton('Run here', () => compose('exec', l)));
      el.append(actionButton(l.session ? 'End session' : 'Release slot', () => compose('release', l)));
    } else if (!l.principal && ['ready','busy'].includes(l.state)) {
      el.append(node('div', howTo('submit', 'attach, run on or release this slot here'), 'unlock'));
    }
    return el;
  }));
  $('month').textContent = latest.month;
  $('usage-panel').hidden = !latest.usage.length;
  $('usage').replaceChildren(...latest.usage.map(u => {
    const el = node('div', null, 'item');
    const amount = u.unit === 'own' ? '' : ' · ' + u.billed.toFixed(2) + (u.unit === 'cost' ? ' list cost' : ' billed min');
    el.append(pair(u.target, u.runs + ' runs · ' + duration(u.seconds) + amount));
    return el;
  }));
  sections(targets);
  renderRows();
  if (selected) loadDetail(selected);
}
// The sidebar groups its panels into labelled sections. A section with
// nothing to show leaves the tab list, and the view falls back to Targets.
let section = null;
function sections(targets) {
  const empty = id => Array.from($(id).querySelectorAll(':scope > .panel')).every(p => p.hidden);
  $('tab-spending').hidden = empty('side-spending');
  $('tab-devices').hidden = !targets.length && latest.roster.status === 'local' && !latest.pairing;
  // A console opened for one job starts on the section that does it.
  section ??= latest.login_queue ? 'settings' : latest.pairing ? 'devices' : 'targets';
  if ($('tab-' + section).hidden) section = 'targets';
  for (const tab of $('side-tabs').children) {
    const chosen = tab.dataset.section === section;
    tab.setAttribute('aria-selected', String(chosen));
    tab.tabIndex = chosen ? 0 : -1;
    $(tab.getAttribute('aria-controls')).hidden = !chosen;
  }
}
function showSection(name, focus) {
  if ($('tab-' + name).hidden) return;
  section = name;
  sections(latest.targets);
  if (focus) $('tab-' + name).focus();
}
$('side-tabs').onclick = event => {
  const tab = event.target.closest('[role=tab]');
  if (tab) showSection(tab.dataset.section);
};
$('side-tabs').onkeydown = event => {
  const tabs = Array.from($('side-tabs').children).filter(t => !t.hidden);
  const at = tabs.findIndex(t => t.dataset.section === section);
  const step = {ArrowRight:1, ArrowLeft:-1}[event.key];
  if (!step || at < 0) return;
  event.preventDefault();
  showSection(tabs[(at + step + tabs.length) % tabs.length].dataset.section, true);
};
$('choose-overflow').onclick = () => $('review-shims').click();
const usd = n => (n / 1000000).toLocaleString('en-US', {
  style:'currency', currency:'USD', minimumFractionDigits:2, maximumFractionDigits:6
});
let chosenMonth, spending, reviewed;
// The compute budget uses the tenancy currency, independent of USD grant limits.
function renderCompute(report) {
  const pools = Object.entries(report?.oracle || {});
  $('compute').hidden = !pools.length;
  $('compute-month').textContent = pools.length ? report.month + ' UTC' : '';
  $('compute-balances').replaceChildren(...pools.map(([id,b]) => {
    const money = n => n.toLocaleString('en-GB',{minimumFractionDigits:2,maximumFractionDigits:4});
    const hours = n => n.toLocaleString('en-GB',{maximumFractionDigits:2});
    const block = node('div',null,'item');
    const row = (name,value) => {
      const line = node('div',null,'split');
      line.append(node('b',name),node('span',value));
      block.append(line);
    };
    const current = b.source === 'usage_api';
    row(id + ' · ' + b.currency, money(b.remaining) + ' of ' + money(b.budget) + (current ? ' left' : ' left at list price'));
    if (b.budget > 0) {
      const meter = node('progress');
      meter.max = b.budget;
      meter.value = b.budget - b.remaining;
      meter.setAttribute('aria-label','Compute budget used or reserved for ' + id);
      block.append(meter);
    }
    row(current ? 'Estimated charge' : 'Fallback estimate', money(b.estimated_charge));
    row('Reserved', money(b.held));
    row('List cost', money(b.gross));
    if (!current) {
      block.append(node('div', 'A complete usage reading is unavailable. The estimate assumes no free credit.', 'sub'));
      if (/^[a-zA-Z0-9_][a-zA-Z0-9_.-]*$/.test(id)) {
        block.append(node('code', 'xt usage --refresh ' + id, 'sub'));
      }
    }
    block.append(node('div', (current ? 'Oracle usage + local records' : 'List price') +
      (b.observed ? ' · Last reading ' + new Date(b.observed * 1000).toLocaleString() : ''), 'sub'));
    for (const [key,unit] of [['ocpu_hours','OCPU-h'],['gb_hours','GB-h']]) {
      const used = current ? hours(b.free_used[key]) + ' of ' : '';
      block.append(node('div', used + hours(b.allowance[key]) + ' free ' + unit +
        (current ? ' used' : ' configured') + ' · ' + hours(b.outside[key]) + ' outside', 'sub'));
    }
    return block;
  }));
}
function renderSpending(report) {
  spending = report;
  const scope = $('scope').value;
  $('period').textContent = report.month;
  $('later').disabled = report.month >= latest.month;
  $('earlier').disabled = report.month <= '0001-01';
  const balances = scope === 'providers' ? report.allowances : null;
  const rows = Object.entries(report[scope]);
  const traffic = scope === 'targets' ? report.traffic : null;
  for (const id of Object.keys(traffic || {})) {
    if (!Object.hasOwn(report.targets,id)) rows.push([id,{runs:0,spent_usd_micros:0,held_usd_micros:0}]);
  }
  for (const id of Object.keys(balances || {})) {
    if (!Object.hasOwn(report[scope],id)) rows.push([id,{runs:0,spent_usd_micros:0,held_usd_micros:0}]);
  }
  const used = row => row.spent_usd_micros + row.held_usd_micros;
  rows.sort((a,b) => used(b[1]) - used(a[1]));
  $('totals').replaceChildren(...rows.map(([id,row]) => {
    const block = node('div', null, 'item');
    const title = row.name ? row.name + ' · ' + id.slice(0, 8) : id;
    const summary = node('div', null, 'split');
    summary.append(node('b', title), node('span', usd(row.spent_usd_micros)));
    block.append(summary, node('div', count(row.runs, 'run') + ' · ' + usd(row.held_usd_micros) + ' reserved', 'sub'));
    if (row.warm_pool_minutes || row.warm_pool_held_minutes) {
      block.append(node('div', 'Warm pool · ' + row.warm_pool_minutes + ' min billed · ' + row.warm_pool_held_minutes + ' min reserved', 'sub'));
    }
    if (traffic && Object.hasOwn(traffic,id)) trafficDetails(block,traffic[id]);
    const balance = balances?.[id];
    if (balance) {
      const minutes = n => Number(n.toFixed(2)).toLocaleString();
      const line = minutes(balance.available) + ' of ' + minutes(balance.limit) + ' included minutes available';
      block.append(node('div', line, 'sub'),
        node('div', minutes(balance.ledger) + ' local · ' + minutes(balance.reported_runs) + ' reported for runs · ' +
          minutes(balance.outside) + ' outside · ' + minutes(balance.held) + ' held', 'sub'),
        node('div', balance.source + (balance.observed ? ' · ' + new Date(balance.observed * 1000).toLocaleString() : '') +
          (balance.refresh_failed ? ' · Refresh unavailable' : ''), 'sub'));
    }
    if (row.unpriced_runs) block.append(node('div', count(row.unpriced_runs, 'unpriced run'), 'sub'));
    const cap = row.monthly_limit_usd_micros ?? row.lifetime_limit_usd_micros;
    if (cap != null) {
      const amount = used(row.lifetime_usage || row);
      const meter = node('progress');
      meter.max = cap || 1;
      meter.value = amount;
      meter.setAttribute('aria-label', title + ' spent and reserved');
      const period = row.lifetime_usage ? 'lifetime' : 'monthly';
      block.classList.toggle('over', amount > cap);
      block.append(meter, node('div', usd(amount) + ' of ' + usd(cap) + ' ' + period + ' limit', 'sub'));
    }
    return block;
  }));
  if (!rows.length) $('totals').append(node('p', 'No entries for this month', 'foot'));
}
$('scope').onchange = () => { if (spending) renderSpending(spending); };
async function moveMonth(delta) {
  const date = new Date(spending.month + '-01T00:00:00Z');
  date.setUTCMonth(date.getUTCMonth() + delta);
  const month = date.toISOString().slice(0,7);
  if (month >= latest.month) {
    chosenMonth = null;
    renderSpending(latest.spending);
    return;
  }
  chosenMonth = month;
  try {
    const resp = await request('/v1/usage/' + month);
    if (!resp.ok) throw new Error();
    const report = await resp.json();
    if (chosenMonth === month) renderSpending(report);
  } catch {
    if (chosenMonth === month) $('totals').replaceChildren(node('p', 'Unable to read ' + month, 'foot'));
  }
}
$('earlier').onclick = () => moveMonth(-1);
$('later').onclick = () => moveMonth(1);
function renderReview(run) {
  if (!run.review) {
    if (!reviewed) $('approval').hidden = true;
    else if (!reviewed.submitted) {
      $('actions').hidden = true;
      $('review-status').textContent = 'This request is no longer pending.';
    }
    return;
  }
  const {revision, request: q} = run.review;
  if (reviewed) {
    if (reviewed.revision !== revision) {
      $('actions').hidden = true;
      $('review-status').textContent = 'The quote changed. Reopen this run to review the new amount.';
    }
    return;
  }
  reviewed = {id:run.id, revision};
  $('approval').hidden = false;
  const cost = q.maximum_usd_micros == null ? q.maximum_units + ' billing units' : usd(q.maximum_usd_micros);
  const who = [q.agent?.name, q.account?.member, q.account?.team].filter(Boolean).join(' / ') || 'Local member';
  const minimum = q.minimum_minutes ? ' · Minimum billable time ' + duration(q.minimum_minutes*60) : '';
  $('quote').textContent = who + ' · ' + q.target + ' · up to ' + cost + minimum;
  $('limits').textContent = (q.limits || []).map(l => l.name + ' has ' + usd(l.remaining_usd_micros) + ' left in the ' + l.period + ' ' + l.scope + ' budget.').join(' ');
  $('actions').hidden = false;
  $('approve').disabled = $('deny').disabled = !latest.approvals;
  $('approve').textContent = 'Approve up to ' + cost;
  $('review-status').className = latest.approvals ? '' : 'unlock';
  $('review-status').textContent = latest.approvals ? '' :
    'To decide here, open the spending notification from the Crosstown menu or run xt ui --approvals. In a terminal, run xt approve ' + run.id + ' or add --deny.';
}
async function decide(action) {
  const current = reviewed;
  if (!current || current.submitted || !latest.approvals) return;
  current.submitted = true;
  $('actions').hidden = true;
  $('review-status').textContent = 'Sending decision…';
  try {
    const res = await request('/v1/runs/' + encodeURIComponent(current.id) + '/' + action,
      'POST', {'If-Match': '"' + current.revision + '"'});
    if (!res.ok) throw new Error();
    const receipt = await res.json();
    if (receipt.version !== 1 || receipt.run !== current.id || receipt.approved !== (action === 'approve')) {
      throw new Error('Mismatched decision');
    }
    if (current === reviewed) $('review-status').textContent = action === 'approve' ? 'Approved for this run.' : 'Denied.';
  } catch {
    if (current === reviewed) $('review-status').textContent = 'Decision unconfirmed. Reopen the run to check its status.';
  }
}
$('approve').onclick = () => decide('approve');
$('deny').onclick = () => decide('deny');
let control;
$('back').onclick = () => $('confirm').close();
$('confirm').addEventListener('close', () => { control = null; });
function probeEffect(item) {
  const {host, port, work_dir} = item.probe;
  const effect = $('effect');
  effect.replaceChildren();
  if (item.vm_image && item.capabilities.delivery === 'sandbox') {
    effect.append(node('p','Check host capacity, KVM access and disk size. The disk digest is verified at launch. This check starts no VM.'));
    vmImage(effect,item.vm_image);
    return;
  }
  if (item.capabilities.delivery === 'sandbox') {
    effect.append(node('p','Check capacity and the local container engine for this image. No downloads or containers will start.'),
      node('code', item.container_image));
    return;
  }
  if (item.capabilities.features.includes('toolchains')) {
    effect.append(node('p', 'Version checks can run tools approved by the machine owner. No packages will be downloaded.'));
  }
  if (item.capabilities.delivery === 'in_place') {
    effect.append(node('p', 'Read available capacity and run software version checks on this computer.'));
    return;
  }
  const facts = node('dl', null, 'probe-facts');
  const field = (label, value) => facts.append(node('dt', label, 'eyebrow'), node('dd', value, 'code'));
  field('Destination', host + (port ? ' · Port ' + port : ''));
  for (const address of item.probe.fallbacks || []) field('Fallback', address);
  field('Worker directory', work_dir);
  if (item.worker_device) field('Worker public key', item.worker_device);
  const relay = item.capabilities.features.includes('relay');
  const fallback = item.capabilities.features.includes('relay_fallback');
  const direct = relay || fallback || item.capabilities.features.includes('direct');
  if (item.capabilities.features.includes('lan_discovery')) field('LAN discovery', 'Multicast · Signed worker address');
  if (fallback) field('Connection', 'Direct first · Private relay fallback · 8 MiB per relayed archive');
  if (relay) field('Connection', 'Private relay · 8 MiB per archive');
  if (item.container_image) field('Offline image', item.container_image);
  if (item.image_manifest) field('Approved manifest', item.image_manifest);
  if (item.worker_vm_image) {
    field('Offline VM', item.worker_vm_image);
    effect.append(node('p','The worker verifies the disk digest at launch. This check starts no VM.'));
  }
  const checks = item.worker_vm_image ? 'capacity, KVM access and disk size' : item.container_image ? 'capacity and the pinned image' : 'capacity and software';
  effect.append(facts, node('p', direct
    ? 'Connect over pinned TLS to check ' + checks + ' with the installed worker.'
    : 'Connect to check ' + checks + '. Crosstown may install its helper in the worker directory.'));
  if (item.worker_device) {
    effect.append(node('p', 'Sync signed rosters. This may prompt for your keychain and apply grants or revocations on either device.'));
  }
}
function providerLogin(item, target) {
  const login = target.login;
  if (!login.revision || login.method === 'stdin') {
    const arg = login.method === 'stdin' ? ' --token-stdin' : '';
    item.append(node('span','xt login ' + login.provider + arg,'sub code'));
  }
  if (!login.revision) return;
  const last = login.last_check;
  if (last) {
    const at = new Date(last.checked_at*1000).toLocaleString();
    const expires = last.expires_at ? new Date(last.expires_at*1000).toLocaleString() : '';
    const summary = last.status === 'expired' ? 'Credential expired ' + expires :
      last.status === 'unavailable' ? 'Credential unavailable' :
      expires ? 'Stored · Expires ' + expires : 'Stored · Expiry unknown';
    item.append(node('span',summary + ' · Checked ' + at,'sub' + (last.status === 'stored' ? '' : ' connection-failed')));
  }
  const waiting = login.attempt?.stage === 'waiting';
  const add = (action, label) => {
    const btn = node('button',label,'control');
    btn.dataset.section = action;
    btn.dataset.target = target.name;
    btn.setAttribute('aria-label',label + ' for ' + login.provider);
    btn.onclick = () => reviewLogin(target,action,label);
    item.append(btn);
  };
  if (waiting) add('cancel-login','Cancel sign-in');
  else if (login.attempt?.stage === 'saving') item.append(node('span','Saving credential…','sub'));
  else {
    if (login.method === 'oauth') add('login',last && last.status !== 'unavailable' ? 'Renew sign-in' : 'Sign in');
    add('check-login','Check sign-in');
  }
}
function loginLabel(login) {
  return login.storage === 'helper' ? 'the configured credential helper' : 'the system keychain';
}
function reviewLogin(target,action,label) {
  const login = target.login;
  const revision = action === 'cancel-login' ? login.attempt.id : login.revision;
  control = {action,id:target.name,revision,login};
  $('control-title').textContent = label + ' for ' + login.provider + '?';
  const effect = $('effect');
  effect.replaceChildren();
  if (action === 'login') {
    const facts = node('dl',null,'probe-facts');
    for (const [key,value] of [['Authorization',login.authorize_url],['Token exchange',login.token_url],
      ['Permissions',login.scopes.join(' · ') || 'Provider defaults']]) {
      facts.append(node('dt',key,'eyebrow'),node('dd',value,'code'));
    }
    effect.append(facts,node('p','Continue in a new tab within five minutes. A successful sign-in replaces this provider’s credential in ' + loginLabel(login) + '.'));
  } else {
    effect.textContent = action === 'check-login' ?
      'Check for a stored credential in ' + loginLabel(login) + ' and read its expiry. This does not verify access with the provider.' :
      'Stop waiting for the browser. Your existing credential will stay in place.';
  }
  $('apply').textContent = label;
  $('apply').hidden = false;
  $('apply').classList.remove('danger');
  $('back').textContent = 'Go back';
  $('ack').textContent = '';
  $('confirm').showModal();
}
function loginOutcome(status,expires) {
  if (status === 'stored') return 'Credential stored.' + (expires ? ' Expires ' + new Date(expires * 1000).toLocaleString() + '.' : '');
  if (status === 'expired') return 'Credential expired. Sign in again to restore access.';
  if (status === 'unavailable') return 'No usable credential found. Check your local store or sign in again.';
  if (status === 'cancelled') return 'Sign-in cancelled.';
  return 'Sign-in failed or expired. Check the provider and local storage before trying again.';
}
function showLoginResult(login) {
  if (login?.revision !== control.revision) {
    $('ack').textContent = 'Configuration changed. Check the latest provider settings.';
    control.attempt = null;
    return;
  }
  if (login.attempt?.id !== control.attempt || login.attempt.stage === 'waiting') return;
  if (login.attempt.stage === 'saving') {
    $('ack').textContent = 'Saving credential…';
    return;
  }
  $('ack').textContent = loginOutcome(login.attempt.stage,login.attempt.expires_at);
  control.attempt = null;
}
async function loginResponse(pending,response) {
  if (control !== pending) return;
  if (!response.ok) {
    $('ack').textContent = response.status === 409 ? 'The review changed or another sign-in is active. Check the latest target.' :
      'Sign-in unavailable. Check the provider settings and callback port.';
    return;
  }
  const result = await response.json();
  if (control !== pending) return;
  if (result.version !== 1 || result.target !== pending.id) throw new Error();
  if (pending.action !== 'login') {
    $('ack').textContent = loginOutcome(result.status,result.expires_at);
    return;
  }
  const link = new URL(result.url);
  if (link.origin + link.pathname !== pending.login.authorize_url || !result.attempt) throw new Error();
  pending.attempt = result.attempt;
  const go = node('a','Continue to ' + link.host + ' ↗','login-link');
  go.href = link.href;
  go.target = '_blank';
  go.rel = 'noopener noreferrer';
  $('ack').replaceChildren(go,node('span','Return here after signing in. Closing this dialog leaves the request open.','sub'));
  go.focus();
}
function confirmAction(action, item) {
  const cancelling = action === 'cancel';
  const holding = action === 'hold';
  const id = cancelling ? item.id : item.name;
  const probing = action === 'probe';
  const label = probing ? 'Check target' : cancelling ? 'Cancel run' : holding ? 'Hold target' : 'Resume target';
  control = {action, id, vm: !!(item.vm_image || item.worker_vm_image), image: item.container_image, revision: probing ? item.probe.revision : item.hold_revision};
  $('control-title').textContent = probing ? 'Check ' + id + '?' : label + ' ' + id + '?';
  if (probing) probeEffect(item);
  else $('effect').textContent = cancelling ?
    item.command + '\n' + (item.joined_to ? 'Only this caller will detach.' :
      'The owner will be asked to stop the run. Cleanup may take time and charges may still apply.') :
    holding ? 'Running jobs will finish. This target will take no new runs until resumed.' :
    (item.hold ? 'Current hold — ' + item.hold + '\n' : '') + 'Queued work may start immediately under your current spending policy.';
  $('apply').textContent = label;
  $('apply').hidden = false;
  $('apply').classList.toggle('danger', cancelling);
  $('ack').textContent = '';
  $('back').textContent = 'Go back';
  $('confirm').showModal();
}
$('apply').onclick = async () => {
  const pending = control;
  if (!pending || pending.sent) return;
  pending.sent = true;
  const {action, id, revision} = pending;
  const cancelling = action === 'cancel';
  $('apply').hidden = true;
  $('back').focus();
  $('ack').textContent = action === 'probe' ? 'Checking target…' : 'Sending request…';
  $('back').textContent = 'Close';
  const path = (cancelling ? '/v1/runs/' : '/v1/targets/') + encodeURIComponent(id) + '/' + action;
  try {
    const response = await request(path, 'POST', cancelling ? {} : {'If-Match': '"' + revision + '"'});
    if (pending.login) return await loginResponse(pending,response);
    if (action === 'test-connection') {
      if (!response.ok) {
        if (control === pending) $('ack').textContent = response.status === 409 ?
          'Another check ran or the settings changed. Review the current connection.' : 'Test unavailable. Check the workspace and try again.';
        return;
      }
      const r = await response.json();
      if (r.version !== 1 || r.target !== id || typeof r.passed !== 'boolean' || !Number.isInteger(r.checked_at)) throw new Error();
      if (control === pending) $('ack').textContent = r.passed ? ['Passed',r.scope,offerCapacity(r)].filter(Boolean).join(' · ') : 'Failed · ' + r.hint;
      return;
    }
    if (pending.billing) {
      if (control !== pending) return;
      if (!response.ok) {
        $('ack').textContent = response.status === 409 ? 'This check expired or another refresh is running. Choose Refresh usage again.' : 'Refresh unavailable. Check credentials and the provider configuration.';
        return;
      }
      const receipt = await response.json();
      if (receipt.version !== 1 || receipt.target !== id || receipt.pool !== pending.billing.pool ||
          receipt.month !== pending.billing.month || typeof receipt.current !== 'boolean') throw new Error();
      if (control === pending) $('ack').textContent = receipt.current ? 'Usage refreshed.' : 'Current usage unavailable. Conservative estimates still apply.';
      return;
    }
    if (action === 'probe') {
      if (control !== pending) return;
      if (!response.ok) {
        $('ack').textContent = response.status === 409 ?
          'The review changed or another check is running. Review the latest target and try again.' :
          'Check failed. Inspect the configuration and run xt targets --probe ' + id + ' for details.';
        return;
      }
      const result = await response.json();
      if (result.version !== 1 || result.target !== id || !Number.isInteger(result.sampled_at)) throw new Error();
      if (control === pending) $('ack').textContent = (pending.vm ? 'Host capacity, KVM access and disk size checked.' : pending.image ? 'Capacity and image checked.' : 'Capacity and software checked.') +
        (result.roster_revision ? ' Worker has signed list revision ' + result.roster_revision + '.' : '');
      return;
    }
    if (!response.ok) throw new Error();
    const receipt = await response.json();
    if (receipt.version !== 1 || (cancelling ?
        receipt.run !== id || receipt.cancellation_requested !== true :
        receipt.target !== id || receipt.held !== (action === 'hold'))) throw new Error();
    if (control === pending) $('ack').textContent = cancelling ?
      'Cancellation requested. Check the run for its final status.' : action === 'hold' ? 'Target held.' : 'Target resumed.';
  } catch {
    if (control === pending) $('ack').textContent = 'Change unconfirmed. Check the latest status before trying again.';
  }
};
function renderPlacement(p, run) {
  const panel = $('route-review'), list = $('route-comparison');
  const proposal = p?.proposal;
  // Refreshes can cross a re-quote. Never pair new evidence with old buttons.
  if (!p?.candidates || (run.review && (p.approval_revision !== run.review.revision ||
      reviewed?.revision !== run.review.revision))) {
    panel.hidden = true;
    return;
  }
  const choice = proposal || p.decision;
  const winner = choice?.target;
  const rows = [];
  if (winner) {
    const target = p.candidates[winner];
    const why = choice.decided_by === 'only fit' ? 'Only available match' : choice.decided_by;
    const reason = [why, target?.exact_cache_available ? 'Matching cache key' :
      target?.warm && choice.decided_by !== 'workspace affinity' ? 'Warm workspace' : null].filter(Boolean);
    const description = node('dd', reason.join(' · ') || (proposal ? 'Proposed' : 'Selected'));
    if (Number.isFinite(proposal?.included_minutes_left) && Number.isFinite(p.approval?.maximum_units)) {
      description.append(node('span', proposal.included_minutes_left + ' included min left · up to ' +
        p.approval.maximum_units + ' min needed', 'sub'));
    }
    rows.push(node('dt',winner,proposal ? 'proposed' : 'selected'),description);
  }
  for (const [name, candidate] of Object.entries(p.candidates)) {
    if (name !== winner && candidate?.reason) rows.push(node('dt',name),node('dd',candidate.reason));
  }
  for (const reason of p.refused || []) rows.push(node('dt','Excluded'),node('dd',reason));
  $('route-title').textContent = proposal ? 'Proposed target · no slot reserved' :
    winner ? 'Target selection' : 'Placement checks';
  list.replaceChildren(...rows);
  panel.hidden = !rows.length;
}
let detailRequest = 0;
async function loadDetail(id) {
  const seq = ++detailRequest;
  try {
    const resp = await request('/v1/runs/' + encodeURIComponent(id));
    if (!resp.ok) throw new Error();
    const detail = await resp.json();
    if (seq !== detailRequest || selected !== id) return;
    const r = detail.run;
    $('command').textContent = r.command;
    renderReview(r);
    $('cancel').hidden = r.orphaned || !['running','queued'].includes(r.state);
    gate($('cancel'), latest.controls, $('cancel-unlock'), 'controls', 'cancel runs');
    if ($('cancel').hidden) $('cancel-unlock').hidden = true;
    $('cancel').onclick = () => { if (latest.controls) confirmAction('cancel', r); };
    $('summary').textContent = [r.workspace, r.retry_of && 'Retry of ' + r.retry_of, r.state === 'preempted' ? (r.retry_preempted ? 'Owner reclaimed the VM. Search for this ID to check for a retry.' : 'Owner reclaimed the VM. Check partial work before retrying.') : null, r.no_source ? 'No source transfer' : r.files ? count(r.files.count, 'input file') + ' · ' + r.files.bytes.toLocaleString() + ' bytes' : null, r.principal || r.agent ? callerName(r) : null, status(r)[0], r.review ? null : r.summary, r.lease].filter(Boolean).join(' · ');
    const report = detail.results;
    const summary = report?.summary;
    $('outcome').hidden = !report;
    $('testcount').textContent = summary ?
      [count(summary.tests, 'test'), count(summary.failures, 'failure'), count(summary.errors, 'error'), summary.skipped + ' skipped'].join(' · ') : 'Results';
    const lines = [
      ...(summary?.failed || []).map(f => [f.suite, f.name, f.message].filter(Boolean).join(' · ')),
      ...(report?.omitted ? [report.omitted + ' more failures in shard reports'] : []),
      ...(report?.shards || []).map(p => 'Shard ' + p.index + ' · ' + (p.run || 'unplaced') + ' · exit ' + p.exit),
      ...(report?.object ? ['Artifact store · ' + report.object.store + ' · ' + report.object.bytes.toLocaleString() + ' bytes\n' + report.object.location] : []),
      ...(report?.artifacts || []).map(a => a.name + ' · ' + a.path + ' · ' + a.bytes + ' bytes\n' + a.sha256),
      ...(report?.errors || [])
    ];
    $('results').hidden = !lines.length;
    $('results').textContent = lines.join('\n');
    const sign = detail.signature;
    $('signature').textContent = sign?.signer ?
      (sign.mode === 'device' ? 'Device key' : 'Temporary key') + '\n' + sign.signer + '\n\nxt record ' + id :
      sign?.mode === 'invalid' ? 'Record verification failed.' : 'No signed record available.';
    const log = $('log');
    const nearEnd = log.scrollTop + log.clientHeight >= log.scrollHeight - 30;
    $('output').hidden = !!r.review && !detail.log;
    const value = (detail.truncated ? '… Last 64 KiB\n' : '') + (detail.log ?? 'No saved output for this run.');
    if (value !== log.textContent) {
      log.textContent = value;
      if (nearEnd) log.scrollTop = log.scrollHeight;
    }
    renderPlacement(detail.placement, r);
    $('placement').textContent = detail.placement ? JSON.stringify(detail.placement, null, 2) : 'Unavailable';
    $('receipt').textContent = detail.usage ? JSON.stringify(detail.usage,null,2) : 'No resource receipt yet.';
  } catch {
    if (seq === detailRequest && selected === id) $('summary').textContent = 'Run details unavailable';
  }
}
$('rows').addEventListener('click', event => {
  const id = event.target.closest('[data-run]')?.dataset.run;
  if (!id) return;
  const row = latest.runs.find(r => r.id === id);
  if (row?.review) openRun(id);
  else if (row) chooseWatch(row);
});
function openRun(id) {
  selected = id;
  reviewed = null;
  $('cancel').hidden = $('cancel-unlock').hidden = true;
  $('approval').hidden = true;
  $('review-status').className = '';
  $('route-review').hidden = true;
  $('runid').textContent = id;
  for (const key of ['command','summary','log','placement','receipt']) $(key).textContent = '';
  $('outcome').hidden = true;
  $('signature').textContent = '';
  $('detail').showModal();
  loadDetail(id);
}
$('detail').addEventListener('close', () => {selected = null;});
$('close').onclick = () => $('detail').close();
$('tabs').onclick = event => {
  const choice = event.target.closest('[data-filter]');
  if (!choice) return;
  filter = choice.dataset.filter;
  renderRows();
};
$('find').oninput = renderRows;
document.addEventListener('keydown', event => {
  if (event.key === '/' && !event.ctrlKey && !event.altKey && !event.metaKey &&
      !document.querySelector('dialog[open]') && !event.target.matches('input,select,textarea')) {
    event.preventDefault();
    $($('connections').hidden ? 'find' : 'library-query').focus();
  }
});
// Each console run has its own port and key. When every attempt fails with
// a network error, the console has ended and no retry can reach it again.
const retryDelays = [1000, 2000, 4000];
let stream = null, failures = 0, retryTimer = null, halted = null;
function connect() {
  clearTimeout(retryTimer);
  if (stream || !token || halted === 'key' || released) return;
  const controller = stream = new AbortController();
  follow(controller).then(outcome => {
    if (stream !== controller) return;
    stream = null;
    if (outcome === 'refused') return lockOut();
    failures = outcome === 'unreachable' ? failures + 1 : 0;
    if (failures > retryDelays.length) return halt('ended');
    if (halted !== 'config') {
      $('connection').textContent = 'Reconnecting';
      $('connection').className = '';
    }
    retryTimer = setTimeout(connect, failures ? retryDelays[failures - 1] : 500);
  });
}
async function follow(controller) {
  let res;
  try {
    res = await request('/v1/events', 'GET', {}, undefined, controller.signal);
  } catch {
    return 'unreachable';
  }
  if (res.status === 403) return 'refused';
  if (!res.ok) return 'failed';
  let live = false;
  try {
    const reader = res.body.pipeThrough(new TextDecoderStream()).getReader();
    let text = '';
    while (true) {
      const chunk = await reader.read();
      if (chunk.done) break;
      text += chunk.value;
      const events = text.split('\n\n');
      text = events.pop();
      for (const event of events) {
        let name = 'snapshot', data;
        for (const line of event.split('\n')) {
          if (line.startsWith('event: ')) name = line.slice(7);
          else if (line.startsWith('data: ')) data = line.slice(6);
        }
        if (data == null || stream !== controller) continue;
        failures = 0;
        const value = JSON.parse(data);
        if (name === 'problem') {
          problem(value);
          continue;
        }
        if (halted) unhalt();
        paint(value);
        if (!live) reportUse();
        live = true;
      }
    }
  } catch { /* Reconnect in connect. */ }
  return live ? 'closed' : 'failed';
}
function problem(value) {
  if (value.kind === 'config') return halt('config', value);
  $('connection').textContent = 'Unavailable';
  $('connection').className = '';
}
function lockOut() {
  token = null;
  storedKey(null);
  halt('key');
}

// A full-page state replaces the workspace when it cannot work. Each one
// says what to do next. Brief reconnects keep the small label instead.
const adminItems = [['connections','Choose Connections…'],['onboard','Choose Workspace setup and shims…'],
  ['probes','Choose Check targets…'],['billing','Choose Refresh billing…'],['login_queue','Choose Local queue at login…'],
  ['approvals','Choose Review on a spending notification']];
function halt(kind, detail) {
  const box = $('halt');
  halted = kind;
  clearTimeout(retryTimer);
  const item = adminItems.find(([key]) => latest?.[key])?.[1];
  const steps = [];
  let eyebrow, title, text;
  if (kind === 'key') {
    eyebrow = 'Access key needed';
    title = 'Open the workspace from its private link';
    text = 'This tab has no working access key for this console. The key stays only in the tab that opened the link.';
    steps.push(['Crosstown menu','Choose Open workspace… for a tab with its key.'],
      ['Terminal','Open the link printed by xt ui. If that console has stopped, run xt ui again.']);
  } else if (kind === 'ended') {
    const now = Date.now() / 1000, e = latest?.expiry;
    const idle = Number.isFinite(e?.idle_deadline) && now >= e.idle_deadline - 3;
    const capped = !idle && Number.isFinite(e?.deadline) && now >= e.deadline - 3;
    eyebrow = 'Console ended';
    title = idle ? 'This admin session ended after ' + idleTime(e.idle_seconds) + ' without use' :
      capped ? 'This admin session reached its time limit' : 'This console has ended';
    text = 'This page can no longer reach the console that served it. A console stops when its terminal closes, ' +
      'Ctrl-C is pressed, the Crosstown menu quits or updates, or admin sessions end. A new console has a new link.';
    steps.push(['Crosstown menu',(item || 'Choose Open workspace…') + ' again for a new session.'],
      ['Terminal','Run xt ui again and open the new link.']);
  } else {
    eyebrow = 'Configuration';
    title = 'The configuration can\'t be read';
    text = 'Crosstown can\'t use ' + (detail.file || 'its configuration file') + '. Fix the file and this page reloads it on its own.';
    steps.push(['Full error','Run xt ui in a terminal to see the error with the line from the file.']);
  }
  $('halt-kind').textContent = eyebrow;
  $('halt-title').textContent = title;
  $('halt-text').textContent = text;
  $('halt-detail').hidden = kind !== 'config';
  $('halt-detail').textContent = kind === 'config' ? detail.message : '';
  $('halt-steps').replaceChildren(...steps.map(([label, step]) => {
    const row = node('li');
    row.append(node('strong', label), node('span', step));
    return row;
  }));
  $('halt-retry').hidden = kind !== 'ended';
  $('halt-retry').disabled = false;
  $('connection').textContent = {key:'Locked', ended:'Ended', config:'Config error'}[kind];
  $('connection').className = '';
  showExpiry();
  if (!box.open) box.showModal();
}
function unhalt() {
  halted = null;
  if ($('halt').open) $('halt').close();
}
$('halt').oncancel = event => event.preventDefault();
$('halt-retry').onclick = () => {
  $('halt-retry').disabled = true;
  $('connection').textContent = 'Connecting';
  failures = retryDelays.length;
  connect();
};

// Release both live streams while this tab stays hidden, so background tabs
// leave the browser's few connections per host for the visible one.
let released = false, releaseTimer = null;
document.addEventListener('visibilitychange', () => {
  if (document.hidden) {
    releaseTimer ??= setTimeout(release, 5000);
    return;
  }
  clearTimeout(releaseTimer);
  releaseTimer = null;
  if (!released) return;
  released = false;
  resumeWatch();
  if (halted === 'key') return;
  if (halted === 'ended') failures = retryDelays.length;
  $('connection').textContent = 'Connecting';
  connect();
});
function release() {
  releaseTimer = null;
  if (!document.hidden) return;
  released = true;
  clearTimeout(retryTimer);
  stream?.abort();
  stream = null;
  releaseWatch();
  if (!halted) {
    $('connection').textContent = 'Paused';
    $('connection').className = '';
  }
}

// An admin console from the desktop menu ends after a quiet period. Typing,
// clicking or scrolling in this visible tab reports use, at most every 20s.
let reported = 0;
function reportUse() {
  if (!latest?.expiry?.idle_seconds || document.hidden || halted || !token || Date.now() - reported < 20000) return;
  reported = Date.now();
  request('/v1/activity', 'POST').then(r => r.ok ? r.json() : null).then(reply => {
    if (reply?.expiry && latest) {
      latest.expiry = reply.expiry;
      showExpiry();
    }
  }).catch(() => {});
}
for (const type of ['pointerdown', 'keydown', 'input', 'wheel']) {
  document.addEventListener(type, reportUse, {capture:true, passive:true});
}
function idleTime(seconds) {
  return seconds < 120 ? count(seconds, 'second') : count(Math.round(seconds / 60), 'minute');
}
function showExpiry() {
  const e = latest?.expiry, box = $('expiry');
  const ends = [e?.idle_deadline, e?.deadline].filter(Number.isFinite);
  box.hidden = !ends.length || !!halted;
  if (box.hidden) return;
  const left = Math.min(...ends) - Date.now() / 1000;
  if (Number.isFinite(e.idle_deadline) && !(e.deadline < e.idle_deadline)) {
    box.textContent = left < 60 ? 'Ends within a minute if idle' : 'Ends after ' + Math.ceil(left / 60) + ' min idle';
  } else {
    box.textContent = 'Ends at ' + new Date(e.deadline * 1000).toLocaleTimeString([], {hour:'2-digit', minute:'2-digit'});
  }
  box.title = [e.idle_seconds && 'Ends after ' + idleTime(e.idle_seconds) + ' without use in this workspace',
    Number.isFinite(e.deadline) && 'Time limit ' + new Date(e.deadline * 1000).toLocaleTimeString()].filter(Boolean).join(' · ');
}
setInterval(showExpiry, 1000);


// Only a console started with --submit can open the composer. Keep each
// intent in this tab until its own receipt is visible or dismissed.
function actionButton(label, action) {
  const button = node('button', label, 'control');
  button.type = 'button';
  button.onclick = action;
  return button;
}

const verbs = {run:'Run command', exec:'Run on lease', session:'Start session', lease:'Reserve slot', release:'Release slot'};
let chosenLease, chosenAction;
function compose(operation, lease) {
  if (!latest?.submit || $('composer').open) return;
  chosenLease = lease;
  $('compose').reset();
  $('task').value = lease ? 'run' : operation;
  $('compose-title').textContent = lease ? verbs[operation] : 'New work';
  $('compose-source').textContent = lease ? [lease.target, lease.workspace, lease.id].join(' · ') : latest.submit_cwd;
  configure(operation);
  $('composer').showModal();
  if (!$('shell-field').hidden) $('shell').focus();
  else if (operation === 'release') $('abandon').focus();
}

function configure(operation) {
  chosenAction = operation;
  const releasing = operation === 'release';
  const reserving = operation === 'lease' || operation === 'session';
  const editing = !releasing && operation !== 'lease';
  for (const field of ['task-field', 'destination-field','tags-field']) $(field).hidden = !!chosenLease;
  $('duration-field').hidden = releasing;
  $('duration-label').textContent = reserving ? 'Lifetime' : 'Timeout';
  $('duration').placeholder = reserving ? (operation === 'session' ? '8h' : '1h') : 'Optional, e.g. 10m';
  $('shell-field').hidden = !editing;
  $('shell').required = editing;
  $('input-options').hidden = !!chosenLease;
  const filesOption = $('input-mode').querySelector('[value="files"]');
  filesOption.hidden = filesOption.disabled = operation !== 'run';
  if (filesOption.disabled && $('input-mode').value === 'files') $('input-mode').value = 'default';
  $('shell').placeholder = operation === 'session' ? 'bash -i' : 'cargo test';
  $('dispatch').textContent = verbs[operation];
  $('dispatch').classList.toggle('danger', releasing);
  if (!chosenLease) {
    const previous = $('destination').value;
    $('destination').replaceChildren(new Option('Automatic', 'auto'));
    for (const t of latest.targets) {
      if (reserving && (!t.capabilities.features.includes(operation === 'lease' ? 'multi_exec' : 'sessions') ||
          t.capabilities.trust !== 'own')) continue;
      const option = new Option(t.name + (t.hold != null ? ' · Held' : ''), t.name);
      option.disabled = t.hold != null;
      option.selected = !option.disabled && t.name === previous;
      $('destination').add(option);
    }
  }
  configureSession();
  configureFiles();
}
function describeSource(operation) {
  $('compose-info').textContent = {
    lease: 'Hold a local or owned worker slot for repeated commands. An idle lease expires after 15 minutes.',
    session: 'Start a detached terminal on an owned target. Attach from its lease card or with xt attach.',
    exec: 'Use the current checkout on this lease. Remote edits are preserved.',
    release: 'This frees the slot and stops any command or session still running on it.'
  }[operation] || '';
}
let shareReview;
function sharingOptions() {
  const roster = latest.roster;
  const target = latest.targets.find(t => t.name === $('destination').value);
  if (chosenAction !== 'session' || roster.status !== 'trusted' || !target?.worker_device ||
      !roster.devices.includes(target.worker_device) || target.hold != null ||
      target.capabilities.trust !== 'own' || !target.capabilities.features.includes('shared_sessions')) {
    return {devices:[],revision:null};
  }
  return {devices:roster.devices.filter(id => id !== roster.device && id !== target.worker_device),
    revision:JSON.stringify([roster.admin,roster.device,roster.revision,target.worker_device])};
}
function showShare() {
  const key = $('share-device').value;
  $('share-key').textContent = key;
  $('compose-info').hidden = !!key;
  $('share-help').textContent = key ?
    'Check this key against xt device status. This device can read output and type commands until the session ends. The worker must allow it.' :
    'Only the session owner can attach.';
}
function configureSharing() {
  const {devices,revision} = sharingOptions();
  shareReview = revision;
  const select = $('share-device');
  select.replaceChildren(new Option('Private',''));
  for (const key of devices) select.add(new Option(key.slice(0,12) + '…' + key.slice(-12), key));
  select.disabled = $('share-field').hidden = !devices.length;
  $('dispatch').disabled = false;
  $('share-changed').hidden = true;
  showShare();
}
$('share-device').onchange = () => {
  $('dispatch').disabled = false;
  $('share-changed').hidden = true;
  showShare();
};
function secretPolicy() {
  if (chosenAction !== 'run') return null;
  return latest.targets.find(t => t.name === $('destination').value)?.provider_secrets;
}
let reviewedSecrets;
function configureSecrets() {
  const policy = secretPolicy();
  reviewedSecrets = JSON.stringify(policy);
  $('secret-options').replaceChildren();
  $('provider-secrets').hidden = !policy?.allowed.length;
  for (const name of policy?.allowed || []) {
    const label = node('label');
    const box = node('input');
    box.type = 'checkbox';
    box.value = name;
    box.checked = box.disabled = policy.defaults.includes(name);
    label.append(box, document.createTextNode(name + (box.disabled ? ' · every run' : '')));
    $('secret-options').append(label);
  }
}
function configureSession() {
  configureSharing();
  configureSecrets();
  const destination = $('destination').value;
  const available = chosenAction === 'session' && latest.targets.some(t =>
    (destination === t.name || (destination === 'auto' && t.auto)) &&
    t.hold == null && t.capabilities.trust === 'own' &&
    t.capabilities.features.includes('sessions') && t.capabilities.features.includes('ports'));
  $('ports-field').hidden = !available;
  $('ports').disabled = !available;
  $('ports').value = '';
  $('ports').setCustomValidity('');
}
function configureFiles() {
  const selected = chosenAction === 'run' && $('input-mode').value === 'files';
  $('files-field').hidden = $('files-policy-field').hidden = !selected;
  $('file-patterns').disabled = $('files-policy').disabled = !selected;
  $('file-patterns').required = selected;
  $('file-patterns').setCustomValidity('');
  const target = latest.targets.find(t => t.name === $('destination').value);
  const automatic = latest.targets.filter(t => t.auto);
  const canRetry = chosenAction === 'run' && $('destination').value === 'auto' &&
    automatic.some(t => t.worker_vm_image && automatic.some(u => t !== u &&
      t.worker_vm_image === (u.worker_vm_image || u.vm_image?.id)));
  $('retry-field').hidden = $('retry-preempted').disabled = !canRetry;
  if (!canRetry) $('retry-preempted').value = 'stop';
  describeSource(chosenAction);
  if (chosenAction === 'run' && (target?.container_image || target?.vm_image || target?.worker_vm_image)) {
    const input = selected ? 'the selected files' : $('input-mode').value === 'none' ? 'an empty directory' : 'a snapshot of this workspace';
    const network = target.capabilities.features.includes('offline') ? 'Outbound connections are disabled.' : 'Uses the engine bridge network.';
    $('compose-info').textContent = target.worker_vm_image ?
      "Sends " + input + " to the worker for a single offline VM run. The worker discards the VM and its disk afterwards." : target.vm_image ?
      'Starts an offline Linux VM with ' + input + '. The VM and its disk are discarded after this run.' :
      'Starts a fresh Linux container with ' + input + '. ' + network + ' The checkout is deleted after this run.';
  } else if (chosenAction === 'run' && target?.kind === 'executor') {
    const input = selected ? 'the selected files' : 'a snapshot of this workspace';
    $('compose-info').textContent = 'Sends ' + input + ' to ' + target.provider + '. Paid overages are disabled.';
  } else if (chosenAction === 'exec' && chosenLease.no_source) {
    $('compose-info').textContent = 'Uses the directory reserved by this lease. No source is sent.';
  } else if (!chosenLease && $('input-mode').value === 'none') {
    $('compose-info').textContent = 'In-place commands use this directory. Host workers reuse a slot directory. Containers start with an empty directory.';
  } else if (chosenAction === 'run') {
    $('compose-info').textContent = selected ?
      'Local runs use a temporary copy. Paid overages are disabled.' :
      'Uses the directory above. Automatic placement may send source to eligible targets. Paid overages are disabled.';
  }
  if (chosenAction === 'run' && target?.image_manifest) {
    $('compose-info').textContent += ' The host may download the pinned image before the container starts.';
  }
  if (chosenAction === 'run' && target?.capabilities.features.includes('toolchains')) {
    $('compose-info').textContent += ' This machine may stage approved tools for this run.';
  }
  if (!selected) $('files-policy').value = 'own';
  checkFileDestination();
}
function checkFileDestination() {
  const policy = $('files-policy');
  const target = latest.targets.find(t => t.name === $('destination').value);
  const needsChoice = !policy.disabled && policy.value === 'own' && target && target.capabilities.trust !== 'own';
  const unsupported = !chosenLease && $('input-mode').value === 'none' && target && !target.capabilities.features.includes('no_source');
  $('input-mode').setCustomValidity(unsupported ? 'This target needs source files.' : '');
  policy.setCustomValidity(needsChoice ? 'Choose an owned machine or allow providers to receive these files.' : '');
}
$('files-policy').onchange = checkFileDestination;
$('input-mode').onchange = configureFiles;
$('file-patterns').oninput = () => $('file-patterns').setCustomValidity('');
$('destination').onchange = () => { configureSession(); configureFiles(); };
$('ports').oninput = () => $('ports').setCustomValidity('');
$('new-work').onclick = () => compose('run');
$('abandon').onclick = () => $('composer').close();
$('task').onchange = () => configure($('task').value);
$('compose').onsubmit = event => {
  event.preventDefault();
  if (!$('composer').open || !latest?.submit) return;
  const operation = chosenAction;
  const args = chosenLease ? {lease:chosenLease.id} : {target:$('destination').value};
  const need = $('needs').value.split(',').map(s => s.trim()).filter(Boolean);
  if (reviewedSecrets !== JSON.stringify(secretPolicy())) {
    configureSecrets();
    $('compose-info').textContent = 'Provider secret settings changed. Review the selection before submitting again.';
    return;
  }
  if (secretPolicy()) {
    if (!need.includes('cap:provider_secrets')) need.push('cap:provider_secrets');
    const names = Array.from($('secret-options').querySelectorAll('input:checked:enabled'), el => el.value);
    if (names.length) args.secret = names;
  }
  if (!chosenLease && need.length) args.need = need;
  if (operation === 'run' && !$('retry-preempted').disabled && $('retry-preempted').value === 'once') args.retry_preempted = true;
  if (!chosenLease && $('input-mode').value === 'none') args.no_source = true;
  if (operation === 'run' && $('input-mode').value === 'files') {
    const input = $('file-patterns');
    args.files = input.value.split(/\r?\n/).map(s => s.trim()).filter(Boolean);
    if (!args.files.length || args.files.length > 512) {
      input.setCustomValidity('Enter between 1 and 512 paths or globs.');
      input.reportValidity();
      return;
    }
    if ($('files-policy').value === 'provider') args.dirty = true;
  }
  if (operation === 'session') {
    if ($('dispatch').disabled || shareReview !== sharingOptions().revision) return;
    const key = $('share-device').value;
    if (key && !$('share-device').disabled) args.share = [key];
  }
  const ports = $('ports');
  if (operation === 'session' && !ports.disabled && ports.value.trim()) {
    const local = new Set();
    args.port = ports.value.split(',').map(s => s.trim());
    for (const spec of args.port) {
      const parts = spec.split(':');
      const valid = parts.length <= 2 && parts.every(p => /^\d+$/.test(p) && +p > 0 && +p <= 65535);
      if (!valid || local.has(+parts[0])) {
        ports.setCustomValidity(valid ? 'Each local port can appear only once.' :
          'Use port numbers from 1 to 65535, for example 8080:3000.');
        ports.reportValidity();
        return;
      }
      local.add(+parts[0]);
    }
  }
  if (!$('shell-field').hidden) args.command = [$('shell').value];
  const seconds = $('duration').value.trim();
  const durationKey = ['lease','session'].includes(operation) ? 'ttl' : 'timeout';
  if (seconds && operation !== 'release') args[durationKey] = seconds;
  $('composer').close();
  trackSubmission(operation, args);
};

function trackSubmission(operation, args) {
  const key = crypto.randomUUID().replaceAll('-', '');
  const path = '/v1/requests/' + key;
  const card = node('div', null, 'panel submission');
  const message = node('span', 'Submitting…');
  const retry = actionButton('Check again', () => check(!acknowledged));
  const inspect = actionButton('View run', () => openRun(run));
  const stop = actionButton('Cancel request', async () => {
    stop.disabled = true;
    try {
      await request(path + '/cancel', 'POST');
    } catch { /* Check the receipt before displaying the outcome. */ }
    if (!closed) check(false);
  });
  const dismiss = actionButton('Dismiss', () => {
    closed = true;
    clearTimeout(timer);
    card.remove();
  });
  let timer, run, acknowledged = false, closed = false, sequence = 0;
  retry.hidden = inspect.hidden = stop.hidden = dismiss.hidden = true;
  card.append(message, retry, inspect, stop, dismiss);
  $('submissions').prepend(card);
  async function check(send) {
    const current = ++sequence;
    clearTimeout(timer);
    retry.hidden = true;
    try {
      const reply = send ? await request(path, 'POST', {'Content-Type':'application/json'},
        JSON.stringify({operation, arguments:args})) : await request(path);
      if (current !== sequence || closed) return;
      if ([400,403,409,413].includes(reply.status)) {
        message.textContent = 'Request refused. Check your options and console permissions.';
        stop.hidden = true;
        dismiss.hidden = false;
        return;
      }
      if (!reply.ok) throw new Error();
      const receipt = await reply.json();
      if (current !== sequence || closed) return;
      if (receipt.id !== key || receipt.operation !== operation) throw new Error();
      acknowledged = true;
      run = receipt.run;
      inspect.hidden = !run;
      const pending = receipt.state === 'running';
      stop.hidden = !pending || operation === 'release';
      stop.disabled = receipt.cancellation_requested;
      dismiss.hidden = pending;
      const status = pending ? (receipt.cancellation_requested ? 'Stopping' : 'In progress') :
        receipt.state === 'unknown' ? 'Outcome unknown. Check the queue before starting another request.' :
        receipt.exit === 0 ? 'Completed' : receipt.error || 'Exit ' + receipt.exit;
      message.textContent = [verbs[operation], receipt.lease || args.target, receipt.retry_of && 'Retry of ' + receipt.retry_of, status].filter(Boolean).join(' · ');
      if (pending) timer = setTimeout(() => check(false), 1200);
    } catch {
      if (closed || current !== sequence) return;
      message.textContent = 'Unable to confirm request ' + key + '. Check again with the same ID.';
      retry.hidden = false;
      stop.hidden = true;
    }
  }
  check(true);
}

// A login queue grant is independent of setup, controls and submission.
// Only a fresh review can expose a change. Never retry a lost POST.
function openLoginQueue() {
  const dialog = $('queue-dialog'), note = $('queue-note'), info = $('queue-info');
  const install = $('queue-install'), remove = $('queue-remove'), refresh = $('queue-refresh');
  const details = $('queue-definition');
  let busy = false;
  function reset() {
    install.hidden = remove.hidden = details.hidden = true;
    details.open = false;
    details.querySelector('pre').textContent = '';
    info.replaceChildren();
    install.onclick = remove.onclick = null;
  }
  async function review(action, revision) {
    if (busy) return;
    busy = refresh.disabled = $('queue-close').disabled = true;
    reset();
    note.textContent = action ? 'Waiting for the service manager…' : 'Checking this computer…';
    let receipt = '';
    try {
      if (action) {
        const reply = await request('/v1/login-queue/' + action, 'POST', {'If-Match':'"' + revision + '"'});
        if (reply.status === 409) {
          note.textContent = 'The settings or queue changed. Review again before continuing.';
          return;
        }
        if (!reply.ok || (await reply.json()).installed !== (action === 'install')) throw new Error();
        receipt = action === 'install' ? 'Login queue verified. ' : 'Removed from login. ';
      }
      const response = await request('/v1/login-queue');
      if (!response.ok) throw new Error();
      const view = await response.json();
      if (view.version !== 1 || !/^[a-f0-9]{64}$/.test(view.revision)) throw new Error();
      const field = (label,value) => info.append(node('dt', label),node('dd', value));
      field('Definition', view.installed ? 'Installed' : 'Absent');
      field('Queue', view.pid ? 'Running · PID ' + view.pid : 'Stopped');
      field('Local target', view.target || 'None selected');
      field('Worker', view.program);
      field('Config', view.config);
      field('State', view.state);
      field('Service file', view.file);
      details.querySelector('pre').textContent = view.definition;
      details.hidden = false;
      const reasons = {
        local_target:'Add a local target in Workspace setup. With multiple local targets, name one here.',
        missing_worker:'The app needs xtd beside xt. Check your installation.',
        translocated:'Move Crosstown to Applications and reopen it before installing.',
        on_demand:'An on-demand queue is running. When idle, use xt daemon stop in this workspace, then review again.',
        foreground:'A persistent queue is already running outside this registration. Check its owner first.',
        busy:'This queue has active or waiting clients. Review again when idle.'
      };
      let next = 'Starting the queue now also registers it for future logins. Check the paths above first.';
      if (view.installed) next = view.pid ?
        'Removal stops an idle queue and keeps your settings, shims and history.' :
        'The service file exists. Start now asks the system to activate it. Removal keeps your settings and history.';
      note.textContent = receipt + (reasons[view.reason] || next);
      install.textContent = view.installed ? 'Start now' : 'Start at login';
      for (const [button, change] of [[install,'install'],[remove,'remove']]) {
        button.hidden = !view.actions.includes(change);
        button.onclick = () => review(change, view.revision);
      }
    } catch {
      reset();
      note.textContent = receipt + (action && !receipt ?
        'Change unconfirmed. Review again before retrying. A service file may already exist.' :
        'Unable to check this queue. Check the config and any existing service file with xt setup xtd --print.');
    } finally {
      busy = refresh.disabled = $('queue-close').disabled = false;
    }
  }
  dialog.oncancel = event => { if (busy) event.preventDefault(); };
  $('queue-close').onclick = () => { if (!busy) dialog.close(); };
  dialog.onclose = reset;
  refresh.onclick = () => review();
  dialog.showModal();
  review();
}
$('review-queue').onclick = openLoginQueue;
