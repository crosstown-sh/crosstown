// Create a self-contained site in a new directory. No publishing credentials
// or network access are needed. Only approved archives enter this build.
import {cpSync,mkdirSync,mkdtempSync,readFileSync,writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import {packages} from './packages.mjs';

const {downloads,inject}=packages(process.env.XT_PREVIEW_APP,process.env.XT_PREVIEW_LINUX_ARM64,
  process.env.XT_PREVIEW_LINUX_X64,true,process.env.XT_PREVIEW_APP_INTEL);
const dist=fileURLToPath(new URL('dist/',import.meta.url));
const parent=fileURLToPath(new URL('../target/',import.meta.url));
// These downloads predate Connections. Keep the quickstart, navigation,
// styles and search index together so they describe the installed CLI.
const release=fileURLToPath(new URL('releases/0.1.0/',import.meta.url));
const docs=inject(readFileSync(join(release,'docs/index.html'),'utf8'));
for(const route of downloads.keys()){
  if(!route.startsWith('/downloads/Crosstown-0.1.0-'))throw Error('Missing matching release guides for '+route);
  if(!docs.includes('href="'+route+'" download'))throw Error('Missing download '+route);
}
mkdirSync(parent,{recursive:true});
const directory=mkdtempSync(join(parent,'site-release-'));
cpSync(release,directory,{recursive:true});
cpSync(join(dist,'assets'),join(directory,'assets'),{recursive:true,force:false,
  filter:source=>!source.endsWith('/connections.png')});
mkdirSync(join(directory,'downloads'));
for(const [route,{bytes}] of downloads){
  writeFileSync(join(directory,route),bytes,{flag:'wx'});
}
writeFileSync(join(directory,'docs/index.html'),docs);
console.log('Staged website in '+directory);
