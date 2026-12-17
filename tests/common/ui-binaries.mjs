// A desktop pilot always exercises the client and menu from the same bundle.
import { existsSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const target = fileURLToPath(new URL('../../target/', import.meta.url));
const desktop = process.argv.includes('--desktop');
const parent = process.env.XT_TEST_DESKTOP || join(target, 'desktop-preview');
const folder = process.platform === 'darwin' ? 'Crosstown.app/Contents/MacOS' : 'Crosstown';
// Portable Linux archives keep the programs in bin. A developer install
// from tray/package.py places them at the root instead.
const bin = desktop ? resolve(parent, folder, process.platform === 'linux' && existsSync(resolve(parent,folder,'bin','xt')) ? 'bin' : '.')
  : join(target, process.argv.includes('--debug') ? 'debug' : 'standalone-check/release');
export const xt = join(bin, 'xt');
export const tray = desktop ? join(bin, 'xt-tray') : null;
