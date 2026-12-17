// Exercise the same streaming parser as the browser, without a DOM or network.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';

const source = readFileSync(new URL('../src/api/terminal.js', import.meta.url),'utf8');
const Screen = runInNewContext(source + '\nTerminalScreen', {requestAnimationFrame:() => 1});
const line = (s,n=0) => s.lines[n].map(c => c?.value ?? ' ').join('');

test('a packet boundary can fall anywhere in a grapheme', () => {
  const text = 'Cafe\u0301 東京 👩🏽‍💻🇮🇪❤️';
  const s = new Screen();
  for (const ch of text) s.write(ch);
  assert.equal(line(s),text);
  assert.equal(s.x,16);
  s.write('a'+'\u0301'.repeat(1024)+'b');
  assert.equal(s.x,18);
  assert(line(s).endsWith('b'));
  assert(line(s).length < 100);
});

test('a wide glyph wraps as a unit, even when the second cell arrives later', () => {
  const s = new Screen();
  s.cols = 4;
  s.write('abc❤');
  s.write('\ufe0f語\x1b[32mZ');
  assert.equal(line(s).trimEnd(),'abc');
  assert.equal(line(s,1),'❤️語');
  assert.equal(line(s,2),'Z');
  assert.equal(s.lines[2][0].style,'fg2');
});

test('overwriting or deleting either half of a wide glyph leaves no orphan', () => {
  for (const [edit,expected] of [['X','a Xb'],['\x1b[X','a  b'],['\x1b[P','a b'],
    ['\x1b[1K','   b'],['\x1b[1G\x1b[2X','   b'],['\x1b[2GQ','aQ b']]) {
    const s = new Screen();
    s.write('a東b\x1b[3G'+edit);
    assert.equal(line(s),expected);
  }
});

test('editing the last column preserves intact wide cells on the left', () => {
  const s = new Screen();
  s.cols = 5;
  s.write('東京Z\x1b[2@!');
  assert.equal(line(s),'東京!');
  s.write('\x1b[1D?');
  assert.equal(line(s),'東 ?!');
});

test('the alternate screen restores the shell cursor, margins, style and text', () => {
  const s = new Screen();
  s.write('\x1b[2;20r\x1b[32mone\x1b7!');
  s.write('\x1b[?1049;25h\x1b[4;9r\x1b[31mtemporary\x1b7');
  s.write('\x1b[?1049l\x1b8?');
  assert.equal(line(s),'one?');
  assert.equal(s.lines[0][3].style,'fg2');
  assert.equal(s.scrollTop,1);
  assert.equal(s.scrollBottom,19);
});

test('private modes for arrows, cursor and bracketed paste survive split sequences', () => {
  const s = new Screen();
  s.write('\x1b[?1;20');
  s.write('04h\x1b[?25l');
  assert(s.bracketed && s.application && !s.cursor);
  s.write('\x1b[?1;2004l\x1b[?25h');
  assert(!s.bracketed && !s.application && s.cursor);
});

test('split control strings stay out of text and history', () => {
  const s = new Screen();
  s.rows = 2;
  s.scrollBottom = 1;
  s.write('猫\x1b]52;ignored');
  s.write('\x1b');
  s.write('\\!\r\nline\r\nnext');
  assert.equal(s.history[0],'猫!');
  assert.equal(line(s),'line');
  assert.equal(line(s,1),'next');
});

test('restore follows the original widths without painting a partial screen', () => {
  const s = new Screen();
  s.restoring = true;
  s.dimensions(4,5);
  s.write('12345xyz');
  s.dimensions(4,12);
  s.write('\x1b[?1049h\x1b[?2004h\x1b[3;4H\x1b[3');
  assert.equal(s.frame,undefined);
  s.restoring = false;
  s.write('2m!');
  assert.equal(s.lines[2][3].style,'fg2');
  assert(s.bracketed && s.frame);
  s.write('\x1b[?1049l!');
  assert.equal(line(s),'12345');
  assert.equal(line(s,1),'xyz!');
});

test('shrinking a full screen keeps the shell prompt and discards clipped rows', () => {
  const s = new Screen();
  s.dimensions(3,10);
  s.write('a\r\nb\r\nprompt\x1b[?1049hhead\r\nbody\r\ntail');
  s.dimensions(2,10);
  s.dimensions(5,12);
  assert.equal(line(s),'head');
  assert.equal(s.lines.length,2);
  s.write('\x1b[?1049l!');
  assert.equal(s.history[0],'a');
  assert.equal(line(s),'b');
  assert.equal(line(s,1),'prompt!');
});
