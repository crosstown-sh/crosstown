'use strict';
// The bundled catalogue supplies data only. Field keys and permitted values
// are checked again by the shared connection writer on preview and apply.
// Connections is the only way to add a target. It opens inside the normal
// workspace frame, and configured targets live in the Targets panel.
(() => {
  const panel = $('connections'), nav = $('connections-nav'), query = $('library-query');
  const dialog = $('connect-dialog'), form = $('connect-form'), fields = $('connect-fields');
  const submit = $('connect-submit'), close = $('connect-close'), edit = $('connect-edit');
  let managing, builtin;
  let services, loading = false, category = '', signature, opened = false, review, saving = false;
  // Ways to add a target that the catalogue does not describe. They post the
  // same reviewed requests as `xt add`, through the same preview and apply.
  const builtins = [
    {id:'paired', title:'Paired worker', category:'Advanced', route:'Direct worker', source:'direct',
      summary:'Run on another computer you paired under Devices, over pinned TLS.'},
    {id:'ssh-import', title:'Find SSH hosts', category:'Machines', route:'SSH config', source:'aliases',
      summary:'Check the hosts in ~/.ssh/config with your SSH login and add the ones you choose.'},
    // The Tailscale card opens this. It has no card of its own.
    {id:'tailnet-find', title:'Tailscale', category:'Networks', route:'Tailscale', source:'tailnet', hidden:true,
      summary:'Crosstown reads your tailnet, checks each machine with your SSH login and adds only the ones you choose.'},
    {id:'toml', title:'Target TOML', category:'Advanced', route:'TOML', source:'template',
      summary:'Write the target and provider tables yourself for anything the library lacks.'}
  ].map(s => ({...s, kind:'builtin', builtin:true, fields:[]}));
  function button(label, onClick, cls) {
    const b = node('button',label,cls);
    b.type = 'button';
    b.onclick = onClick;
    return b;
  }
  function browse(show) {
    panel.hidden = !show;
    $('workspace').classList.toggle('browsing',show);
    nav.setAttribute('aria-pressed',String(show));
    document.title = 'Crosstown · ' + (show ? 'Connections' : 'Activity');
    if (!show) return;
    $('library-title').focus({preventScroll:true});
    panel.scrollTop = 0;
    if (services) render();
    else load();
  }
  // Open Connections, optionally with one service's form already open.
  window.openConnections = choice => {
    browse(true);
    if (!choice) return query.focus({preventScroll:true});
    const open = () => {
      const s = services?.find(v => v.id === choice);
      if (s && !dialog.open) setup(s);
    };
    if (services) open();
    else pendingChoice = open;
  };
  let pendingChoice = null;
  // Open the machine finder, with these hosts chosen if they check out.
  let picked = null;
  window.openFinder = (source, hosts) => {
    picked = hosts || null;
    window.openConnections(source === 'tailnet' ? 'tailnet-find' : 'ssh-import');
  };
  nav.onclick = () => browse(panel.hidden);
  for (const id of ['tabs','by-target','by-caller','find']) {
    $(id).addEventListener(id === 'find' ? 'focus' : 'click',() => browse(false));
  }
  $('add-target').onclick = () => { if (latest.onboard) window.openConnections(); };
  $('first-add').onclick = () => { if (latest.onboard) window.openConnections('local'); };
  $('first-browse').onclick = () => window.openConnections();
  $('library-targets').onclick = () => {
    showSection('targets');
    $('fleet').scrollIntoView({block:'start'});
  };
  query.oninput = cards;
  async function load() {
    if (loading) return;
    loading = true;
    if (!panel.hidden) $('library-grid').textContent = 'Loading library…';
    try {
      const res = await request('/v1/connections');
      if (!res.ok) throw new Error();
      services = [...(await res.json()).services, ...builtins];
      for (const name of ['',...new Set(services.filter(s => !s.hidden).map(s => s.category))]) {
        const chip = button(name || 'All',() => { category = name; cards(); });
        chip.dataset.category = name;
        $('library-filters').append(chip);
      }
      if (!panel.hidden) render();
      // Target cards name their service once the library is known.
      if (latest) paint(latest);
      pendingChoice?.();
      pendingChoice = null;
    } catch {
      if (!panel.hidden) $('library-grid').replaceChildren(button('Library unavailable · Try again',load));
    } finally { loading = false; }
  }
  function mark(s) {
    const initials = s.title.split(/[\s-]+/).map(w => w[0]).join('');
    const text = (initials.length > 1 ? initials : s.title).slice(0,2).toUpperCase();
    return node('span',text,'service-mark mark-' + s.kind);
  }
  function cards() {
    if (!services) return;
    for (const b of $('library-filters').children) {
      b.setAttribute('aria-pressed',String(b.dataset.category === category));
    }
    const q = query.value.trim().toLowerCase();
    const shown = services.filter(s => !s.hidden);
    const matches = shown.filter(s => (!category || s.category === category) &&
      [s.id,s.title,s.route,s.category].some(v => v.toLowerCase().includes(q)));
    $('library-size').textContent = matches.length + ' / ' + shown.length;
    $('library-grid').replaceChildren(...matches.map(s => {
      const card = button('',() => setup(s),'service-card');
      card.dataset.service = s.id;
      card.setAttribute('aria-label',(latest.onboard ? 'Set up ' : 'View ') + s.title);
      const heading = node('span',null,'library-row');
      const used = !s.builtin && latest.targets.some(t => t.catalog === s.id);
      heading.append(mark(s),node('strong',s.title),node('span',used ? '✓' : '↗',used ? 'configured-mark' : ''));
      card.append(heading,node('span',s.summary,'service-summary'),node('span',s.route,'service-route'));
      return card;
    }));
    if (!matches.length) $('library-grid').append(button('No matches · Clear filters',() => {
      query.value = category = '';
      cards();
      query.focus();
    }));
  }
  function refresh(t) {
    const b = t.billing_review;
    control = {action:'refresh-usage',id:t.name,revision:b.revision,billing:b};
    $('control-title').textContent = 'Refresh usage for ' + t.name + '?';
    $('effect').textContent = [b.pool,b.month + ' UTC','Account ' + b.account,b.origin || b.source].join(' · ') +
      '\nRead this bill using local credentials. Configured credential helpers may run. No machines will start or stop. Holds stay in place.';
    $('apply').hidden = false;
    $('apply').classList.remove('danger');
    $('apply').textContent = 'Refresh usage';
    $('ack').textContent = '';
    $('back').textContent = 'Go back';
    $('confirm').showModal();
  }
  function testConnection(t,from) {
    const test = t.connection_test;
    control = {action:'test-connection',id:t.name,revision:test.revision};
    $('control-title').textContent = 'Test connection to ' + t.name + '?';
    const effect = $('effect');
    if (test.inventory) probeEffect({...t,probe:test});
    else {
      const destination = [t.provider,test.origin].filter(Boolean).join(' · ');
      effect.replaceChildren(node('p',test.scope + ' · ' + destination),
        node('p','Crosstown may run configured credential helpers and adapters. It will request information only. No builds, rentals or billing changes.'));
    }
    const offers = t.management?.setup.fields.offer;
    if (offers) offerReview(effect,offers.split('|'));
    if (from) effect.prepend(node('p','Requested by ' + from,'eyebrow'));
    $('apply').hidden = false;
    $('apply').classList.remove('danger');
    $('apply').textContent = 'Test connection';
    $('ack').textContent = '';
    $('back').textContent = 'Go back';
    $('confirm').showModal();
  }
  // The console only provides the generated file and a verified GitHub
  // destination. The member decides what to install and commit.
  const runnerDialog = $('runner-dialog');
  $('runner-close').onclick = () => runnerDialog.close();
  runnerDialog.onclose = () => {
    for (const link of $('runner-steps').querySelectorAll('a[download]')) URL.revokeObjectURL(link.href);
    $('runner-steps').replaceChildren();
  };
  function runnerSetup(t,service) {
    const f = t.management.setup.fields, steps = $('runner-steps');
    $('runner-title').textContent = 'Set up ' + t.name;
    steps.replaceChildren(node('p',f.repo + ' · ' + f.branch + ' · ' + f.runs_on,'code'));
    if (service.guidance) steps.append(node('p',service.guidance));
    if (t.app_review) {
      steps.append(node('h3','Connect your project App'),
        node('p','Use your GitHub App ' + f.client_id + ' with read and write access to Actions and Contents and read access to Metadata. Store the PEM once in your system keychain from a trusted terminal. This replaces the key for this client ID.'),
        node('pre','xt setup github --target ' + t.name + ' --store-key < /private/path/to/app.pem'),
        node('p','Verify the App using the keychain and api.github.com. Follow the returned link and select only ' + f.repo + '.'));
      const status = node('div');
      status.setAttribute('role','status');
      const find = button('Find installation link',async () => {
        find.disabled = true;
        status.textContent = 'Checking App identity…';
        try {
          const r = await request('/v1/targets/' + encodeURIComponent(t.name) + '/app-installation','POST',{'If-Match': JSON.stringify(t.app_review)});
          if (r.status === 409) {
            status.textContent = 'Settings changed. Reopen setup to see the latest project.';
            return;
          }
          if (!r.ok) throw new Error();
          const data = await r.json();
          if (data.target !== t.name || typeof data.slug !== 'string' || !/^[a-zA-Z0-9-]+$/.test(data.slug)) throw new Error();
          const go = node('a','Install ' + data.slug + ' on GitHub ↗','login-link');
          go.href = 'https://github.com/apps/' + data.slug + '/installations/new';
          go.target = '_blank';
          go.rel = 'noopener noreferrer';
          status.replaceChildren(go);
        } catch {
          status.textContent = 'Could not verify the App. Check the client ID, signing key and GitHub access.';
        } finally { find.disabled = false; }
      });
      steps.append(find,status);
    }
    steps.append(node('h3','Check the workflow'),
      node('p','Compare the generated file with .github/workflows/xt.yml in ' + f.repo + '. Merge it through your usual review on the default branch and ' + f.branch + ' if different. Nothing is uploaded by this window.'));
    const file = node('div');
    file.setAttribute('role','status');
    const show = button('View workflow', async () => {
      show.disabled = true;
      try {
        const r = await request('/v1/onboarding/github-workflow');
        if (!r.ok) throw new Error();
        const data = await r.json();
        if (!file.isConnected) return;
        const contents = node('pre',data.contents);
        contents.tabIndex = 0;
        const download = node('a','Download xt.yml','login-link');
        download.download = 'xt.yml';
        download.href = URL.createObjectURL(new Blob([data.contents],{type:'text/yaml'}));
        file.replaceChildren(contents,node('span','SHA-256 · ' + data.sha256,'sub code'),download);
        show.hidden = true;
        download.focus();
      } catch {
        file.textContent = 'Run xt setup github to print the workflow.';
        show.disabled = false;
      }
    });
    steps.append(show,file,node('h3','Test the connection'),
      node('p','Check the private repository and workflow. This does not run a build or verify availability of the runner.'));
    if (t.connection_test) steps.append(button('Test connection',() => {runnerDialog.close();testConnection(t);}));
    runnerDialog.showModal();
  }
  function placementText(slots,automatic) {
    return count(slots,'slot') + ' · ' + (automatic ? 'Automatic placement' : 'Excluded from automatic placement');
  }
  function reviewPlacement(box,slots,automatic,overflow,local) {
    box.append(node('p',placementText(slots,automatic)));
    if (automatic && !local) box.append(node('p','Runs without a named target can use this connection and send project files to it.','warn'));
    if (overflow) box.append(node('p','Worker overflow is on for this target. Eligible commands can send source to this destination.','warn'));
  }
  const serviceOf = t => services?.find(s => s.id === t.catalog && s.kind === t.kind);
  // Connection details join the target's card in the Targets panel, so each
  // target appears once, with its capacity, setup and checks together.
  window.connectionDetails = (item,t) => {
    const service = serviceOf(t);
    const label = service ? [service.title,service.route].filter((x,i,a) => a.indexOf(x) === i).join(' · ') : null;
    const line = [label, typeof t.auto === 'boolean' ? placementText(t.slots,t.auto) : null].filter(Boolean).join(' · ');
    if (line) item.append(node('span',line,'sub connection-line'));
    if (t.kind === 'local' && t.management) ownerReview(item,t.management.setup.fields);
    if (t.management?.setup.fields.host_keys) {
      const f = t.management.setup.fields;
      item.append(node('span',[f.host_keys === 'provider' ? 'Provider SSH keys' : 'Known hosts',
        f.watchdog === 'required' ? 'Watchdog required' : 'Watchdog off',
        f.warm === 'one-slot' ? 'Warm pool configured' : 'Fresh machines'].join(' · '),'sub'));
    }
    if (t.overflow) {
      const routes = t.overflow.selected ? t.overflow.classes.join(', ') || 'No matching classes' : 'Off';
      item.append(node('span','Worker overflow · ' + routes,'sub'));
    }
    const last = t.last_check;
    if (last) {
      const date = new Date(last.checked_at*1000).toLocaleString();
      item.append(node('span',(last.passed ? 'Connection passed' : 'Connection failed') + ' · ' + last.scope + ' · ' + date,
        'sub ' + (last.passed ? 'connection-ok' : 'connection-failed')));
      if (last.offer_available?.length) item.append(node('span',offerCapacity(last),'sub'));
      if (!last.passed) item.append(node('span',last.hint,'sub'));
    }
    if (service?.kind === 'github' && t.management) {
      const f = t.management.setup.fields;
      item.append(node('span',f.repo + ' · ' + f.runs_on,'sub'));
    }
    const pool = t.management?.pool;
    if (pool?.peers.length) item.append(node('span','Shares ' + pool.provider + ' with ' + pool.peers.join(', '),'sub'));
    if (t.billing_review) {
      const {pool:account,source} = t.billing_review;
      const b = latest.spending?.[source]?.[account];
      if (b) item.append(node('span',source === 'oracle' ?
        b.currency + ' ' + b.remaining.toFixed(2) + ' of ' + b.budget.toFixed(2) + ' left · ' + b.source :
        b.available.toFixed(2) + ' of ' + b.limit + ' minutes left · ' + b.source,'sub'));
    }
  };
  window.connectionActions = (t,add) => {
    const service = serviceOf(t);
    const goal = 'test, edit or disconnect connections';
    if (service?.kind === 'github' && t.management) {
      add('Runner setup','Runner setup for ' + t.name,'runner',true,'connections',goal,() => runnerSetup(t,service));
    }
    // Without --connections, only library connections offer these, disabled.
    if (latest.connections ? t.connection_test : !!service) {
      add('Test connection','Test connection to ' + t.name,'test',latest.connections,'connections',goal,() => testConnection(t));
    }
    if (latest.connections && t.management?.pool && service) {
      add('Reuse provider','Reuse provider from ' + t.name,'reuse',true,'connections',goal,() => manage(t,'reuse'));
    }
    if (service && (latest.connections ? t.management : true)) {
      if (service.fields.length) add('Edit','Edit connection ' + t.name,'edit',latest.connections,'connections',goal,() => manage(t,'edit'));
      add('Disconnect','Disconnect connection ' + t.name,'disconnect',latest.connections,'connections',goal,() => manage(t,'disconnect'));
    }
    if (t.billing_review) add('Refresh usage','Refresh usage for ' + t.name,'usage',true,'billing','refresh usage',() => refresh(t));
  };
  function manage(target,action,proposal) {
    const {setup:saved,revision,pool} = target.management;
    const service = services.find(s => s.id === saved.service);
    if (!service) return;
    const base = action === 'reuse' ? pool.defaults : saved.fields;
    const values = {...base,...proposal?.change.fields};
    setup(service,proposal,{saved,revision,action,values,base,pool});
  }
  const asks = {edit:'edit',disconnect:'disconnect',reuse:'reuse the provider of'};
  function render() {
    const requests = latest.connection_requests || [];
    $('connection-requests').replaceChildren(...requests.flatMap(p => {
      const s = services.find(v => v.id === p.setup.service);
      return s ? [button('Open request · ' + p.from + ' wants to add ' + p.setup.name + ' (' + s.title + ')',() => setup(s,p),'proposal')] : [];
    }));
    for (const p of latest.check_requests || []) {
      const t = latest.targets.find(t => t.name === p.target);
      if (t?.connection_test) $('connection-requests').append(button('Open request · ' + p.from + ' wants to test ' + p.target,
        () => testConnection(t,p.from),'proposal'));
    }
    for (const p of latest.manage_requests || []) {
      const t = latest.targets.find(t => t.name === p.target);
      if (t?.management) $('connection-requests').append(button('Open request · ' + p.from + ' wants to ' + (asks[p.change.action] || p.change.action) + ' ' + p.target,
        () => manage(t,p.change.action,p),'proposal'));
    }
    const n = latest.targets.length;
    $('library-targets').hidden = !n;
    $('library-targets').textContent = (n === 1 ? 'Your target is' : 'Your ' + n + ' targets are') + ' under Targets ↓';
    cards();
  }
  window.connectionsUpdated = snapshot => {
    nav.hidden = false;
    tailnetUpdated(snapshot);
    if (!services && !loading) load();
    const n = (snapshot.connection_requests?.length || 0) + (snapshot.check_requests?.length || 0) + (snapshot.manage_requests?.length || 0);
    $('connection-count').textContent = n ? n + ' new' : snapshot.targets.length;
    $('library-tip').textContent = snapshot.onboard ? 'Choose a service to add a target. You check every setting before it is saved. Your targets are listed under Targets.' :
      'Browse the services Crosstown can use. Your targets are listed under Targets.';
    $('library-unlock').hidden = !!snapshot.onboard;
    $('library-unlock').textContent = snapshot.onboard ? '' : howTo('onboard','add targets');
    if (!opened && (['connections','tailnet'].includes(initialRun) || snapshot.connections || snapshot.billing)) {
      opened = true;
      if (initialRun === 'tailnet' && snapshot.onboard && snapshot.tailnet) window.openFinder('tailnet');
      else browse(true);
    }
    if (panel.hidden || !services) return;
    const next = JSON.stringify([snapshot.targets.map(t => [t.name,t.catalog]),
      snapshot.check_requests,snapshot.manage_requests,snapshot.connection_requests,snapshot.onboard]);
    if (next !== signature) render();
    signature = next;
  };
  // The workspace reads the tailnet every few minutes without SSH. It shows
  // how many machines it found and opens the finder, which checks them.
  let firstSeen = null, firstLoading = false;
  $('first-tailnet-add').onclick = () => {
    const hosts = Array.from($('first-machines').querySelectorAll('input:checked'), c => c.value);
    window.openFinder('tailnet', hosts);
  };
  const openTailnet = () => latest.onboard ? window.openFinder('tailnet') : window.openConnections();
  $('tailnet-next').onclick = openTailnet;
  $('library-tailnet').onclick = openTailnet;
  function tailnetUpdated(snapshot) {
    const t = snapshot.tailnet, first = !snapshot.targets.length;
    const box = $('first-tailnet');
    box.hidden = !first || !(t?.found > 0) || !!snapshot.demo;
    $('first').classList.toggle('with-tailnet', !box.hidden);
    $('tailnet-notice').hidden = first || !(t?.new > 0);
    if (t?.new > 0) $('tailnet-next').textContent = count(t.new,'new machine') + ' on your tailnet →';
    $('library-tailnet').hidden = !t || !snapshot.onboard;
    if (t) $('library-tailnet').textContent = 'Find machines on your tailnet' + (t.new ? ' · ' + t.new + ' new' : '') + ' →';
    if (box.hidden) return;
    $('first-tailnet-title').textContent = 'Crosstown found ' + count(t.found,'machine') + ' on your tailnet. Add ' + (t.found === 1 ? 'it' : 'them') + '?';
    gate($('first-tailnet-add'), snapshot.onboard, $('first-tailnet-unlock'), 'onboard', 'add them');
    if (!snapshot.onboard) {
      $('first-tailnet-status').textContent = '';
      $('first-machines').hidden = true;
      return;
    }
    if (firstSeen !== t.found && !firstLoading) loadFirst(t.found);
  }
  // List names only. Checking each machine waits until the member asks.
  async function loadFirst(found) {
    firstLoading = true;
    const status = $('first-tailnet-status'), list = $('first-machines');
    try {
      const res = await request('/v1/onboarding/machines','POST',{'Content-Type':'application/json'},
        JSON.stringify({source:'tailnet',check:false}));
      const data = await res.json().catch(() => ({}));
      if (!res.ok) throw Error(data.error || 'Could not read your tailnet.');
      firstSeen = found;
      const rows = data.machines.filter(m => !m.skip && !m.configured);
      list.replaceChildren(...rows.map(m => {
        const label = node('label'), input = node('input');
        input.type = 'checkbox';
        input.value = m.host;
        input.checked = !!m.suggested?.selected;
        label.append(input, node('span',m.device),
          node('span',[m.os === 'macos' ? 'macOS' : 'Linux', m.tailscale_ssh && 'Tailscale SSH',
            m.suggested?.tags.join(', ')].filter(Boolean).join(' · '),'sub'));
        return label;
      }));
      list.hidden = !rows.length;
      status.textContent = data.machines.some(m => m.suggested?.selected) ? 'Machines tagged ' + data.select_tag + ' are selected.' :
        'Choose machines, then check them with your SSH login.';
    } catch (e) {
      list.hidden = true;
      status.textContent = e.message || 'Could not read your tailnet.';
    } finally { firstLoading = false; }
  }
  if (latest) window.connectionsUpdated(latest);

  // Fields for the built-in methods, in the same form as catalogue services.
  function plain(key, label, value, extra = {}) {
    const wrap = node('label',label);
    const input = node(extra.multiline ? 'textarea' : extra.choices ? 'select' : 'input');
    input.name = key;
    if (extra.choices) for (const [v,text] of extra.choices) input.append(new Option(text,v));
    else {
      input.placeholder = extra.placeholder || '';
      input.spellcheck = false;
      if (extra.number) { input.type = 'number'; input.min = 1; input.max = 65536; input.step = '1'; }
      if (extra.multiline) input.rows = extra.rows || 5;
      else input.maxLength = key === 'name' ? 180 : 512;
    }
    input.required = !!extra.required;
    // A list keeps its first choice unless a value is given.
    if (!extra.choices || value) input.value = value ?? '';
    wrap.append(input);
    fields.append(wrap);
    return input;
  }
  function shared(placement) {
    plain('slots','Concurrent slots (optional)','',{number:true,placeholder:'Target default'});
    plain('placement','Placement',placement,{choices:[['default','Use the target’s setting'],['automatic','Automatic'],['explicit','Named runs only']]});
    plain('tags','Target tags (optional, comma-separated)','',{placeholder:'render, sdk=16.10'});
  }
  const problems = {
    unreachable:'Unreachable. Check that it is on and that ssh reaches it from a terminal.',
    timed_out:'No answer within 10 seconds. Check that it is awake. Tailscale SSH check mode needs one ssh login from a terminal first.',
    auth_refused:'Login refused. Check your SSH user and key, or turn on Tailscale SSH for this device.',
    host_key_unknown:'Unknown host key. Connect once with ssh from a terminal and check the key.',
    host_key_changed:'The host key changed since you last connected. Find out why before you trust it.',
    host_key_mismatch:'It presented a host key that your tailnet did not publish. Crosstown refused to connect.',
    unsupported:'Crosstown runs on 64-bit Linux and macOS.'
  };
  const skips = {offline:'offline', shared:'shared from another tailnet'};
  function machineFacts(m) {
    const c = m.check || {};
    return [c.platform || (m.os === 'macos' ? 'macOS' : m.os), c.cpus && count(c.cpus,'core'),
      c.memory_bytes && Math.round(c.memory_bytes / 1073741824) + ' GiB', m.tailscale_ssh && 'Tailscale SSH'].filter(Boolean).join(' · ');
  }
  // Every machine is checked with the member's own SSH login. Nothing is
  // installed and no project files are sent. The review lists every target.
  function machineList(s) {
    const box = node('div',null,'destinations machine-finder');
    const status = node('span','','sub');
    status.setAttribute('role','status');
    const list = node('div',null,'machine-choices');
    list.hidden = true;
    box.append(node('strong',s.source === 'tailnet' ? 'Machines on your tailnet' : 'Hosts in ~/.ssh/config'),status,list);
    const card = s.source === 'tailnet' && services.find(v => v.finder === 'tailnet');
    if (card) {
      const manual = node('button','Enter a tailnet name instead','link-button');
      manual.type = 'button';
      manual.onclick = () => {
        byName = true;
        setup(card);
      };
      box.append(manual);
    }
    fields.append(box);
    const chosen = picked;
    picked = null;
    if (!latest.onboard) {
      status.textContent = 'Finding machines needs setup access.';
      return;
    }
    status.textContent = (s.source === 'tailnet' ? 'Reading your tailnet and checking' : 'Checking') + ' each machine with your SSH login…';
    (async () => {
      try {
        const res = await request('/v1/onboarding/machines','POST',{'Content-Type':'application/json'},
          JSON.stringify({source:s.source,check:true}));
        const data = await res.json().catch(() => ({}));
        if (!box.isConnected) return;
        if (!res.ok) {
          status.textContent = data.error || 'Could not find machines. Try again.';
          return;
        }
        renderMachines(data,list,status,chosen);
      } catch {
        if (box.isConnected) status.textContent = 'Could not find machines. Try again.';
      }
    })();
  }
  function renderMachines(data, list, status, chosen) {
    const place = data.source === 'tailnet' ? 'on your tailnet' : 'in ~/.ssh/config';
    status.textContent = 'Found ' + count(data.found,data.source === 'tailnet' ? 'machine' : 'host') + ' ' + place +
      (data.found ? ', ' + data.new + ' new.' : '.');
    const skipped = [];
    for (const m of data.machines) {
      const row = node('div',null,'machine');
      if (m.configured) {
        row.append(node('span','✓ ' + m.device + ' · added as ' + m.configured,'sub'));
        list.append(row);
        continue;
      }
      if (m.skip) {
        skipped.push(m.device + ' · ' + (skips[m.skip] || m.os));
        continue;
      }
      const c = m.check || {}, ok = c.status === 'reachable';
      const label = node('label'), box = node('input');
      box.type = 'checkbox';
      box.value = m.host;
      box.disabled = !ok;
      box.checked = ok && (chosen ? chosen.includes(m.host) : !!m.suggested?.selected);
      const facts = machineFacts(m);
      label.append(box,node('span',m.device + (facts ? ' · ' + facts : '')));
      row.append(label);
      if (ok) {
        const options = node('div',null,'machine-options');
        const name = node('input'), slots = node('input');
        name.value = m.suggested.name;
        name.maxLength = 64;
        name.spellcheck = false;
        name.setAttribute('aria-label','Target name for ' + m.device);
        slots.type = 'number';
        slots.min = 1;
        slots.max = 65536;
        slots.step = '1';
        slots.value = m.suggested.slots;
        slots.setAttribute('aria-label','Slots for ' + m.device);
        const nameLabel = node('label','Target name'), slotLabel = node('label','Slots');
        nameLabel.append(name);
        slotLabel.append(slots);
        options.append(nameLabel,slotLabel);
        if (m.suggested.tags.length) options.append(node('span','Tags · ' + m.suggested.tags.join(', '),'sub'));
        if (c.worker !== 'available') options.append(node('span','This installation has no matching xtd for ' + c.platform + ' yet.','sub'));
        row.append(options);
        row.machine = {host:m.host,platform:c.platform,work_dir:m.suggested.work_dir,tags:m.suggested.tags,name,slots,box};
      } else row.append(node('span',problems[c.status] || 'Not checked.','sub warn'));
      list.append(row);
    }
    if (skipped.length) {
      const more = node('details');
      more.append(node('summary','Skipped · ' + skipped.length),...skipped.map(t => node('div',t,'sub')));
      list.append(more);
    }
    list.hidden = !list.children.length;
  }
  function builtinFields(s) {
    if (s.source === 'direct') {
      plain('name','Target name','',{required:true,placeholder:'builder'});
      const roster = latest.roster;
      const keys = roster.status === 'trusted' ? roster.devices.filter(k => k !== roster.device) : [];
      const device = plain('worker_device','Worker device','',{choices:keys.map(k => [k,k.slice(0,12) + '…' + k.slice(-12)])});
      device.required = true;
      const key = node('span',device.value || 'Pair another device under Devices first. Use xt pair or xt ui --pairing.','sub code');
      key.id = 'paired-key';
      key.setAttribute('aria-live','polite');
      device.closest('label').append(key);
      device.onchange = () => { key.textContent = device.value; };
      const route = plain('route','First connection','address',{choices:[['address','Use a specific address'],['discover','Find this worker on the LAN']]});
      const address = plain('host','Private address and port','',{placeholder:'192.168.1.23:45000'});
      const discovery = node('p','Start the worker with xtd peer --discover and a private IPv4 listener. Crosstown checks the signed reply against the selected key each time it connects.','field-note');
      discovery.id = 'paired-discovery';
      fields.append(discovery);
      const update = () => {
        const discover = route.value === 'discover';
        address.closest('label').hidden = discover;
        address.required = !discover;
        discovery.hidden = !discover;
      };
      route.onchange = update;
      update();
      plain('fallbacks','Fallbacks (optional, in order)','',{placeholder:'192.168.1.24:45000, relay://192.168.1.42:45000'});
      plain('work_dir','Worker directory','',{required:true,placeholder:'/srv/xt'});
      fields.append(node('p','Compare the full key with xtd peer. Put relay://IP:PORT last. Saving won’t connect.','field-note'));
      shared('explicit');
      return !!keys.length;
    }
    if (s.source === 'aliases' || s.source === 'tailnet') {
      machineList(s);
      plain('work_dir','Remote directory (optional)','',{placeholder:'~/' + '.local/share/crosstown/work on each machine'});
      const auto = node('label',null,'switch'), input = node('input');
      input.type = 'checkbox';
      input.name = 'auto';
      auto.append(input,node('span','Use these automatically'));
      fields.append(auto);
      fields.append(node('p','Without the switch, a run uses these machines only when it names them. Saving won’t connect, install software or send project files.','field-note'));
      return true;
    }
    fields.append(node('p','Use trusted TOML only. These settings can run programs as you. Refer to credentials by name and leave secrets out.','field-note'));
    plain('name','Target name','',{required:true,placeholder:'builder'});
    plain('target','Target TOML, without the table header','',{required:true,multiline:true,
      placeholder:'kind = "github"\nrepo = "owner/private-builds"\nruns_on = "ubuntu-latest"'});
    plain('provider','New shared provider TOML (optional)','',{multiline:true,rows:3,placeholder:'tags = ["region=west"]'});
    fields.append(node('p','For a new provider, set its name in the target’s provider field. Leave the provider empty to reuse an existing one.','field-note'));
    shared('default');
    return true;
  }
  let builtinError = '';
  function builtinBody(s) {
    const value = key => fields.elements.namedItem(key)?.value.trim() ?? '';
    builtinError = '';
    if (s.source === 'aliases' || s.source === 'tailnet') {
      const rows = Array.from(fields.querySelectorAll('.machine'),r => r.machine).filter(m => m?.box.checked);
      if (!rows.length) return null;
      const machines = rows.map(m => ({host:m.host,name:m.name.value.trim(),platform:m.platform,
        work_dir:value('work_dir') || m.work_dir,slots:Number(m.slots.value) || 1,tags:m.tags}));
      if (machines.some(m => !m.work_dir)) {
        builtinError = 'A machine reported no home directory. Enter a remote directory.';
        return null;
      }
      return JSON.stringify({target:{source:'machines',from:s.source,machines},auto:fields.elements.namedItem('auto').checked});
    }
    const target = {source:s.source,name:value('name')};
    if (s.source === 'direct') {
      target.worker_device = value('worker_device');
      target.host = value('route') === 'discover' ? 'discover' : value('host');
      const extra = value('fallbacks');
      if (extra) target.fallbacks = extra.split(',').map(a => a.trim()).filter(Boolean);
    }
    if (s.source === 'template') {
      target.target = fields.elements.namedItem('target').value;
      const provider = fields.elements.namedItem('provider').value;
      if (provider.trim()) target.provider = provider;
    } else target.work_dir = value('work_dir');
    const data = {target, tags:value('tags').split(',').map(t => t.trim()).filter(Boolean)};
    if (value('slots')) data.slots = Number(value('slots'));
    if (value('placement') !== 'default') data.auto = value('placement') === 'automatic';
    return JSON.stringify(data);
  }
  // A built-in method can write anything a target table allows, so its
  // review lists every setting that changes what runs where.
  function targetReview(box,data) {
    box.replaceChildren(node('p','Add ' + count(data.targets.length,'target') + ' to'),node('code',data.config));
    if (data.new_provider) box.append(node('p','New provider · ' + data.new_provider));
    for (const t of data.targets) {
      const item = node('div',null,'item');
      item.append(node('b',t.name), node('div',[t.kind, t.provider === t.kind ? null : t.provider,
        count(t.slots,'slot'), t.auto ? 'Automatic placement' : 'Named runs only'].filter(Boolean).join(' · ')));
      if (t.receives_overflow) item.append(node('div','Worker overflow is on. Eligible intercepted commands can send source here.','warn'));
      ownerReview(item,t);
      if (t.host) item.append(node('div',t.host + ' · ' + t.work_dir,'sub code'));
      for (const address of t.fallbacks || []) item.append(node('div','Fallback · ' + address,'sub code'));
      if (t.kind === 'xtd' && [t.host,...(t.fallbacks || [])].some(a => a === 'discover' || a?.startsWith('discover://'))) {
        item.append(node('div','LAN discovery uses multicast and checks the worker’s signature.','sub'));
      }
      if (t.worker_device) item.append(node('div','Worker public key','eyebrow'), node('code',t.worker_device));
      for (const print of t.host_keys || []) item.append(node('div','Host key from your tailnet · ' + print,'sub code'));
      if (t.toolchains) item.append(node('div','May check installed versions and stage owner-approved tools for explicit jobs','sub'));
      if (t.vm_image) vmImage(item,t.vm_image);
      if (t.worker_vm_image) item.append(node('div','Offline worker VM requested · ' + t.worker_vm_image,'sub code'));
      if (t.container_image) {
        item.append(node('div','Image · ' + t.container_image,'sub code'));
        if (t.image_manifest) item.append(node('div','May download before launch · ' + t.image_manifest,'sub code'));
        if (!Array.isArray(t.egress)) item.append(node('div','Network · engine bridge','sub'));
      }
      if (t.provider_secrets) {
        item.append(node('div','Provider secrets · ' + (t.provider_secrets.allowed.join(', ') || 'none'),'sub'),
                    node('div','Every run · ' + (t.provider_secrets.defaults.join(', ') || 'none'),'sub'));
      }
      if (t.minimum_runtime) item.append(node('div','Minimum runtime · ' + t.minimum_runtime,'sub'));
      if (Array.isArray(t.egress)) item.append(node('div','Outbound hosts · ' + (t.egress.join(', ') || 'none'),'sub'));
      if (t.login) {
        const method = t.login.method === 'oauth' ? 'Browser sign-in' : 'Token on stdin';
        const storage = t.login.storage === 'helper' ? 'custom credential helper' : 'system keychain';
        item.append(node('div',method + ' · ' + t.login.provider + ' · ' + storage,'sub'));
      }
      if (t.adapter_limits) adapterReview(item,t.adapter_limits);
      else if (t.warm) item.append(node('div','Warm pool · ' + t.warm + ' · ' + (t.warm_hours || 'all day') + ' UTC. Start with xt warm ' + t.name + '. Idle time uses minutes.','sub'));
      if (t.included_only) item.append(node('div','Included minutes only','sub'));
      item.append(node('div',t.tags.join(' · '),'sub tags'));
      box.append(item);
    }
    box.append(node('p','Existing entries stay in place. New commands can use these targets as soon as you save.'));
  }

  function offerFields(spec,value) {
    const section = node('div',null,'offer-fields'), list = node('div');
    const hidden = node('input');
    hidden.type = 'hidden';
    hidden.name = spec.key;
    const choices = (value || '').split('|');
    const add = button('Add fallback',() => {
      choices.push('');
      renderOffers(choices.length - 1);
    });
    function renderOffers(focus) {
      const inputs = [];
      const sync = () => {
        hidden.value = choices.join('|');
        for (const input of inputs) {
          input.required = choices.length > 1;
          input.setCustomValidity(input.value.includes('|') ? 'Enter each offer on its own row.' :
            hidden.value.length > 512 ? 'Keep all offers together within 512 characters.' : '');
        }
        add.disabled = choices.some(v => !v.trim()) || hidden.value.length >= 512;
      };
      list.replaceChildren(...choices.map((v,i) => {
        const row = node('div',null,'offer-row'), label = node('label',i ? 'Fallback ' + i : 'First choice');
        const input = node('input');
        inputs.push(input);
        input.value = v;
        input.maxLength = 512;
        input.placeholder = spec.placeholder;
        input.spellcheck = false;
        input.oninput = () => { choices[i] = input.value; sync(); };
        label.append(input);
        row.append(label);
        if (i) {
          const up = button('↑',() => {
            [choices[i-1],choices[i]] = [choices[i],choices[i-1]];
            renderOffers(i-1);
          });
          up.setAttribute('aria-label','Move fallback ' + i + ' up');
          row.append(up);
        }
        if (choices.length > 1) {
          const remove = button('Remove',() => {
            choices.splice(i,1);
            renderOffers(Math.min(i,choices.length-1));
          });
          remove.setAttribute('aria-label',i ? 'Remove fallback ' + i : 'Remove first choice');
          row.append(remove);
        }
        return row;
      }));
      sync();
      if (focus != null) inputs[focus].focus();
    }
    section.append(node('strong',spec.label),node('span',
      'Leave blank for the adapter default. Use public key=value pairs separated by commas. Fallbacks need the same keys, capabilities and rates.','sub'),hidden,list,add);
    fields.append(section);
    renderOffers();
  }
  function offerReview(box,offers) {
    if (!offers?.length) return;
    const list = node('ol',null,'offer-order');
    for (const choice of offers) list.append(node('li',choice));
    box.append(node('p','Provider offers in order'),list);
    if (offers.length > 1) box.append(node('p','Crosstown tries the next offer only after a capacity refusal. Check that all choices have the same capabilities and rates.'));
  }
  function addInput(spec,value) {
    if (spec.format === 'offers') return offerFields(spec,value);
    const label = node('label',spec.label + (spec.member_only ? ' · Member only' : ''));
    const el = node(spec.choices ? 'select' : 'input');
    el.name = spec.key;
    el.required = !spec.optional;
    if (spec.when) {
      const trigger = fields.elements.namedItem(spec.when.key);
      const update = () => { label.hidden = el.disabled = trigger.value !== spec.when.value; };
      trigger.addEventListener('change',update);
      update();
    }
    if (spec.choices) {
      if (!spec.default) el.append(new Option('Choose…',''));
      for (const choice of spec.choices) el.append(new Option(choice,choice));
    } else {
      if (spec.minimum != null) {
        el.type = 'number';
        el.min = spec.minimum;
        el.max = spec.maximum;
        el.step = '1';
      }
      el.placeholder = spec.placeholder || '';
      el.maxLength = spec.key === 'name' ? 64 : 512;
      el.spellcheck = false;
    }
    el.value = value ?? spec.default ?? '';
    if (spec.profiles?.length) {
      const choose = node('select');
      const known = () => spec.profiles.find(p => p.label === el.value);
      // Options after a slash, such as /debug, keep the size's preset.
      const preset = () => spec.profiles.find(p => p.label === el.value.split('/')[0]);
      const hint = node('span',null,'sub');
      for (const profile of spec.profiles) choose.append(new Option(profile.description + ' · ' + profile.label,profile.label));
      choose.append(new Option('Custom label…',''));
      choose.value = known()?.label || '';
      const update = () => {
        el.hidden = !!choose.value;
        const p = preset();
        const rate = fields.elements.namedItem('minute_rate');
        if (rate) rate.placeholder = String(p?.minute_rate ?? 1);
        hint.textContent = p ? [p.label,p.os,p.arch,...p.tags,p.minute_rate ? 'Default ×' + p.minute_rate : ''].filter(Boolean).join(' · ') : 'Custom labels have no preset capabilities.';
      };
      choose.onchange = () => { el.value = choose.value; update(); if (!el.hidden) el.focus(); };
      el.oninput = update;
      label.append(choose);
      el.setAttribute('aria-label','Custom runner label');
      update();
      label.append(el,hint);
    } else label.append(el);
    fields.append(label);
    if (latest.connections && spec.discover) picker(spec.discover);
  }
  // Listing an alias never connects. The separate member action names the
  // exact host. Discard observations when the destination changes.
  function platformLookup(box) {
    const host = fields.elements.namedItem('host');
    const row = node('div',null,'platform-lookup');
    const status = node('span',null,'sub');
    status.setAttribute('role','status');
    const inspect = button('Detect platform',check);
    const platform = () => fields.elements.namedItem('platform');
    let selected, instance, generation = 0, detected;
    function reset() {
      generation++;
      if (detected && platform()?.value === detected) platform().value = '';
      detected = null;
      selected = instance = null;
      row.hidden = true;
      host.setCustomValidity('');
      status.textContent = '';
      inspect.disabled = false;
    }
    function select(value, id) {
      reset();
      if (!value || value !== host.value) return;
      selected = value;
      instance = id;
      row.hidden = false;
      inspect.textContent = 'Detect platform on ' + selected;
    }
    async function check() {
      const dest = selected;
      if (!dest || host.value !== dest || review) return;
      const id = ++generation;
      const current = () => id === generation && row.isConnected && dialog.open && host.value === dest && !fields.disabled;
      if (detected && platform().value === detected) platform().value = '';
      detected = null;
      inspect.disabled = true;
      host.setCustomValidity('Wait for platform detection or change the destination.');
      status.textContent = 'Checking SSH and the local worker…';
      try {
        const r = await request('/v1/onboarding/discover','POST',{'Content-Type':'application/json'},
          JSON.stringify({service:form.dataset.service,inspect:dest,...(instance ? {source:'provider',instance} : {})}));
        const data = await r.json();
        if (!current()) return;
        if (!r.ok) {
          status.textContent = data.error || 'Could not detect the platform. Choose it manually.';
          return;
        }
        const item = data.items[0], value = item.fields.platform;
        if (item.fields.host !== dest || item.instance !== instance || !value || !Array.from(platform().options).some(o => o.value === value)) throw new Error();
        platform().value = detected = value;
        const help = item.worker === 'available' ? 'Matching xtd available on this computer.' :
          (item.worker === 'missing' ? 'No matching xtd in this installation.' : 'Could not verify the local xtd.') +
          ' Install a release with this worker or configure xtd_path before running work.';
        status.textContent = value + ' · ' + help;
      } catch {
        if (current()) status.textContent = 'Platform detection failed. Check SSH access or choose the platform manually.';
      } finally {
        if (id === generation) {
          host.setCustomValidity('');
          inspect.disabled = false;
        }
      }
    }
    host.addEventListener('input',() => {
      reset();
      const choice = box.querySelector('select');
      if (choice) choice.value = '';
    });
    fields.onchange = event => {
      if (event.target === platform()) {
        detected = null;
        select(selected,instance);
      }
    };
    row.hidden = true;
    row.append(inspect,node('span','Runs uname -sm over SSH using your existing login. No installation.','sub'),status);
    box.append(row);
    return select;
  }
  function picker(discovery) {
    const box = node('div',null,'destinations');
    const auth = discovery.methods.length ? fields.elements.namedItem('auth') : null;
    const find = button(discovery.label,() => loadPage(1));
    const source = node('span',discovery.source,'sub');
    const results = node('div');
    box.append(find,source);
    let cloud;
    if (discovery.provider) {
      cloud = button(discovery.provider.label,() => loadPage(1,true));
      const info = node('div',null,'cloud-lookup');
      info.append(cloud,node('span',discovery.provider.command,'sub'),
        node('span','Uses the current CLI account. Lists running hosts with public IPv4 addresses.','sub'));
      box.append(info);
    }
    box.append(results);
    const inspect = discovery.inspect === 'platform' ? platformLookup(box) : null;
    let generation = 0;
    function reset() {
      generation++;
      results.replaceChildren();
      find.disabled = false;
      box.hidden = !!auth && !discovery.methods.includes(auth.value);
    }
    async function loadPage(page,provider = false) {
      inspect?.(null);
      const id = ++generation;
      const query = {service:form.dataset.service,page};
      if (auth) query.auth = auth.value;
      if (provider) query.source = 'provider';
      if (cloud) cloud.disabled = true;
      find.disabled = true;
      results.textContent = 'Looking up destinations…';
      try {
        const res = await request('/v1/onboarding/discover','POST',{'Content-Type':'application/json'},JSON.stringify(query));
        const data = await res.json();
        if (id !== generation || !box.isConnected || !dialog.open || review) return;
        if (!res.ok) {
          results.textContent = data.error || 'Discovery unavailable. Enter the destination manually.';
          return;
        }
        results.replaceChildren();
        if (data.items.length) {
          const select = node('select');
          select.setAttribute('aria-label','Available destinations');
          select.append(new Option('Choose a destination…',''));
          for (const [i,item] of data.items.entries()) select.append(new Option(item.label,String(i)));
          const login = node('input');
          if (provider) {
            login.maxLength = 64;
            login.spellcheck = false;
            login.autocomplete = 'off';
            login.placeholder = 'Use current SSH login';
            login.oninput = () => select.onchange();
          }
          select.onchange = () => {
            if (review || fields.disabled) return;
            if (!select.value) return inspect?.(null);
            const item = data.items[Number(select.value)];
            for (const key of discovery.fills) {
              const input = fields.elements.namedItem(key);
              if (input && typeof item.fields[key] === 'string') input.value = item.fields[key];
            }
            let host = item.fields.host;
            if (provider && login.value) {
              host = login.value + '@' + host;
              fields.elements.namedItem('host').value = host;
            }
            inspect?.(host,item.instance);
          };
          results.append(select);
          if (provider) {
            const label = node('label','SSH user (optional)');
            label.append(login);
            results.append(label,node('span','Detection checks the instance ID and address again. Saving keeps a fixed SSH address.','sub'));
          }
          select.focus();
        } else results.textContent = provider ? 'No running hosts with public IPv4 addresses found.' : 'No matching destinations on this page.';
        if (page > 1) results.append(button('Previous',() => loadPage(page-1)));
        if (data.next) results.append(button('Next',() => loadPage(data.next)));
      } catch {
        if (id === generation) results.textContent = 'Discovery unavailable. Enter the destination manually.';
      } finally {
        if (id === generation) {
          find.disabled = false;
          if (cloud) cloud.disabled = false;
        }
      }
    }
    auth?.addEventListener('change',reset);
    reset();
    fields.append(box);
  }
  function resetReview() {
    review = null;
    fields.disabled = !latest.onboard || managing?.action === 'disconnect';
    edit.hidden = true;
    submit.classList.remove('danger');
    submit.textContent = 'Preview';
    $('connect-review').replaceChildren();
    $('connect-error').textContent = '';
  }
  edit.onclick = resetReview;
  close.onclick = () => dialog.close();
  dialog.oncancel = e => { if (saving) e.preventDefault(); };
  let byName = false;
  function setup(s,proposal,change) {
    // A card with a finder opens it. A request, an edit or a name typed by
    // hand keeps the form.
    if (s.finder && !proposal && !change && !byName) s = services.find(v => v.id === s.finder + '-find') || s;
    byName = false;
    managing = change;
    builtin = s.builtin ? s : null;
    resetReview();
    form.dataset.service = s.id;
    const disconnect = change?.action === 'disconnect';
    const reuse = change?.action === 'reuse', pool = change?.pool;
    const shared = reuse || !!pool?.peers.length;
    $('connect-title').textContent = change ? (reuse ? 'Reuse provider from ' : disconnect ? 'Disconnect ' : 'Edit ') + change.saved.name : s.title;
    $('connect-route').textContent = (proposal ? 'Requested by ' + proposal.from + ' / ' : 'Connections / ') + s.route;
    $('connect-note').textContent = [s.note,s.guidance,'Keep secrets out of these fields.'].filter(Boolean).join(' ');
    fields.onchange = null;
    fields.replaceChildren();
    let ready = true;
    if (builtin) {
      $('connect-note').textContent = s.summary;
      ready = builtinFields(s);
    } else if (disconnect) {
      $('connect-note').textContent = shared ? 'Remove only this target. The provider and its other connections stay in place.' :
        'Remove this target and its dedicated provider settings from this computer. Remote resources, credentials, past runs and billing history stay in place.';
    } else {
      if (shared) {
        const f = change.saved.fields;
        const description = [pool.provider,f.auth,f.account,f.runtime,f.host_keys,f.watchdog && 'watchdog ' + f.watchdog].filter(Boolean);
        if (f.included_minutes != null) description.push(f.included_minutes + ' shared minutes');
        fields.append(node('strong',description.join(' · ')),node('p','The provider settings stay fixed. Each target has its own slots. Check the total capacity before saving.','sub'));
      }
      addInput({key:'name',label:'Target name'},reuse ? proposal?.change.name ?? '' : change?.saved.name ?? proposal?.setup.name ?? s.id);
      fields.elements.namedItem('name').readOnly = !!change && !reuse;
      for (const spec of s.fields) {
        if (shared && !pool.target_fields.includes(spec.key)) continue;
        // Discovery must use the original credential method even when it cannot be edited.
        if (shared && spec.discover?.methods?.length) {
          if (!spec.discover.methods.includes(change.saved.fields.auth)) {
            addInput({...spec,discover:null},change.values[spec.key]);
            continue;
          }
          const auth = node('input');
          auth.type = 'hidden';auth.name = 'auth';auth.value = change.saved.fields.auth;
          fields.append(auth);
        }
        addInput(spec,change ? change.values[spec.key] : proposal?.setup.fields[spec.key]);
      }
      fields.elements.namedItem('runs_on')?.oninput?.();
    }
    submit.disabled = !latest.onboard || !ready;
    close.textContent = latest.onboard ? 'Cancel' : 'Close';
    $('connect-unlock').hidden = !!latest.onboard;
    $('connect-unlock').textContent = latest.onboard ? '' : howTo('onboard','add targets') +
      (builtin || latest.demo ? '' : ' In a terminal, run xt connect ' + s.id + '.');
    dialog.showModal();
  }
  function managementBody() {
    const {saved,revision,action,base} = managing;
    const change = {action};
    if (action === 'reuse') change.name = fields.elements.namedItem('name').value;
    if (action !== 'disconnect') {
      change.fields = {};
      for (const [k,v] of new FormData(form)) {
        if (k !== 'name' && v !== (base[k] ?? '')) change.fields[k] = v;
      }
    }
    return JSON.stringify({target:saved.name,revision,change});
  }
  function showChanges(receipt) {
    const box = $('connect-review'), old = receipt.before.fields, next = receipt.after?.fields;
    box.replaceChildren(node('strong',receipt.config));
    const reuse = managing.action === 'reuse';
    if (reuse) box.append(node('strong','Add ' + receipt.target + ' · No agent grants copied'));
    if (receipt.shared_with) {
      box.append(node('p','Provider ' + receipt.provider + ' stays with ' + receipt.shared_with.join(', ') + '.'));
      if (old.included_minutes != null) box.append(node('p','One shared allowance of ' + old.included_minutes + ' included minutes. Existing usage still counts.'));
    }
    if (next) {
      for (const key of new Set([...Object.keys(old),...Object.keys(next)])) {
        if (reuse && key !== 'offer' && managing.pool.target_fields.includes(key) && next[key] != null) {
          box.append(node('p',key + ' · ' + next[key]));
        } else if (key !== 'offer' && old[key] !== next[key]) box.append(node('p',key + ' · ' + (old[key] ?? 'unset') + ' → ' + (next[key] ?? 'removed')));
      }
      if (old.offer !== next.offer || (reuse && next.offer)) {
        if (!reuse) box.append(node('p','Previous offers · ' + (old.offer?.split('|').join(' → ') || 'Adapter default')));
        if (next.offer) offerReview(box,next.offer.split('|'));
        else box.append(node('p','Use the adapter default.'));
      }
      adapterReview(box,receipt.adapter_limits);
      if (receipt.runner) box.append(node('p','Included minutes per runner minute · ' + receipt.runner.previous_rate +
        ' → ' + receipt.runner.minute_rate),node('p',receipt.runner.tags.join(' · ')));
      const local = receipt.after.service === 'local';
      reviewPlacement(box,Number(next.slots),next.placement === 'automatic',receipt.receives_overflow,local);
      if (local) ownerReview(box,next);
      if (receipt.agents.length) box.append(node('p','Agents keeping access · ' + receipt.agents.join(', ')));
    } else {
      box.append(node('p','Remove ' + receipt.target + (receipt.provider && !receipt.shared_with ? ' and provider ' + receipt.provider : '') + '?'));
    }
    if (old.auth === 'github-app' && old.client_id !== next?.client_id) box.append(node('p','The App signing key stays in the keychain. Other targets may use this key.'));
    if (next?.auth === 'github-app') box.append(node('p','This target can only run from the private project ' + next.repo + '.'));
    if (receipt.retained_login) box.append(node('p','The old credential will stay in local storage. To remove it first, cancel and run xt login ' + receipt.retained_login + ' --forget.'));
    edit.hidden = !next;
    submit.classList.toggle('danger',!next);
    submit.textContent = reuse ? 'Save connection' : next ? 'Save changes' : 'Disconnect';
  }
  form.onsubmit = async event => {
    event.preventDefault();
    if (submit.disabled || !latest.onboard) return;
    if (builtin) return addBuiltin();
    const {name,...values} = Object.fromEntries([...new FormData(form)].filter(([,v]) => v !== ''));
    const body = review?.body || (managing ? managementBody() : JSON.stringify({target:{source:'catalog',setup:{name,service:form.dataset.service,fields:values}}}));
    const headers = {'Content-Type':'application/json'};
    saving = !!review;
    if (saving) headers['If-Match'] = JSON.stringify(review.revision);
    close.disabled = submit.disabled = edit.disabled = fields.disabled = true;
    const error = $('connect-error');
    error.textContent = '';
    try {
      const r = await request('/v1/onboarding/' + (managing ? 'manage-' : '') + (saving ? 'apply' : 'preview'),'POST',headers,body);
      if (!r.ok) {
        resetReview();
        error.textContent = managing && [400,409].includes(r.status) ? (await r.json()).error :
          r.status === 409 ? 'Settings changed. Preview again before saving.' :
          r.status === 400 ? (await r.json()).error : 'Setup unavailable. Check your workspace and try again.';
        return;
      }
      const receipt = await r.json();
      if (managing) {
        if (saving) {
          dialog.close();
          $('connection-result').textContent = receipt.after ? 'Saved ' + receipt.target + '. Test the new settings before running work.' :
            'Disconnected ' + receipt.target + '. Credentials and run history were kept.';
        } else {
          review = {body,revision:receipt.revision};
          showChanges(receipt);
        }
        return;
      }
      const target = receipt.targets[0];
      if (saving) {
        dialog.close();
        $('connection-result').textContent = 'Saved ' + target.name + '. ' +
          (target.github?.client_id ? 'Open Runner setup to connect your project App and review the workflow.' :
          target.login?.method === 'stdin' ? 'Import the token with xt login ' + target.provider + ' --token-stdin.' :
          target.login?.method === 'oauth' ? 'Choose Sign in on its card under Targets to authorise this provider.' :
          'Access has not been tested.');
      } else {
        review = {body,revision:receipt.revision};
        edit.hidden = false;
        const limits = target.included_only ? 'Included minutes only. ' : '';
        $('connect-review').textContent = 'Add ' + target.name + ' to ' + receipt.config + '. ' +
          (receipt.new_provider ? 'Creates provider ' + receipt.new_provider + '. ' : '') +
          limits + (target.login?.method === 'oauth' ? 'Browser sign-in is a separate step. ' : '') +
          'Saving won’t start a job or verify credentials.';
        reviewPlacement($('connect-review'),target.slots,target.auto,target.receives_overflow,target.kind === 'local');
        ownerReview($('connect-review'),target);
        if (target.kind === 'ssh') {
          $('connect-review').append(node('p',[values.host,values.platform,values.work_dir].join(' · ')));
          const checked = fields.querySelector('.platform-lookup [role=status]');
          if (checked?.textContent) $('connect-review').append(node('p',checked.textContent));
        }
        adapterReview($('connect-review'),target.adapter_limits);
        offerReview($('connect-review'),target.offers);
        if (!target.github && target.tags.length) {
          $('connect-review').append(node('p',target.tags.join(' · ')));
        }
        if (target.github) {
          const gh = target.github;
          $('connect-review').append(node('p',gh.repo + ' · ' + gh.branch + ' · ' + gh.runner),
            node('p',target.tags.join(' · ') + ' · Rate ×' + gh.minute_rate));
          if (gh.client_id) $('connect-review').append(node('p','Project App ' + gh.client_id +
            (gh.installation_id ? ' · Installation ' + gh.installation_id : '') + ' · Only the matching private project can run here.'));
        }
        submit.textContent = 'Save connection';
      }
    } catch {
      resetReview();
      error.textContent = saving ? 'Save unconfirmed. Check configured targets before retrying.' : 'Preview unavailable.';
    } finally {
      close.disabled = submit.disabled = edit.disabled = saving = false;
      fields.disabled = !!review || managing?.action === 'disconnect';
      if (dialog.open) submit.focus();
    }
  };
  // Built-in methods preview and apply exactly the bytes shown, like xt add.
  async function addBuiltin() {
    const error = $('connect-error');
    const body = review?.body || builtinBody(builtin);
    if (!body) {
      error.textContent = builtinError || (builtin.source === 'aliases' || builtin.source === 'tailnet' ?
        'Choose at least one machine.' : 'Choose at least one host.');
      return;
    }
    const headers = {'Content-Type':'application/json'};
    saving = !!review;
    if (saving) headers['If-Match'] = '"' + review.revision + '"';
    close.disabled = submit.disabled = edit.disabled = fields.disabled = true;
    error.textContent = '';
    try {
      const r = await request('/v1/onboarding/' + (saving ? 'apply' : 'preview'),'POST',headers,body);
      if (!r.ok) {
        resetReview();
        error.textContent = r.status === 409 ? 'The preview is out of date or the write failed. Check your targets and preview again.' :
          r.status === 400 ? (await r.json()).error : 'Setup unavailable. Check your workspace and try again.';
        return;
      }
      const receipt = await r.json();
      if (saving) {
        dialog.close();
        $('connection-result').textContent = 'Added ' + receipt.targets.map(t => t.name).join(', ') + '. Check each target before running work.';
        return;
      }
      review = {body,revision:receipt.revision};
      edit.hidden = false;
      targetReview($('connect-review'),receipt);
      submit.textContent = 'Save ' + (receipt.targets.length === 1 ? 'target' : 'targets');
      dialog.scrollTop = 0;
    } catch {
      resetReview();
      error.textContent = saving ? 'Save not confirmed. Check your targets before trying again.' : 'Preview unavailable.';
    } finally {
      close.disabled = submit.disabled = edit.disabled = saving = false;
      fields.disabled = !!review;
      if (dialog.open) submit.focus();
    }
  }
})();
