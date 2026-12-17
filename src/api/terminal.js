'use strict';

// The terminal only draws text. Escape strings cannot link, set the title,
// access the clipboard or cause writes to the keyboard channel.
const graphemes = Intl.Segmenter && new Intl.Segmenter(undefined,{granularity:'grapheme'});
const continuation = Object.freeze({value:''});

// Count common full-width characters and emoji as two terminal cells.
// Ambiguous-width characters follow the narrow convention.
function wideGlyph(value) {
  return /[\u1100-\u115f\u2329\u232a\u2e80-\ua4cf\uac00-\ud7a3\uf900-\ufaff\ufe10-\ufe19\ufe30-\ufe6f\uff01-\uff60\uffe0-\uffe6\u{17000}-\u{18dff}\u{1b000}-\u{1b2ff}\u{20000}-\u{3fffd}]|[\p{Emoji_Presentation}\ufe0f\u20e3]/u.test(value);
}

// If an edit cuts a glyph in half, erase both cells before the edit.
function splitGlyph(row, x) {
  if (row[x] === continuation) row[x-1] = row[x] = null;
}

class TerminalScreen {
  constructor(display) {
    this.display = display;
    this.history = [];
    this.lines = [];
    this.x = this.y = 0;
    this.rows = 24;
    this.cols = 80;
    this.mode = 'text';
    this.params = '';
    this.cursor = true;
    this.style = '';
    this.scrollBottom = this.rows - 1;
    this.scrollTop = 0;
  }
  resize() {
    const cell = $('cell').getBoundingClientRect();
    const columns = Math.max(1, Math.min(500, Math.floor((this.display.clientWidth - 20) / cell.width)));
    const rows = Math.max(1, Math.min(200, Math.floor((this.display.clientHeight - 20) / cell.height)));
    this.dimensions(rows,columns);
    return {rows,columns};
  }
  dimensions(rows,columns) {
    rows = Math.min(rows,200);
    columns = Math.min(columns,500);
    if (rows === this.rows && columns === this.cols) return;
    if (rows < this.rows) {
      // Preserve the prompt on the main screen and the top of a full-screen
      // view. Hidden rows must not reappear on the next enlargement.
      const main = this.primary || this;
      const count = Math.max(0, main.y + 1 - rows);
      for (const line of main.lines.splice(0,count)) this.remember(line);
      main.y -= count;
      main.lines.length = Math.min(rows, main.lines.length);
      this.lines.length = Math.min(rows, this.lines.length);
    }
    if (columns < this.cols) {
      for (const lines of [this.lines,this.primary?.lines || []]) {
        for (const row of lines) {
          if (!row || row.length <= columns) continue;
          splitGlyph(row,columns);
          row.length = columns;
        }
      }
    }
    this.cols = columns;
    this.rows = rows;
    this.scrollTop = 0;
    this.scrollBottom = this.rows - 1;
    this.clamp();
    this.redraw();
    if (this.primary) this.primary.x = Math.min(this.primary.x,columns-1);
  }
  clamp() {
    this.y = Math.max(0, Math.min(this.rows - 1, this.y));
    this.x = Math.max(0, Math.min(this.cols - 1, this.x));
  }
  line() {return this.lines[this.y] ||= [];}
  print(ch) {
    let row = this.line(), style = this.style;
    // A combining mark or a joined emoji may arrive in the next packet.
    // Bound work and memory even for a stream of combining marks.
    if (ch >= '\x80' && this.x) {
      const start = this.x - (row[this.x-1] === continuation ? 2 : 1);
      const last = row[start];
      if (last) {
        const joined = last.value + ch;
        const same = graphemes ? graphemes.segment(joined).containing(0).segment === joined :
          /[\p{Mark}\u200d\p{Emoji_Modifier}]/u.test(ch) || last.value.endsWith('\u200d');
        if (same) {
          if (joined.length > 64) return;
          ch = joined;
          style = last.style;
          splitGlyph(row,start+1);
          row[start] = null;
          this.x = start;
        }
      }
    }
    const wide = this.cols > 1 && (ch.length > 1 || ch >= '\u1100') && wideGlyph(ch);
    if (this.x >= this.cols - Number(wide)) {
      this.x = 0;
      this.advance();
      row = this.line();
    }
    while (row.length < this.x) row.push(null);
    splitGlyph(row,this.x);
    splitGlyph(row,this.x + (wide ? 2 : 1));
    row[this.x++] = {value:ch,style,wide};
    if (wide) row[this.x++] = continuation;
  }
  remember(line) {
    this.history.push((line || []).map(c => c?.value ?? ' ').join(''));
    if (this.history.length > 1500) this.history.splice(0, 200);
  }
  scroll(start, count, up) {
    const bottom = this.scrollBottom;
    this.lines.length = this.rows;
    for (let n = 0; n < Math.min(count, bottom - start + 1); ++n) {
      const [old] = this.lines.splice(up ? start : bottom, 1);
      if (up && !start && !this.primary) this.remember(old);
      this.lines.splice(up ? bottom : start, 0, []);
    }
  }
  advance() {
    if (this.y === this.scrollBottom) this.scroll(this.scrollTop, 1, true);
    else this.y = Math.min(this.rows - 1, this.y + 1);
  }
  alt(on) {
    if (on && !this.primary) {
      this.primary = {lines:this.lines, x:this.x, y:this.y, saved:this.saved, style:this.style,
        scrollTop:this.scrollTop,scrollBottom:this.scrollBottom,rows:this.rows};
      this.lines = [];
      this.saved = null;
      this.scrollTop = 0;
      this.scrollBottom = this.rows - 1;
      this.x = this.y = 0;
    } else if (!on && this.primary) {
      const {rows,...primary} = this.primary;
      Object.assign(this,primary);
      this.primary = null;
      if (rows !== this.rows) {
        this.scrollTop = 0;
        this.scrollBottom = this.rows - 1;
      }
    }
  }
  csi(code) {
    const params = this.params.replace(/^\?/, '').split(';').map(v => Math.max(0, Math.min(9999, parseInt(v,10) || 0)));
    const [value, col] = params;
    const n = value || 1;
    if ('ABCDEFGdfHJKXP@'.includes(code)) this.clamp();
    if ('JKXP@'.includes(code)) {
      const row = this.line();
      if (code === 'X' || code === 'P' || code === '@' || !value) splitGlyph(row,this.x);
      if (code === 'X' || code === 'P') splitGlyph(row,this.x+n);
      if (code === '@' && this.cols-n > this.x) splitGlyph(row,this.cols-n);
      if ((code === 'J' || code === 'K') && value === 1) splitGlyph(row,this.x+1);
    }
    switch (code) {
      case 'A': this.y -= n; break;
      case 'B': this.y += n; break;
      case 'C': this.x += n; break;
      case 'D': this.x -= n; break;
      case 'E': this.x = 0; this.y += n; break;
      case 'F': this.x = 0; this.y -= n; break;
      case 'G': this.x = n - 1; break;
      case 'd': this.y = n - 1; break;
      case 'H': case 'f': this.x = (col || 1) - 1; this.y = n - 1; break;
      case 'J':
        if (value === 3) this.history = [];
        if (value === 2) this.lines = [];
        if (value === 0) {this.lines.length = this.y + 1; this.line().splice(this.x);}
        if (value === 1) {this.lines.fill(null,0,this.y); this.line().fill(null,0,this.x+1);}
        break;
      case 'K':
        if (!value) this.line().splice(this.x);
        else if (value === 1) this.line().fill(null,0,this.x+1);
        else if (value === 2) this.lines[this.y] = [];
        break;
      case 'X': this.line().fill(null,this.x,this.x+n); break;
      case 'P': this.line().splice(this.x,n); break;
      case '@': this.line().splice(this.x,0,...Array(Math.min(n,this.cols)).fill(null)); this.line().length=this.cols; break;
      case 'r': this.scrollTop = Math.min(this.rows-1,n-1); this.scrollBottom = Math.min(this.rows,col || this.rows)-1; this.x = this.y = 0; break;
      case 'S': case 'T': this.scroll(this.scrollTop,n,code==='S'); break;
      case 'L': case 'M': this.scroll(this.y,n,code==='M'); break;
      case 's': this.saved = [this.x,this.y]; break;
      case 'u': [this.x,this.y] = this.saved || [0,0]; break;
      case 'h': case 'l':
        if (this.params.startsWith('?')) {
          const on = code === 'h';
          for (const mode of params) {
            if (mode === 1) this.application = on;
            if (mode === 25) this.cursor = on;
            if ([47,1047,1049].includes(mode)) this.alt(on);
            if (mode === 2004) this.bracketed = on;
          }
        }
        break;
      case 'm':
        for (let i=0; i<params.length; ++i) {
          const p=params[i];
          if ([0,27,39].includes(p)) this.style = '';
          else if (p === 7) this.style = 'reverse';
          else if ((p>=30 && p<=37) || (p>=90 && p<=97)) this.style = 'fg'+(p%10);
          else if (p===38 || p===48) i += params[i+1]===2 ? 4 : 2;
        }
        return; // Colour changes preserve pending wrap at the right edge.
    }
    this.clamp();
  }
  write(text) {
    for (const ch of text) {
      if (this.mode === 'string') {
        if (ch === '\x07' || (this.escaped && ch === '\\')) this.mode = 'text';
        this.escaped = ch === '\x1b';
      } else if (ch === '\x1b') this.mode = 'esc';
      else if (this.mode === 'esc') {
        this.mode = 'text';
        if (ch === '[') {this.mode = 'csi'; this.params = '';}
        else if (']P_X^'.includes(ch)) {this.mode = 'string'; this.escaped = false;}
        else if (ch === '(' || ch === ')') this.mode = 'charset';
        else if (ch === '7') this.saved = [this.x,this.y];
        else if (ch === '8') this.csi('u');
        else if (ch === 'D') this.advance();
        else if (ch === 'M') {
          if (this.y === this.scrollTop) this.scroll(this.scrollTop,1,false);
          else this.y = Math.max(0,this.y-1);
        }
      } else if (this.mode === 'charset') this.mode = 'text';
      else if (this.mode === 'csi') {
        if (ch >= '@' && ch <= '~') {this.csi(ch); this.mode='text';}
        else if (this.params.length<80) this.params+=ch;
      } else if (ch === '\r') this.x=0;
      else if (ch === '\n') {this.clamp(); this.advance();}
      else if (ch === '\b') this.x=Math.max(0,Math.min(this.x,this.cols-1)-1);
      else if (ch === '\t') this.x=Math.min(this.cols-1,this.x+8-this.x%8);
      else if (ch >= ' ' && !/[\x7f-\x9f\u202a-\u202e\u2066-\u2069]/.test(ch)) {
        this.print(ch);
      }
    }
    this.redraw();
  }
  redraw() {
    if (this.frame || this.restoring) return;
    this.frame = requestAnimationFrame(() => {
      this.frame = null;
      const el = this.display;
      const scroll = el.scrollTop + el.clientHeight + 30 >= el.scrollHeight;
      const fragment = document.createDocumentFragment();
      if (this.history.length && !this.primary) fragment.append(this.history.join('\n')+'\n');
      for (let y=0; y<=Math.max(this.y,Math.min(this.rows,this.lines.length)-1); y++) {
        if (y) fragment.append('\n');
        const row=this.lines[y] || [];
        let style='', chunk='';
        const flush = () => {
          if (chunk) fragment.append(style ? node('span',chunk,style) : chunk);
          chunk='';
        };
        for (let x=0; x<Math.min(this.cols,Math.max(row.length,y===this.y ? this.x+1 : 0)); x++) {
          if (row[x] === continuation) continue;
          const wide = row[x]?.wide;
          const value = wide && x+1 === this.cols ? ' ' : row[x]?.value || ' ';
          const next = row[x]?.style || '';
          const pos = Math.min(this.cols-1,this.x);
          const cursor = this.cursor && y===this.y && (x===pos || (wide && x+1===pos));
          if (cursor || wide) {
            flush();
            const glyph = node(cursor ? 'mark' : 'span',value,cursor ? '' : next);
            if (wide && x+1<this.cols) glyph.classList.add('double-cell');
            fragment.append(glyph);
          } else {
            if (style!==next) {flush(); style=next;}
            chunk+=value;
          }
        }
        flush();
      }
      el.replaceChildren(fragment);
      if (scroll) el.scrollTop=el.scrollHeight;
    });
  }
  dispose() { cancelAnimationFrame(this.frame); this.frame=null; }
}

// Keep only one cleanly detached view in this document. The streaming
// decoder may still hold part of a glyph. Never cache input, keys or requests.
let terminalView;
function expireTerminalView(leases) {
  if (terminalView && !leases.some(l=>l.id===terminalView.id && l.run===terminalView.run && l.state==='busy')) {
    terminalView=undefined;
  }
}

async function attachTerminal(lease) {
  const dialog = $('terminal'), status = $('terminal-status'), keyboard = $('keyboard');
  if (dialog.open || !latest?.submit) return;
  $('terminal-title').textContent = lease.session + ' · ' + lease.target;
  $('screen').replaceChildren();
  const saved = terminalView?.id===lease.id && terminalView.run===lease.run ? terminalView : null;
  terminalView=undefined;
  let screen = saved?.screen || new TerminalScreen($('screen'));
  let decoder = saved?.decoder || new TextDecoder();
  const encoder = new TextEncoder();
  const abort = new AbortController();
  let attachment, sequence=0, offset, length, sending=false, done=false, closing=false, pending=[];
  $('detach').textContent='Detach';
  keyboard.disabled=true;
  status.textContent='Connecting…';
  dialog.showModal();
  const observer = new ResizeObserver(() => {
    if (!attachment || done || closing) return;
    const {rows,cols} = screen;
    const size = screen.resize();
    if (rows !== size.rows || cols !== size.columns) queue(size);
  });
  function end(message) {
    if (done) return;
    done=true;
    keyboard.disabled=true;
    observer.disconnect();
    abort.abort();
    pending=[];
    status.textContent=message;
    $('detach').textContent='Close';
  }
  const uncertain = () => end('Connection lost. Check the session before repeating any input.');
  function queue(action) {
    if (done || !attachment) return;
    if (pending.length >= 256) return uncertain();
    pending.push(action);
    pump();
  }
  function detached() {
    if (done) return;
    terminalView={id:lease.id,run:lease.run,screen,decoder,offset};
    end('Detached');
    dialog.close();
  }
  async function pump() {
    if (sending || done || !pending.length) return;
    sending=true;
    const action=pending.shift();
    const packet={sequence:++sequence, action};
    try {
      const response=await request('/v1/terminals/'+attachment, 'POST', {'Content-Type':'application/json'}, JSON.stringify(packet));
      if (!response.ok || (await response.json()).sequence!==packet.sequence) throw new Error();
      if (action.detach) detached();
    } catch {uncertain();}
    sending=false;
    pump();
  }
  function type(text) {
    if (!attachment || done || closing) return;
    const bytes=encoder.encode(text);
    if (bytes.length>65536) {status.textContent='Paste up to 64 KiB at a time.';return;}
    for (let i=0;i<bytes.length;i+=4096) {
      queue({data:btoa(String.fromCharCode(...bytes.subarray(i,i+4096)))});
    }
  }
  function detach() {
    if (done || !attachment) {dialog.close();return;}
    if (closing) return;
    closing=true;
    status.textContent='Detaching…';
    queue({detach:true});
  }
  $('detach').onclick=detach;
  dialog.oncancel=e=>{e.preventDefault();detach();};
  dialog.onclose=()=>{
    end('Detached');
    screen.dispose();
    $('screen').replaceChildren();
    keyboard.value='';
    keyboard.onkeydown=keyboard.oninput=keyboard.onpaste=null;
    $('detach').onclick=$('screen').onclick=$('terminal-keys').onclick=null;
    dialog.oncancel=dialog.onclose=null;
  };
  $('screen').onclick=()=>{if (!window.getSelection().toString()) keyboard.focus();};
  $('terminal-keys').onclick=e=>{
    if (!e.target.dataset.key) return;
    type(String.fromCharCode(Number(e.target.dataset.key)));
    keyboard.focus();
  };
  keyboard.onkeydown=e=>{
    if (e.metaKey || e.isComposing) return;
    const arrows={ArrowUp:'A',ArrowDown:'B',ArrowRight:'C',ArrowLeft:'D'};
    const keys={Enter:'\r',Backspace:'\x7f',Escape:'\x1b',Tab:'\t',Home:'\x1b[H',End:'\x1b[F',
      Delete:'\x1b[3~',PageUp:'\x1b[5~',PageDown:'\x1b[6~',Insert:'\x1b[2~'};
    if (e.ctrlKey && e.key===']') {e.preventDefault();detach();return;}
    if (e.shiftKey && (e.key==='Tab'||e.ctrlKey)) return;
    let input = keys[e.key];
    if (arrows[e.key]) input='\x1b'+(screen.application?'O':'[')+arrows[e.key];
    if (e.ctrlKey && e.key.length===1) input=String.fromCharCode(e.key.toUpperCase().charCodeAt(0)&31);
    else if (e.altKey && e.key.length===1) input='\x1b'+e.key;
    if (input) {e.preventDefault();type(input);}
  };
  keyboard.oninput=e=>{
    if (e.isComposing) return;
    type(keyboard.value);
    keyboard.value='';
  };
  keyboard.onpaste=e=>{
    e.preventDefault();
    const text=e.clipboardData.getData('text/plain').replace(/\r\n?/g,'\n');
    if (/[\x00-\x08\x0b-\x1f\x7f]/.test(text)) {status.textContent='Paste contains control characters.';return;}
    if (text.includes('\n') && !window.confirm('Paste multiple lines into the terminal? This can run commands.')) return;
    type(screen.bracketed?'\x1b[200~'+text+'\x1b[201~':text);
  };
  function event(kind, data) {
    if (done) return;
    if (kind==='restoring') {
      if (data.run!==lease.run || offset!==undefined || !Number.isSafeInteger(data.length) || data.length<0) throw new Error();
      if (data.offset===0 && saved) {
        screen=new TerminalScreen($('screen'));
        decoder=new TextDecoder();
      } else if (data.offset!==(saved?.offset || 0)) throw new Error();
      length=data.length;
      offset=data.offset;
      screen.restoring=true;
      status.textContent='Restoring terminal…';
    } else if (kind==='geometry') {
      if (!screen.restoring || data.offset!==offset ||
          ![data.rows,data.columns].every(n=>Number.isInteger(n) && n>0 && n<=65535)) throw new Error();
      screen.dimensions(data.rows,data.columns);
    } else if (kind==='attached') {
      if (!screen.restoring || data.run!==lease.run || !/^[a-f0-9]{32}$/.test(data.attachment) ||
          data.offset!==offset || offset!==length) throw new Error();
      screen.restoring=false;
      attachment=data.attachment;
      keyboard.disabled=false;
      status.textContent='Connected · Ctrl ] detaches. Terminal output is saved in the run log.';
      keyboard.focus();
      queue(screen.resize());
      screen.redraw();
      observer.observe($('screen'));
    } else if (kind==='output') {
      if (offset===undefined || data.offset!==offset) throw new Error();
      const bytes=Uint8Array.from(atob(data.data), c=>c.charCodeAt(0));
      offset+=bytes.length;
      screen.write(decoder.decode(bytes,{stream:true}));
      if (screen.restoring && length) status.textContent='Restoring terminal… '+Math.floor(100*offset/length)+'%';
    } else if (kind==='ended') {
      screen.write(decoder.decode());
      end('Session ended · '+(data.exit==null ? data.state : 'Exit '+data.exit));
    } else if (kind==='detached') {
      detached();
    }
  }
  try {
    const resume=saved?.offset ? '?from='+saved.offset : '';
    const response=await fetch('/v1/sessions/'+lease.id+'/restore'+resume,{method:'POST',headers:{Authorization:'Bearer '+token},
      credentials:'omit',redirect:'error',signal:abort.signal});
    if (!response.ok) return end('Unable to attach. Check that the session is running and no other keyboard is connected.');
    const reader=response.body.pipeThrough(new TextDecoderStream()).getReader();
    let buffer='', lastYield=performance.now();
    while (!done) {
      const chunk=await reader.read();
      if (chunk.done) break;
      buffer+=chunk.value;
      const events=buffer.split('\n\n');
      buffer=events.pop();
      for (const item of events) {
        if (screen.restoring && performance.now()-lastYield>30) {
          await new Promise(resolve=>setTimeout(resolve,0));
          lastYield=performance.now();
        }
        const [kind,line]=item.split('\n');
        if (kind.startsWith('event: ') && line?.startsWith('data: ')) event(kind.slice(7),JSON.parse(line.slice(6)));
      }
    }
    if (!done) uncertain();
  } catch {uncertain();}
}
