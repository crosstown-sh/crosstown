// A single reader follows the selection independently of the queue snapshots.
// Selecting a row pins it. Auto moves on only when the current run ends.
const pane = $('watch'), outputText = $('watch-text');
let watching, autoWatch = true, watchClosed = false;
function captureNote(run) {
  const source = run.joined_to ? latest.runs.find(r => r.id === run.joined_to) : run;
  switch (source?.shim_capture) {
    case 'off': return 'Output capture was off when this command entered the queue. A member can review future capture with xt shims capture on.';
    case 'opted_out': return 'This command opted out of saved output with XT_NO_LOG.';
    case 'incompatible_streams': return 'This command kept its original streams. Capture requires /dev/null input and separate pipes for stdout and stderr.';
    default: return '';
  }
}
function watchInfo(w) {
  const r = w.run;
  const live = !r.ended && !r.orphaned;
  const state = w.error || (w.paused ? 'Paused' : status(r)[0]);
  $('watch-state').textContent = state;
  $('watch-state').className = w.error || w.paused ? 'wait' : status(r)[1];
  $('watch-command').textContent = r.command;
  $('watch-command').title = r.command;
  $('watch-location').textContent = [r.workspace, r.target, r.slot && '#' + r.slot].filter(Boolean).join(' · ');
  $('watch-follow').textContent = w.paused ? 'Resume' : 'Pause';
  $('watch-follow').disabled = !w.paused && w.done;
  $('watch-find').disabled = !!w.note;
  $('watch-capture').hidden = !latest.onboard || !w.note || r.shim_capture !== 'off';
  $('watch-resume').hidden = !w.paused;
  $('watch-info').textContent = [r.id, r.joined_to && 'Output from ' + r.joined_to, w.clipped && 'Recent output', w.offset != null && trafficSize(w.offset),
    w.paused && w.offset > w.pausedAt && trafficSize(w.offset - w.pausedAt) + ' new'].filter(Boolean).join(' · ');
  if (w.paused) return;
  const value = w.text || w.note || (w.error ? 'Waiting for a connection…' : r.joined_to ? 'Joined run ' + r.joined_to :
    !live ? 'No saved output for this run.' : r.state === 'queued' ? 'Waiting for a slot…' : 'Waiting for output…');
  if (outputText.textContent !== value) {
    outputText.textContent = value;
    outputText.classList.toggle('empty-log', !w.text);
    outputText.scrollTop = outputText.scrollHeight;
  }
}
function followWatch(pause) {
  if (!watching) return;
  if (!pause && !findBar.hidden) clearSearch();
  watching.paused = pause;
  watching.pausedAt = watching.offset || 0;
  watchInfo(watching);
  if (!pause) outputText.scrollTop = outputText.scrollHeight;
}
function appendLog(w, frame) {
  if (frame.reset) {
    w.text = '';
    w.offset = frame.offset;
    w.decoder = new TextDecoder();
    w.clipped = frame.offset > 0;
  }
  if (w.offset !== frame.offset) throw Error('Log position changed');
  const bytes = Uint8Array.from(atob(frame.data), c => c.charCodeAt(0));
  const decoded = w.decoder.decode(bytes, {stream: !frame.done});
  w.offset += bytes.length;
  // Keep terminal escapes inert. Logs are always text, never markup.
  const text = (w.text + decoded).replace(/\x1b\[[0-?]*[ -/]*[@-~]/g,'')
    .replace(/\r\n/g,'\n').replace(/^[^\n\r]*\r(?=[^\n])/gm,'').replace(/[\x00-\x08\x0b\x0c\x0e-\x1a\x1c-\x1f\x7f]/g,'');
  if (text.length > 65536) w.clipped = true;
  w.text = text.slice(-65536);
  w.done = frame.done;
}
async function streamWatch(w) {
  const signal = w.controller.signal;
  while (!signal.aborted && !w.done) {
    let reader;
    try {
      const path = '/v1/runs/' + encodeURIComponent(w.source) + '/log';
      const res = await request(path + (w.offset == null ? '' : '?from=' + w.offset), 'GET', {}, undefined, signal);
      if ([403,404].includes(res.status)) {
        w.error = 'Unavailable';
        w.done = true;
        if (watching === w) watchInfo(w);
        return;
      }
      if (!res.ok) throw Error();
      reader = res.body.pipeThrough(new TextDecoderStream()).getReader();
      let pending = '';
      while (!signal.aborted && !w.done) {
        const chunk = await reader.read();
        if (chunk.done) throw Error();
        if (watching !== w) return;
        pending += chunk.value;
        const parts = pending.split('\n\n');
        pending = parts.pop();
        for (const event of parts) {
          const line = event.split('\n').find(s => s.startsWith('data: '));
          if (!line) continue;
          appendLog(w, JSON.parse(line.slice(6)));
          w.error = '';
          watchInfo(w);
        }
      }
    } catch {
      if (signal.aborted || watching !== w) return;
      w.error = 'Reconnecting';
      watchInfo(w);
      await new Promise(resolve => setTimeout(resolve,1200));
    } finally {
      if (reader) await reader.cancel().catch(()=>{});
    }
  }
}
// A hidden tab gives up the output stream and resumes from the same offset.
function releaseWatch() {
  if (!watching || watching.done || watching.released) return;
  watching.released = true;
  watching.controller.abort();
}
function resumeWatch() {
  if (!watching?.released) return;
  watching.released = false;
  watching.controller = new AbortController();
  streamWatch(watching);
}
function updateWatch(rows, chosen) {
  let run = chosen || rows.find(r => r.id === watching?.run.id);
  const active = r => r.state === 'running' && !r.orphaned && !r.joined_to;
  const first = rows.find(r => active(r) && !captureNote(r)) || rows.find(active);
  if (watchClosed) run = null;
  else if (!watching?.paused && autoWatch && first && (!run || !active(run) || (captureNote(run) && !captureNote(first)))) run = first;
  else if (filter === 'failed' && autoWatch && !watching?.paused && !chosen) run = rows[0];
  else if (!run && watching && !autoWatch) run = first || rows[0];
  if (watching && (watching.run.id !== run?.id || watching.run.joined_to !== run?.joined_to)) {
    clearSearch();
    watching.controller.abort();
    watching = null;
  }
  $('show-log').hidden = !!run || !rows.length;
  $('watch-auto').setAttribute('aria-pressed', String(autoWatch));
  pane.hidden = !run;
  for (const b of $('rows').querySelectorAll('[data-run]')) {
    b.setAttribute('aria-pressed',String(b.dataset.run === run?.id));
  }
  for (const b of logMatches.children) {
    b.setAttribute('aria-pressed',String(b.dataset.source === (run?.joined_to || run?.id)));
  }
  if (!run) return;
  if (!watching) {
    watching = {run, source:run.joined_to || run.id, controller:new AbortController(), text:'', offset:null, decoder:new TextDecoder()};
    watching.note = captureNote(run);
    if (watching.note) watching.done = true;
    else streamWatch(watching);
  }
  watching.run = run;
  watchInfo(watching);
}
function chooseWatch(run) {
  watchClosed = autoWatch = false;
  updateWatch([run],run);
  if (matchMedia('(max-width:990px)').matches) pane.scrollIntoView({block:'nearest'});
}
$('watch-auto').onclick = () => {
  autoWatch = !autoWatch;
  renderRows();
};
$('watch-follow').onclick = () => followWatch(!watching.paused);
$('watch-resume').onclick = () => followWatch(false);
outputText.onscroll = () => {
  if (watching && !watching.paused && outputText.scrollTop + outputText.clientHeight < outputText.scrollHeight - 16) {
    followWatch(true);
  }
};
$('watch-details').onclick = () => openRun(watching.run.id);
$('watch-close').onclick = () => {
  watchClosed = true;
  renderRows();
  $('show-log').focus({preventScroll:true});
};
$('show-log').onclick = () => {
  watchClosed = false;
  autoWatch = true;
  renderRows();
  if (!watching) $('rows').querySelector('[data-run]')?.click();
};
$('watch-size').onclick = () => {
  const large = pane.classList.toggle('large');
  const button = $('watch-size');
  button.title = large ? 'Shrink output' : 'Expand output';
  button.setAttribute('aria-label',button.title);
  if (!watching.paused) outputText.scrollTop = outputText.scrollHeight;
  pane.scrollIntoView({block:'nearest'});
};
const findBar = $('watch-search'), queryBox = $('watch-query');
let searched = '', hits = [], atHit = 0, resumeAfterFind;
const fullButton = $('watch-full'), fullResults = $('watch-results');
let fullSearch;
function exitFull() {
  fullSearch?.controller.abort();
  fullSearch = null;
  fullResults.hidden = true;
  fullResults.replaceChildren();
  outputText.hidden = false;
  fullButton.setAttribute('aria-pressed', 'false');
  $('watch-prev').setAttribute('aria-label','Previous match');
  $('watch-next').setAttribute('aria-label','Next match');
}
function plainExcerpt(value) {
  return value.replace(/\x1b\[[0-?]*[ -/]*[@-~]/g,'').replace(/[\x00-\x08\x0b-\x1f\x7f]/g,'');
}
async function searchLogPage(id, search, signal, from, end, limit) {
  const path = '/v1/runs/' + encodeURIComponent(id) + '/log/search';
  const response = await request(path,'POST',{'Content-Type':'application/json'},
    JSON.stringify({search,ignore_case:true,from,end,limit}),signal);
  if (!response.ok) throw Error(String(response.status));
  return response.json();
}
async function fullPage(direction) {
  const s = fullSearch;
  if (!s || s.busy) return;
  if (direction > 0 && s.next != null) s.pages.push(s.next);
  else if (direction < 0 && s.pages.length > 1) s.pages.pop();
  else if (direction) return;
  s.busy = true;
  $('watch-prev').disabled = $('watch-next').disabled = true;
  $('watch-hits').textContent = '…';
  fullResults.textContent = 'Searching saved output…';
  fullResults.scrollTop = 0;
  let from = s.pages.at(-1);
  try {
    while (s === fullSearch) {
      const page = await searchLogPage(s.id,s.query,s.controller.signal,from,s.end);
      if (s !== fullSearch) return;
      s.end = page.end;
      s.next = page.next;
      if (!page.hits.length && s.next != null) {
        from = s.next;
        fullResults.textContent = 'Searching saved output… ' + trafficSize(from) + ' of ' + trafficSize(s.end);
        continue;
      }
      s.pages[s.pages.length - 1] = from;
      fullResults.replaceChildren();
      $('watch-hits').textContent = 'Pg ' + s.pages.length;
      if (!page.hits.length) {
        fullResults.textContent = s.pages.length > 1 ? 'No further matches.' : 'No matches in the saved log.';
      }
      for (const hit of page.hits) {
        const row = node('article');
        row.append(node('small','Byte ' + hit.offset.toLocaleString()), plainExcerpt(hit.before),
          node('mark',plainExcerpt(hit.matched)),plainExcerpt(hit.after));
        fullResults.append(row);
      }
      break;
    }
  } catch (error) {
    if (s !== fullSearch) return;
    s.next = null;
    $('watch-hits').textContent = '';
    fullResults.textContent = ({'404':'No readable log for this run.', '409':'Output changed. Search again.',
      '400':'Use a single line of up to 4,096 bytes.'})[error.message] || 'Could not search the saved log. Try again.';
  } finally {
    if (s === fullSearch) {
      s.busy = false;
      $('watch-prev').disabled = s.pages.length < 2;
      $('watch-next').disabled = s.next == null;
    }
  }
}
function openFullSearch(from = 0, end) {
  exitFull();
  fullSearch = {id:watching.source,query:queryBox.value,controller:new AbortController(),pages:[from],end};
  fullButton.setAttribute('aria-pressed','true');
  $('watch-prev').setAttribute('aria-label','Previous page of matches');
  $('watch-next').setAttribute('aria-label','Next page of matches');
  outputText.hidden = true;
  fullResults.hidden = false;
  fullPage(0);
}
fullButton.onclick = () => {
  if (fullSearch) locateHit(0);
  else if (queryBox.value) openFullSearch();
  queryBox.focus({preventScroll:true});
};
function clearSearch() {
  exitFull();
  findBar.hidden = true;
  $('watch-find').setAttribute('aria-expanded','false');
  if (outputText.querySelector('mark')) outputText.textContent = searched;
  searched = queryBox.value = '';
  hits = [];
}
function locateHit(step) {
  if (fullSearch && step) return fullPage(step);
  if (fullSearch) exitFull();
  fullButton.disabled = !queryBox.value;
  if (!step) {
    const needle = queryBox.value.replace(/[A-Z]/g, c => c.toLowerCase());
    const body = searched.replace(/[A-Z]/g, c => c.toLowerCase());
    hits = [];
    if (needle) {
      for (let i=body.indexOf(needle); i>=0; i=body.indexOf(needle,i+needle.length)) hits.push(i);
    }
    atHit = hits.length - 1;
  } else if (hits.length) atHit = (atHit + hits.length + step) % hits.length;
  $('watch-prev').disabled = $('watch-next').disabled = hits.length < 2;
  $('watch-hits').textContent = queryBox.value ? (atHit + 1) + '/' + hits.length : '';
  if (!hits.length) {
    outputText.textContent = searched;
    return;
  }
  const pos = hits[atHit], end = pos + queryBox.value.length;
  const mark = node('mark',searched.slice(pos,end));
  outputText.replaceChildren(searched.slice(0,pos),mark,searched.slice(end));
  mark.scrollIntoView({block:'nearest'});
}
$('watch-find').onclick = () => {
  if (!findBar.hidden) return $('watch-end-search').click();
  resumeAfterFind = !watching.paused;
  followWatch(true);
  searched = outputText.textContent;
  findBar.hidden = false;
  $('watch-find').setAttribute('aria-expanded','true');
  locateHit(0);
  queryBox.focus();
};
$('watch-end-search').onclick = () => {
  clearSearch();
  if (resumeAfterFind) followWatch(false);
  $('watch-find').focus({preventScroll:true});
};
queryBox.oninput = () => locateHit(0);
queryBox.onkeydown = e => {
  if (e.key === 'Enter') locateHit(e.shiftKey ? -1 : 1);
  if (e.key === 'Escape') { e.preventDefault(); $('watch-end-search').click(); }
};
$('watch-prev').onclick = () => locateHit(-1);
$('watch-next').onclick = () => locateHit(1);
// Search the current filter once. New snapshots keep the live reader moving
// without sending the query again or changing the denominator mid-search.
const logForm = $('log-filter'), logLiteral = $('log-literal'), logMatches = $('log-matches');
let logScope = [], logFilters, logScan;
function resetLogSearch() {
  logScan?.abort();
  logScan = null;
  $('log-stop').hidden = true;
  $('log-scan').disabled = !logScope.length;
  $('log-progress').textContent = 'Search ' + count(logScope.length,'filtered run') + ' · First match per log';
  logMatches.replaceChildren();
  logMatches.hidden = true;
  for (const id of ['run-labels','rows','count']) $(id).hidden = false;
}
function updateLogScope(rows, filters) {
  logScope = rows;
  $('search-logs').hidden = !latest.runs.length && logForm.hidden;
  if (!logForm.hidden && (filters !== logFilters || (!logScan && !logLiteral.value))) resetLogSearch();
  if (!logScan && !logForm.hidden) $('log-scan').disabled = !rows.length;
  logFilters = filters;
}
$('search-logs').onclick = () => {
  if (!logForm.hidden) return $('log-dismiss').click();
  logForm.hidden = false;
  $('search-logs').setAttribute('aria-expanded','true');
  resetLogSearch();
  logLiteral.focus();
};
$('log-dismiss').onclick = () => {
  resetLogSearch();
  logForm.hidden = true;
  logLiteral.value = '';
  $('search-logs').setAttribute('aria-expanded','false');
  $('search-logs').focus({preventScroll:true});
};
logLiteral.oninput = resetLogSearch;
logForm.onkeydown = e => {
  if (e.key === 'Escape') { e.preventDefault(); $('log-dismiss').click(); }
};
$('log-stop').onclick = () => logScan?.abort();
function addLogMatch(task, hit, query) {
  const {run, source, end, index} = task;
  const button = node('button',null,'log-match');
  button.dataset.index = index;
  button.dataset.source = source;
  button.setAttribute('aria-pressed',String(watching?.source === source));
  button.append(node('span',run.command,'code clip'),
    node('small',[run.workspace,run.target,run.id,'Byte ' + hit.offset.toLocaleString()].filter(Boolean).join(' · ')));
  const excerpt = node('span',null,'log-excerpt');
  const before = plainExcerpt(hit.before).split('\n').at(-1);
  const after = plainExcerpt(hit.after).split('\n')[0];
  excerpt.append(before.length > 64 ? '…' + before.slice(-64) : before,
    node('mark',plainExcerpt(hit.matched)),after.length > 120 ? after.slice(0,120) + '…' : after);
  button.append(excerpt);
  button.onclick = () => {
    const current = logScope.find(r => r.id === run.id && (r.joined_to || r.id) === source);
    if (!current) {
      $('log-progress').textContent = 'Run left this view. Search again for current matches.';
      return;
    }
    chooseWatch(current);
    if (findBar.hidden) $('watch-find').click();
    // Historical bytes in the search snapshot are not new live output.
    watching.pausedAt = end;
    queryBox.value = query;
    fullButton.disabled = false;
    openFullSearch(hit.offset,end);
    fullResults.focus({preventScroll:true});
    pane.scrollIntoView({block:'nearest'});
  };
  const next = Array.from(logMatches.children).find(el => Number(el.dataset.index) > index);
  logMatches.insertBefore(button,next || null);
}
logForm.onsubmit = async event => {
  event.preventDefault();
  resetLogSearch();
  const query = logLiteral.value;
  if (!query || !logScope.length) return;
  const status = $('log-progress');
  if (new TextEncoder().encode(query).length > 4096) {
    status.textContent = 'Use a single line of up to 4,096 bytes.';
    return;
  }
  const controller = logScan = new AbortController();
  const seen = new Set(), queue = [];
  for (const run of logScope) {
    const source = run.joined_to || run.id;
    if (seen.has(source)) continue;
    seen.add(source);
    queue.push({source,run,index:queue.length,from:0});
  }
  const total = queue.length;
  let unavailable = 0;
  $('log-stop').hidden = false;
  $('log-scan').disabled = true;
  for (const id of ['run-labels','rows','count']) $(id).hidden = true;
  logMatches.hidden = false;
  $('timeline').scrollTop = 0;
  // One bounded read at a time. Rotate large logs to the back so a noisy
  // build cannot hold up a shorter failure. Each log has its own frozen end.
  try {
    while (queue.length && !controller.signal.aborted) {
      const task = queue.shift();
      status.textContent = 'Searching ' + (total - queue.length - 1) + '/' + total + ' · ' +
        count(logMatches.childElementCount,'matching log');
      if (captureNote(task.run)) { unavailable++; continue; }
      try {
        const page = await searchLogPage(task.source,query,controller.signal,task.from,task.end,1);
        if (controller.signal.aborted) return;
        task.end = page.end;
        if (page.hits.length) addLogMatch(task,page.hits[0],query);
        else if (page.next != null) {
          task.from = page.next;
          queue.push(task);
        }
      } catch (err) {
        if (controller.signal.aborted) return;
        if (err.message === '403') {
          resetLogSearch();
          status.textContent = 'Access expired. Reopen the local console.';
          return;
        }
        unavailable++;
      }
    }
  } finally {
    if (controller === logScan) {
      $('log-stop').hidden = true;
      $('log-scan').disabled = false;
      if (controller.signal.aborted) status.textContent = 'Stopped · ' + count(logMatches.childElementCount,'matching log');
      else if (!queue.length) status.textContent = count(logMatches.childElementCount,'matching log') + ' of ' +
        total + (unavailable ? ' · ' + unavailable + ' unavailable' : '') + ' · Search again to refresh';
    }
  }
};
if (token) connect();
else halt('key');
