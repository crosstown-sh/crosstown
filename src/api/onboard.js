'use strict';
// Reading a review is separate from editing it. A stale response must never
// become authority for a different switch state or a newer configuration.
(() => {
  const dialog = $('shim-dialog'), status = $('shim-status'), close = $('shim-close');
  const actions = ['install','enable','disable'];
  let plan, generation = 0, proposed = null;
  function renderClasses(classes, routes) {
    classes.replaceChildren();
    for (const route of routes) {
      const line = node('div');
      line.append(node('span',route.class),node('b',route.targets.join(', ') || 'Local only'));
      if (route.needs.length) line.append(node('code',route.needs.join(' · ')));
      if (route.refused.length) line.append(node('small',route.refused.join(' · ')));
      classes.append(line);
    }
  }
  function workerDescription(worker) {
    const description = node('span');
    const detail = [worker.kind, worker.host, worker.directory].filter(Boolean);
    description.append(node('strong',worker.name),node('small',detail.join(' · ')));
    const flags = [worker.committed ? 'Committed files only' : 'Working tree'];
    if (worker.custom_setup) flags.push('Custom setup or overlay');
    if (worker.custom_transport) flags.push('Custom transport');
    if (worker.pass_env.length) flags.push('Forwarded names · ' + worker.pass_env.join(', '));
    description.append(node('small',flags.join(' · ')));
    if (worker.tags.length) description.append(node('small',worker.tags.join(' · ')));
    return description;
  }
  function stage(mode) {
    $('shim-review').hidden = mode !== 'summary';
    $('overflow-panel').hidden = !['edit','confirm'].includes(mode);
    $('overflow-editing').hidden = mode !== 'edit';
    $('overflow-confirm').hidden = mode !== 'confirm';
    $('overflow-back').hidden = $('overflow-panel').hidden;
    $('overflow-preview').hidden = mode !== 'edit';
    $('overflow-apply').hidden = mode !== 'confirm';
    for (const action of actions) $('shim-'+action).hidden = mode !== 'summary' || !plan?.actions.includes(action);
    dialog.scrollTop = 0;
  }
  const delay = $('overflow-after'), workers = $('overflow-workers');
  function selection() {
    const targets = Array.from(workers.querySelectorAll('input:checked'),box => box.value);
    delay.disabled = targets.length === 0;
    $('overflow-preview').disabled = !!targets.length && !plan.target;
    return targets;
  }
  function editOverflow(reset) {
    proposed = null;
    $('shim-title').textContent = 'Choose overflow workers';
    status.textContent = 'Only selected workers can receive eligible commands when this computer is busy.';
    status.classList.remove('warn');
    $('overflow-intro').textContent = (plan.overflow.automatic ?
      'This replaces automatic selection, including future workers, with a fixed list. ' : '') +
      'Choose trusted destinations. Saving affects all shells using this configuration.';
    if (reset) {
      workers.replaceChildren();
      for (const worker of plan.overflow.workers) {
        const label = node('label'), box = node('input');
        box.type = 'checkbox';
        box.value = worker.name;
        box.checked = worker.selected;
        box.setAttribute('aria-label',worker.name);
        box.onchange = selection;
        label.append(box,workerDescription(worker));
        workers.append(label);
      }
      delay.value = plan.overflow.after;
    }
    selection();
    stage('edit');
  }
  function confirmOverflow(view) {
    $('shim-title').textContent = 'Check overflow before saving';
    const selected = view.movement.length;
    status.textContent = 'No changes saved yet. The PATH shim switch will stay as it is.';
    $('overflow-summary').textContent = selected ?
      'Send eligible commands only to ' + view.movement.join(', ') + '. Wait ' + view.overflow.after + ' without timing history.' :
      'Clear the worker list and keep intercepted commands on this computer.';
    const destinations = $('overflow-destinations');
    destinations.replaceChildren();
    for (const worker of view.overflow.workers.filter(w => w.selected)) {
      const item = node('div');
      item.append(workerDescription(worker));
      destinations.append(item);
    }
    renderClasses($('overflow-classes'),view.routes);
    $('overflow-outputs').textContent = selected ? Object.entries(view.overflow.outputs)
      .map(([name,paths]) => name+' outputs · '+paths.join(', ')).join(' / ') : '';
    $('overflow-warning').textContent = selected ?
      'Workers can receive source, local edits, untracked files and allowed environment variables. Review setup and overlays before saving. Actual placement also checks tools, permissions and capacity.' :
      'Work already running will continue.';
    $('overflow-apply').textContent = selected ? 'Save overflow' : 'Keep work local';
    stage('confirm');
  }
  async function changeOverflow(apply) {
    if (!plan || close.disabled || (apply && !proposed)) return;
    const targets = selection();
    if (!apply && targets.length && !/^(?:\d+|(?:\d+[smhd])+)$/.test(delay.value.trim())) {
      status.textContent = 'Enter a wait such as 30s, 2m or 0s.';
      status.classList.add('warn');
      delay.focus();
      return;
    }
    const body = apply ? proposed.body : JSON.stringify(targets.length ? {targets,after:delay.value.trim()} : {targets});
    const revision = apply ? proposed.revision : plan.revision;
    const current = ++generation;
    close.disabled = true;
    stage('busy');
    status.classList.remove('warn');
    status.textContent = apply ? 'Saving overflow…' : 'Checking destinations…';
    try {
      const response = await request('/v1/onboarding/overflow-'+(apply ? 'apply' : 'preview'),'POST',
        {'If-Match':JSON.stringify(revision),'Content-Type':'application/json'},body);
      if (!response.ok) throw Error();
      const view = await response.json();
      if (current !== generation) return;
      if (apply) {
        render(view);
        status.textContent = 'Overflow settings saved. ' + status.textContent;
      } else {
        proposed = {body,revision:view.revision};
        confirmOverflow(view);
      }
    } catch {
      if (current !== generation) return;
      plan = proposed = null;
      status.classList.add('warn');
      status.textContent = 'Overflow change unconfirmed. Review the current configuration and selected workers again.';
      $('shim-reload').hidden = false;
    } finally {
      if (current === generation) close.disabled = false;
    }
  }
  $('overflow-edit').onclick = () => editOverflow(true);
  $('overflow-back').onclick = () => proposed ? editOverflow(false) : render(plan);
  $('overflow-preview').onclick = () => changeOverflow(false);
  $('overflow-apply').onclick = () => changeOverflow(true);
  function render(view) {
    plan = view;
    const missing = view.tools.filter(t => !view.links.includes(t));
    const extra = view.links.filter(t => !view.tools.includes(t));
    const state = view.enabled == null ? 'Not installed' : view.enabled ? 'On' : 'Off';
    $('shim-title').textContent = 'PATH shims · ' + state;
    status.textContent = !view.target ? 'Add a local target first. If you have several, name one “here”.' :
      view.enabled == null ? 'Install links for recognised build and test commands. Shell profiles stay unchanged.' :
      view.enabled ? 'Shells with these shims first on PATH queue recognised commands.' :
      'Commands in shells using these links pass straight through to the original tools.';
    status.classList.toggle('warn',!view.target);
    const list = $('shim-list');
    list.replaceChildren();
    function row(label,text) { list.append(node('dt',label),node('dd',text)); }
    row('Local target',view.target || 'None selected');
    row('Worker overflow',view.movement.join(', ') || 'None');
    row('Save output',view.save_output ? 'Piped commands only' : 'Off');
    const capture = $('shim-capture');
    capture.open = false;
    capture.hidden = !view.actions.includes(view.save_output ? 'capture_off' : 'capture_on');
    capture.querySelector('summary').textContent = 'Output capture · ' + (view.save_output ? 'On' : 'Off');
    $('capture-impact').textContent = view.save_output ?
      'Stop saving piped output from intercepted commands. You can still see their placement and exit status.' :
      'Save stdout and stderr in private local run logs for live viewing and search. Output can contain secrets. This requires /dev/null input and two output pipes. Use XT_NO_LOG=1 to skip a command.';
    $('capture-save').textContent = view.save_output ? 'Stop saving output' : 'Save piped output';
    row('Config',view.config);
    row('Directory',view.directory);
    row('In this console’s shell',view.path.on_path ? 'Shims come first for ' + count(view.path.first.length,'tool') : 'Not on its PATH. Other shells can differ.');
    if (view.path.shadowed.length) row('Skipped by PATH',view.path.shadowed.join(', '));
    const routes = $('shim-routes'), classes = $('shim-classes');
    routes.hidden = !view.routes.length;
    routes.open = false;
    renderClasses(classes,view.routes);
    $('overflow-edit').hidden = !view.overflow.enabled && !(view.target && view.overflow.workers.length);
    const tools = $('shim-tools');
    tools.open = false;
    tools.querySelector('summary').textContent = count(view.tools.length,'tool') + (missing.length ? ' · ' + missing.length + ' to link' : ' linked');
    tools.querySelector('.tags').textContent = view.tools.join(', ') +
      (extra.length ? '\nPrevious links kept · ' + extra.join(', ') : '');
    $('shim-scope').textContent = 'Turning shims on or off affects future commands in every shell using this directory. Running jobs continue.' +
      (view.movement.length ? ' Eligible commands may send source to the workers above.' : '');
    $('shim-service').hidden = !view.service_preview;
    $('shim-service').open = false;
    $('service-preview').textContent = view.service_preview || '';
    $('shim-launch').hidden = !view.shell;
    $('shim-shell').textContent = view.shell || '';
    $('shim-copy').textContent = 'Copy';
    $('shim-install').textContent = view.enabled === true ? 'Add missing links' : 'Install and turn on';
    proposed = null;
    stage('summary');
  }
  async function load(action, openCapture = false) {
    const current = ++generation;
    const previous = plan;
    plan = null;
    close.disabled = !!action;
    $('shim-review').hidden = $('shim-reload').hidden = true;
    for (const item of actions) $('shim-'+item).hidden = true;
    $('shim-title').textContent = 'PATH shims';
    status.classList.remove('warn');
    status.textContent = action ? 'Applying change…' : 'Checking the local configuration…';
    let code;
    try {
      const path = '/v1/onboarding/shims';
      const res = action ? await request(path,'POST',{
        'If-Match': JSON.stringify(previous.revision), 'Content-Type':'application/json'
      },JSON.stringify({action})) : await request(path);
      code = res.status;
      if (!res.ok) throw Error();
      const view = await res.json();
      if (current !== generation) return;
      render(view);
      if (openCapture && !$('shim-capture').hidden) {
        $('shim-capture').open = true;
        $('shim-capture').scrollIntoView({block:'nearest'});
      }
      if (action === 'capture_on' || action === 'capture_off') {
        status.textContent = (view.save_output ? 'Piped output capture enabled. ' : 'Output capture disabled. ') + status.textContent;
      }
    } catch {
      if (current !== generation) return;
      status.classList.add('warn');
      status.textContent = code === 409 ? 'The settings changed or the write failed. Check the current settings before trying again.' :
        action ? 'Change not confirmed. Check the current switch before trying again.' :
        'Settings unavailable. Check the config, directory ownership and installed xt path. Another change may be in progress.';
      $('shim-reload').hidden = false;
    } finally {
      if (current === generation) close.disabled = false;
    }
  }
  for (const action of actions) $('shim-'+action).onclick = () => {
    if (plan?.actions.includes(action)) load(action);
  };
  $('capture-save').onclick = () => {
    const action = plan?.save_output ? 'capture_off' : 'capture_on';
    if (plan?.actions.includes(action)) load(action);
  };
  $('watch-capture').onclick = () => {
    if (!latest.onboard || dialog.open) return;
    dialog.showModal();
    load(null,true);
  };
  $('shim-copy').onclick = async () => {
    const current = generation;
    if (!plan?.shell) return;
    try {
      await navigator.clipboard.writeText(plan.shell);
      if (current === generation) $('shim-copy').textContent = 'Copied';
    } catch {
      if (current !== generation) return;
      window.getSelection().selectAllChildren($('shim-shell'));
      $('shim-copy').textContent = 'Copy manually';
    }
  };
  $('review-shims').onclick = () => {
    if (!latest.onboard) return;
    dialog.showModal();
    load();
  };
  $('shim-reload').onclick = () => load();
  close.onclick = () => dialog.close();
  dialog.oncancel = event => { if (close.disabled) event.preventDefault(); };
  dialog.onclose = () => {
    generation++;
    plan = proposed = null;
    stage('closed');
    workers.replaceChildren();
    $('overflow-destinations').replaceChildren();
    $('shim-shell').textContent = '';
    $('service-preview').textContent = '';
  };
})();
