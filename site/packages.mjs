import {createHash} from 'node:crypto';
import {basename} from 'node:path';
import {lstatSync,readFileSync} from 'node:fs';

// Staging accepts only the archives that passed the platform checks.
const verifiedLinux=new Map([
  ['Crosstown-0.1.0-linux-arm64.tar.gz','1945fa4c803a0f6035ff8f8d7f753a76e8aaf9d1178acd3cf1be812d5032d3e8'],
  ['Crosstown-0.1.0-linux-x64.tar.gz','64d883a71326d4fea8ade7c21bd9122ad3ce672afb9d37fa70622f0db157ec9d']
]);
const notarised = new Map([
  ['Crosstown-0.1.0-macOS-arm64.zip','cf499b43d32b0edfa606549d63472dc9b33faf87fcb032852091cf0936228ce4']
]);
// Share the same download markup between the local server and the staged site.
export function packages(archive,linuxArm,linuxX64,release=false,intelMac){
  const downloads=new Map();
  function panel(path,platform,label){
    if(!path){
      if(release)throw Error('Missing archive for '+platform);
      return '';
    }
    const mac=platform.startsWith('macOS-'),name=basename(path);
    const file=name.match(/^Crosstown-(\d+\.\d+\.\d+)-(macOS-arm64|macOS-x64|linux-arm64|linux-x64)(-preview)?(\.zip|\.tar\.gz)$/);
    if(!file || file[2]!==platform || file[4]!== (mac?'.zip':'.tar.gz') || !lstatSync(path).isFile())
      throw Error('Expected a Crosstown archive for '+platform);
    const verified=mac && notarised.has(name);
    if(mac && !file[3] && !verified)throw Error('Unknown Mac release');
    const bytes=readFileSync(path);
    const digest=createHash('sha256').update(bytes).digest('hex');
    if(verified && notarised.get(name)!==digest) throw Error('Notarised archive digest mismatch');
    if(release && mac && !verified) throw Error('A notarised Mac app is required');
    const version=file[1];
    const download=mac?name:name.replace('-preview.tar.gz','.tar.gz');
    if(release && !mac && verifiedLinux.get(download)!==digest) throw Error('Unverified Linux download');
    const route='/downloads/'+download;
    downloads.set(route,{bytes,type:mac?'application/zip':'application/gzip'});
    const status=verified?'Developer ID signed and notarised':mac?'Ad hoc signature':'Unsigned';
    return `<div class="download"><a href="${route}" download>Download for ${label} ↓</a>
      <small>v${version} · ${(bytes.length/1048576).toFixed(1)} MiB · ${status}</small>
      <details><summary>SHA-256</summary><code>${digest}</code></details></div>`;
  }
  const mac=panel(archive,'macOS-arm64','Apple Silicon')+(intelMac ? panel(intelMac,'macOS-x64','Intel Mac') : '');
  const linux=panel(linuxX64,'linux-x64','Linux x86-64')+panel(linuxArm,'linux-arm64','Linux ARM64');

  function inject(html){
    if(intelMac) html=html.replace('Crosstown runs on Apple Silicon.', 'Open <strong>About This Mac</strong>. Choose <strong>Apple Silicon</strong> for an Apple chip or <strong>Intel Mac</strong> for an Intel processor.');
    return html.replace('<h2 id="get-the-mac-app">Get the Mac app</h2>',heading=>heading+mac)
      .replace('<h2 id="get-the-linux-app">Get the Linux app</h2>',heading=>heading+linux);
  }
  return {downloads,inject};
}
