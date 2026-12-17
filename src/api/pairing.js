'use strict';
(() => {
  const dialog = $('pair-dialog'), form = $('pair-form'), fields = $('pair-fields');
  const submit = $('pair-submit'), back = $('pair-back'), status = $('pair-status');
  const address = $('pair-address'), password = $('pair-code');
  let attempt, action, admin, timer;
  function clearCode() {
    clearInterval(timer);
    $('pair-ticket').hidden = true;
    $('pair-secret').textContent = $('pair-endpoint').textContent = $('pair-ttl').textContent = '';
    password.value = '';
  }
  function close() {
    attempt?.abort();
    attempt = null;
    clearCode();
    $('pair-keys').replaceChildren();
    address.value = '';
  }
  function showKeys(device, adminKey) {
    const keys = $('pair-keys');
    keys.replaceChildren();
    keys.hidden = !device && !adminKey;
    if (device) keys.append(node('span','Device public key','eyebrow'),node('code',device));
    if (adminKey) keys.append(node('span','Admin public key','eyebrow'),node('code',adminKey));
  }
  function open(mode) {
    if (!latest.pairing) return;
    action = mode;
    admin = latest.roster.admin;
    const init = mode === 'init', join = mode === 'listen';
    $('pair-title').textContent = init ? 'Create a device roster' : join ? 'Join a device roster' : 'Approve a new device';
    $('pair-info').textContent = init ?
      'This computer will administer a new roster. Crosstown will store separate admin and device keys in the system keychain. Stop the local daemon when it is idle first.' :
      join ? 'Use a private IP on this computer and port 0 to choose a free port. The loopback default works only on this computer or through a tunnel. Stop the local daemon when it is idle first.' :
      'Enter the address and code shown on the new device. Approving adds its key to your signed roster. Only approve a device you recognise.';
    fields.hidden = init;
    fields.disabled = init;
    $('pair-password').hidden = password.disabled = init || join;
    password.required = !init && !join;
    address.required = !init;
    $('pair-host-label').textContent = join ? 'Listen on this address' : 'New device address';
    address.value = join ? '127.0.0.1:0' : '';
    address.placeholder = '192.168.1.23:45000';
    clearCode();
    showKeys(null,mode === 'approve' ? admin : null);
    status.textContent = '';
    back.disabled = false;
    back.textContent = 'Cancel';
    submit.hidden = submit.disabled = false;
    submit.textContent = init ? 'Create roster' : join ? 'Show code' : 'Approve device';
    dialog.showModal();
  }
  function listening(ticket) {
    $('pair-title').textContent = 'Waiting for approval';
    $('pair-info').textContent = 'On the admin computer, open Devices and choose Approve device. Enter this address and code there. Keep the code private.';
    fields.hidden = submit.hidden = true;
    status.textContent = '';
    $('pair-ticket').hidden = false;
    $('pair-endpoint').textContent = ticket.address;
    $('pair-secret').textContent = ticket.code;
    showKeys(ticket.device,null);
    const until = Date.now() + ticket.expires_in*1000;
    const tick = () => {
      const left = Math.ceil((until-Date.now())/1000);
      if (left <= 0) clearCode();
      else $('pair-ttl').textContent = 'Expires in ' + duration(left);
    };
    tick();
    timer = setInterval(tick,1000);
  }
  function done(result) {
    clearCode();
    fields.hidden = submit.hidden = true;
    $('pair-title').textContent = {created:'Roster created',approved:'Device approved',paired:'Device paired'}[result.state];
    $('pair-info').textContent = result.state === 'created' ?
      'This computer can now approve other devices.' :
      'Check that the public keys match on both computers. Pairing does not enable remote execution.';
    status.textContent = '';
    back.textContent = 'Close';
    showKeys(result.device,result.admin);
  }
  async function follow(response, current) {
    const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
    let buffer = '';
    while (attempt === current) {
      const chunk = await reader.read();
      if (chunk.done || current.signal.aborted) break;
      const frames = (buffer + chunk.value).split('\n\n');
      buffer = frames.pop();
      for (const frame of frames) {
        const [event,data] = frame.split('\n');
        const result = JSON.parse(data.slice(6));
        if (event === 'event: listening') listening(result);
        else if (event === 'event: paired') return result;
        else throw Error();
      }
    }
    throw Error();
  }
  form.onsubmit = async event => {
    event.preventDefault();
    if (attempt || submit.hidden || submit.disabled) return;
    const current = attempt = new AbortController();
    const body = {action};
    if (action === 'init') body.confirm = true;
    else body.address = address.value.trim();
    if (action === 'approve') {
      body.admin = admin;
      body.code = password.value;
      password.value = '';
    }
    fields.disabled = submit.disabled = true;
    // Approval and initialization can already be committed when the reply
    // reaches the browser. Only a waiting listener can be cancelled here.
    back.disabled = action !== 'listen';
    status.textContent = 'Checking device trust…';
    let code;
    try {
      const pending = request('/v1/pairing','POST',{'Content-Type':'application/json'},JSON.stringify(body),current.signal);
      delete body.code;
      const response = await pending;
      if (attempt !== current) return;
      code = response.status;
      if (!response.ok) throw Error();
      const result = action === 'listen' ? await follow(response,current) : await response.json();
      if (attempt === current) done(result);
    } catch {
      if (attempt !== current) return;
      clearCode();
      $('pair-title').textContent = 'Pairing not confirmed';
      $('pair-info').textContent = 'Check the current roster on both devices before starting again. A lost reply can leave the device approved on one side.';
      fields.hidden = submit.hidden = true;
      back.textContent = 'Close';
      status.textContent = code === 400 ? 'Check the private IP address, port and code.' :
        action === 'approve' ? 'Check the admin keychain and use a fresh code.' :
        'Check the system keychain and confirm that the local daemon is stopped. A code can be used only once.';
    } finally {
      if (attempt === current) {
        attempt = null;
        back.disabled = false;
      }
    }
  };
  $('pair-join').onclick = () => open('listen');
  $('pair-approve').onclick = () => open('approve');
  $('pair-init').onclick = () => open('init');
  back.onclick = () => dialog.close();
  dialog.oncancel = event => { if (back.disabled) event.preventDefault(); };
  dialog.onclose = close;
  window.addEventListener('pagehide',close);
})();


(() => {
  const dialog = $('peer-dialog'), fields = $('peer-fields'), form = $('peer-form');
  const select = $('peer-key'), address = $('peer-address'), target = $('peer-target');
  const status = $('peer-status'), result = $('peer-result'), submit = $('peer-submit'), close = $('peer-close');
  let roster;
  function reset() {
    $('peer-public').textContent = select.value;
    result.hidden = true;
    result.replaceChildren();
    status.textContent = '';
    submit.textContent = target.value.trim() ? 'Check capacity' : 'Sync roster';
  }
  $('peer-check').onclick = () => {
    if (!latest.pairing || latest.roster.status !== 'trusted') return;
    roster = latest.roster;
    form.reset();
    select.replaceChildren();
    for (const key of roster.devices) {
      if (key !== roster.device) select.add(new Option(key.slice(0,16)+'…'+key.slice(-12), key));
    }
    if (!select.value) return;
    reset();
    dialog.showModal();
    address.focus();
  };
  form.oninput = reset;
  select.onchange = reset;
  close.onclick = () => dialog.close();
  dialog.oncancel = e => { if (close.disabled) e.preventDefault(); };
  dialog.onclose = () => {
    form.reset();
    select.replaceChildren();
    reset();
  };
  function show(c) {
    const size = n => n == null ? 'Unknown' : (n/1073741824).toFixed(1)+' GiB';
    function row(label, value) { result.append(node('span',label),node('b',value)); }
    row('Free slots',c.free+' of '+c.slots+(c.held ? ' · held' : ''));
    row('System',c.os+' · '+c.arch+' · '+count(c.cpus,'CPU'));
    row('Free memory',size(c.free_memory_bytes));
    row('Free disk',size(c.free_disk_bytes));
    if (c.tags.length) row('Capabilities',c.tags.join(' · '));
    row('Sampled',new Date(c.sampled_at*1000).toLocaleTimeString());
    result.hidden = false;
  }
  form.onsubmit = async e => {
    e.preventDefault();
    if (fields.disabled) return;
    reset();
    const body = {action:'check',device:select.value,admin:roster.admin,revision:roster.revision,
      address:address.value.trim(),target:target.value.trim() || null};
    fields.disabled = submit.disabled = close.disabled = true;
    status.className = '';
    status.textContent = 'Checking the device key and signed roster…';
    try {
      const response = await request('/v1/pairing','POST',{'Content-Type':'application/json'},JSON.stringify(body));
      if (!response.ok) throw Error();
      const reply = await response.json();
      if (reply.device !== body.device || (reply.capacity?.target ?? null) !== body.target) throw Error();
      roster = {...roster,revision:reply.revision};
      status.textContent = 'Device verified · Roster revision '+reply.revision;
      if (reply.capacity) show(reply.capacity);
    } catch {
      status.className = 'warn';
      status.textContent = 'Could not confirm the check. Review both rosters, the listener address and the offered target before retrying.';
    } finally {
      fields.disabled = submit.disabled = close.disabled = false;
      status.scrollIntoView({block:'nearest'});
    }
  };
})();
