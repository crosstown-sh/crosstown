import {build} from 'esbuild';
import {readFileSync as read, writeFileSync as write, mkdirSync, copyFileSync, rmSync} from 'node:fs';
import {dirname} from 'node:path';
import {fileURLToPath} from 'node:url';
import {Marked} from 'marked';
import {catalogue,worksWith} from './catalogue.mjs';
process.chdir(fileURLToPath(new URL('.', import.meta.url)));
const text = path => read(path,'utf8');
const escape = str=>str.replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;').replaceAll('"','&quot;');
const dest = path=>'dist/'+path;
const emit = (path,body)=>{mkdirSync(dirname(dest(path)),{recursive:true});write(dest(path),body);};
const copy = (src,out) => copyFileSync(src,dest('assets/'+out));
rmSync('dist',{recursive:true,force:true});
mkdirSync('dist/assets',{recursive:true});
await build({entryPoints:['src/home.mjs','src/docs.mjs'],bundle:true,format:'esm',splitting:true,chunkNames:'[name]-[hash]',outdir:'dist/assets',target:'es2022',minify:true});
copy('src/style.css','style.css');
copy('../assets/Crosstown.icon/Assets/signal.svg','signal.svg');
copy('node_modules/@fontsource-variable/inter/files/inter-latin-wght-normal.woff2','inter.woff2');
copy('node_modules/@fontsource/ibm-plex-mono/files/ibm-plex-mono-latin-500-normal.woff2','plex.woff2');
copy('src/junction.webp','junction.webp');
copy('../docs/images/connections.png','connections.png');
copy('src/share.jpg','share.jpg');
// worker.mjs serves this at /install and /install.sh.
copyFileSync('install.sh',dest('install.sh'));
emit('assets/credits.txt',['three','@fontsource-variable/inter','@fontsource/ibm-plex-mono'].map(pkg=>pkg+'\n'+text('node_modules/'+pkg+'/LICENSE')).join('\n\n'));
// The footer names the licence and links to the README's Licence section, which links both texts.
const licence='MIT or Apache 2.0';
const repo='https://github.com/crosstown-sh/crosstown';
// The public address, for canonical links, share cards and the sitemap.
const origin='https://crosstown.sh';
// Until launch, deploys build with XT_SITE_NOINDEX=1 so search engines skip every page.
const noindex=process.env.XT_SITE_NOINDEX==='1';
const repoName=new URL(repo).pathname.slice(1),project=repoName.split('/')[1];
// GitHub's mark links to the repository; its guidelines allow that use.
// The count appears only when GitHub returns one. See src/stars.mjs.
const stars=`<a class="github-stars" href="${repo}" data-github-stars="${escape(repoName)}" data-name="${escape(project)}" aria-label="Star ${escape(project)} on GitHub"><span><svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M12 .297c-6.63 0-12 5.373-12 12 0 5.303 3.438 9.8 8.205 11.385.6.113.82-.258.82-.577 0-.285-.01-1.04-.015-2.04-3.338.724-4.042-1.61-4.042-1.61C4.422 18.07 3.633 17.7 3.633 17.7c-1.087-.744.084-.729.084-.729 1.205.084 1.838 1.236 1.838 1.236 1.07 1.835 2.809 1.305 3.495.998.108-.776.417-1.305.76-1.605-2.665-.3-5.466-1.332-5.466-5.93 0-1.31.465-2.38 1.235-3.22-.135-.303-.54-1.523.105-3.176 0 0 1.005-.322 3.3 1.23.96-.267 1.98-.399 3-.405 1.02.006 2.04.138 3 .405 2.28-1.552 3.285-1.23 3.285-1.23.645 1.653.24 2.873.12 3.176.765.84 1.23 1.91 1.23 3.22 0 4.61-2.805 5.625-5.475 5.92.42.36.81 1.096.81 2.22 0 1.606-.015 2.896-.015 3.286 0 .315.21.69.825.57C20.565 22.092 24 17.592 24 12.297c0-6.627-5.373-12-12-12"/></svg><span class="star-word">Star</span></span><span class="github-stars-count" aria-hidden="true" hidden><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round"><path d="M12 2l3.09 6.26L22 9.27l-5 4.87 1.18 6.88L12 17.77l-6.18 3.25L7 14.14 2 9.27l6.91-1.01L12 2z"/></svg><span data-count></span></span></a>`;
const brand='<a class="brand" href="/"><span><img src="/assets/signal.svg" alt=""></span>crosstown</a>';
function page({title,description,docs=false,body,path,script=docs?'docs':'home'}) {
  const share=`<meta property="og:type" content="website"><meta property="og:site_name" content="Crosstown"><meta property="og:title" content="${escape(title)}"><meta property="og:description" content="${escape(description)}">
  <meta property="og:image" content="${origin}/assets/share.jpg"><meta property="og:image:width" content="1200"><meta property="og:image:height" content="630"><meta property="og:image:alt" content="Stop build traffic jams. A junction of toy cars at traffic lights."><meta name="twitter:card" content="summary_large_image">`;
  return `<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
  <title>${escape(title)}</title><meta name="description" content="${escape(description)}">${noindex?'<meta name="robots" content="noindex">':''}
  ${path?`<link rel="canonical" href="${origin}${path}"><meta property="og:url" content="${origin}${path}">`:''}${share}
  <meta name="theme-color" content="#101110"><link rel="icon" type="image/svg+xml" href="/assets/signal.svg">
  <link rel="preload" as="font" type="font/woff2" crossorigin href="/assets/inter.woff2">
  <link rel="stylesheet" href="/assets/style.css">${script?`<script type="module" src="/assets/${script}.js"></script>`:''}
  </head><body class="${docs?'manual':'landing'}"><a href="#main" class="skip">Skip to content</a>
  <header class="wrap">${brand}<nav aria-label="Main"><a href="/#queue">How it works</a><a href="/docs/">Docs</a><a href="/#cloud">Cloud</a></nav>
    <div class="header-actions">${stars}<a class="outline" href="${docs?'/#queue':'/docs/'}">${docs?'Try the queue':'Get started'} <span>↗</span></a></div></header>
  <main id="main">${body}</main><footer class="wrap">${brand}<nav><a href="/docs/">Documentation</a><a href="/docs/cloud/">Cloud</a><a href="/assets/credits.txt">Credits</a><a href="${repo}#licence">${licence}</a><a href="${repo}">GitHub ↗</a></nav>
  <p class="made">Open source under ${licence}, by <a href="https://tinytiger.studio">Tiny Tiger Studio</a></p></footer>
  </body></html>`;
}
const home=text('src/home.html').replaceAll('%REPO%',repo).replaceAll('%DOWNLOADS%',repo+'/releases/latest/download/');
if(!home.includes('<!-- works-with -->'))throw Error('Missing the Works with placeholder');
emit('index.html',page({path:'/',title:'Stop build traffic jams · Crosstown',description:'Queue builds and tests from coding agents across local machines, workers and CI. Start locally on macOS or Linux.',body:home.replace('<!-- works-with -->',()=>worksWith(escape))}));
const guide=text('../README.md'),consoleGuide=text('../docs/console.md');
// Only explicitly selected guides are published. Keep private pilot reports out.
function section(title, source=guide) {
  const blocks=new Marked().lexer(source);
  const start=blocks.findIndex(t=>t.type==='heading' && t.raw.trim()===title);
  if(start<0) throw Error('Missing section '+title);
  // Respect code fences, including shell comments that look like headings.
  let end=start+1;
  while(end<blocks.length && blocks[end].type!=='heading') end++;
  return blocks.slice(start+1,end).map(t=>t.raw).join('').trim();
}
const topic = (slug, label, title, md) => ({slug,label,title,md:md ?? section(title),href:'/docs/'+(slug?slug+'/':'')});
const topics=[
  topic('','Quickstart','',text('content/start.md')),
  topic('sharing','Share a machine','## Sharing the local machine'),
  topic('shims','Use shell shims','## Trying interception in one shell',section('## Trying interception in one shell')+'\n\n## Choose overflow workers\n\n'+section('### Letting a busy machine send work over SSH')+'\n\n## Start the queue at login\n\n'+section('## Start the queue at login',consoleGuide)),
  topic('connections','Connections','',text('../docs/connections.md').split('## Extending the library')[0].replace('(images/connections.png)','(/assets/connections.png)')),
  topic('sign-in','Provider sign-in','',text('../docs/provider-login.md').split('## Credential helper contract')[0]),
  topic('targets','Connect a worker','## Adding machines and provider targets'),
  topic('tags','Match capabilities','### Matching capability tags'),
  topic('software','Check installed tools','### Choosing a machine by software'),
  topic('toolchains','Tools on demand','',text('../docs/toolchains.md')),
  topic('sessions','Hold a slot','## Keeping a local or SSH slot'),
  topic('logs','Search run logs','## Debugging with saved output'),
  topic('monitor','Watch output','', '# Watch a run in the browser\n\nLaunch `xt ui` and open the private link in this machine’s browser. Press Ctrl-C in the shell to stop the console.\n\n## Find a run\n\n'+section('## Find a run',consoleGuide)+'\n\n## Watch output\n\n'+section('## Watch output',consoleGuide)),
  topic('results','Test results','## Test results and artifacts'),
  topic('agents','Agent access','## Agents and spending approvals'),
  topic('mcp','Connect MCP','## Connecting an MCP client'),
  topic('amp','Use with Amp','## Using Crosstown with Amp',section('## Using Crosstown with Amp')+'\n\n## Queue Amp’s normal commands\n\n'+section('### Queueing Amp\'s normal commands')+'\n\n## Give Amp the Crosstown tools\n\n'+section('### Giving Amp the Crosstown tools')),
  topic('rules','Agent guide','',text('../docs/agent-rules.md')),
  topic('allowance','Provider usage','## Reconciling a provider allowance',section('## Reconciling a provider allowance')+'\n\n## How the estimate works\n\n'+section('### How the estimate works')),
  topic('cloud','Crosstown Cloud','',text('content/cloud.md'))
];
const slug = s=>s.toLowerCase().replace(/[^\w -]/g,'').replaceAll(' ','-');
const hrefs = Object.fromEntries(topics.filter(t=>t.title).map(t=>['#'+slug(t.title.slice(t.title.indexOf(' ')+1)),t.href]));
hrefs['console.md#choose-overflow-workers']='/docs/shims/#choose-overflow-workers';
hrefs['docs/console.md#watch-output']='/docs/monitor/';
hrefs['docs/connections.md']=hrefs['connections.md']='/docs/connections/';
hrefs['docs/connections.md#choose-a-runner']=hrefs['connections.md#choose-a-runner']='/docs/connections/#choose-a-runner';
hrefs['docs/connections.md#ssh-and-tailnet-devices']=hrefs['connections.md#ssh-and-tailnet-devices']='/docs/connections/#ssh-and-tailnet-devices';
hrefs['docs/connections.md#agent-requests']='/docs/connections/#agent-requests';
hrefs['provider-login.md']=hrefs['docs/provider-login.md']='/docs/sign-in/';
hrefs['docs/connections.md#choose-slots-and-placement']=hrefs['connections.md#choose-slots-and-placement']='/docs/connections/#choose-slots-and-placement';
hrefs['connections.md#use-an-owned-worker-for-overflow']=hrefs['#use-an-owned-worker-for-overflow']='/docs/connections/#use-an-owned-worker-for-overflow';
hrefs['connections.md#review-limits-and-machine-settings']='/docs/connections/#review-limits-and-machine-settings';
hrefs['connections.md#sign-in-to-an-adapter']='/docs/connections/#sign-in-to-an-adapter';
hrefs['docs/agent-rules.md']='/docs/rules/';
hrefs['docs/toolchains.md']='/docs/toolchains/';
hrefs['docs/toolchains.md#register-another-tool']='/docs/toolchains/#register-another-tool';
const groups={'':'Getting started',connections:'Routing',logs:'Debugging',agents:'Agents',allowance:'Usage',cloud:'Hosted'};
for(const [i,doc] of topics.entries()) {
  const parser=new Marked({renderer:{
    link(token){
      const href=hrefs[token.href.replace(/^\.\.\/README\.md#/,'#')] || (/^(\/docs\/|https:\/\/)/.test(token.href)?token.href:null);
      const name=this.parser.parseInline(token.tokens);
      return href?`<a href="${escape(href)}">${name}</a>`:name;
    },
    heading({tokens,depth,text}){
      return `<h${depth} id="${slug(text)}">${this.parser.parseInline(tokens)}</h${depth}>`;
    },
    html({text}){return escape(text);},
    code({text,lang}){
      return `<div class="sample"><div><span>${escape(lang || 'Example')}</span><button class="copy">Copy</button></div><pre><code>${escape(text)}</code></pre></div>`;
    }
  }});
  const source=doc.title?'# '+doc.title.replace(/^#+ /,'')+'\n\n'+doc.md:doc.md;
  // Brackets keep this check from matching its own source in scripts/publish-tree.sh's scan.
  if(/C[P]12r|_platform-ki[t]|mattblai[r]|fo[i]r-io|TTS-\d+|bo[x]3/.test(source)) throw Error('Check for private references in '+doc.slug);
  let content=parser.parse(source);
  if(doc.slug==='connections'){
    const start='<h2 id="choose-slots-and-placement">';
    if(!content.includes(start))throw Error('Missing connection guide heading');
    content=content.replace(start,()=>catalogue(escape)+start);
  }
  const next=topics[i+1];
  const body=`<div class="wrap columns"><aside><label class="search"><span>⌕</span><input type="search" aria-label="Search documentation" placeholder="Search docs"><kbd>/</kbd></label>
  <nav aria-label="Guide topics">${topics.map(t=>`${groups[t.slug]?'<b>'+groups[t.slug]+'</b>':''}<a href="${t.href}" ${t===doc?'aria-current="page"':''}>${t.label}</a>`).join('')}</nav><div id="matches" hidden></div></aside>
  <article class="guide"><div class="eyebrow">Docs <span>/</span> ${doc.label}</div>${content}
  ${next?`<a class="next" href="${next.href}">Next · ${next.label} →</a>`:''}</article></div>`;
  emit(doc.href.slice(1)+'index.html',page({path:doc.href,title:doc.label+' · Crosstown Docs',description:'Crosstown documentation for '+doc.label.toLowerCase()+'.',docs:true,body}));
  doc.search=content.replace(/<[^>]+>/g,' ').replace(/\s+/g,' ').trim()
    .replaceAll('&lt;','<').replaceAll('&gt;','>').replaceAll('&quot;','"').replaceAll('&amp;','&');
}
emit('assets/search.json',JSON.stringify(topics.map(({label,href,search})=>({label,href,search}))));
// The 404 page has no canonical address and loads no script.
emit('404.html',page({title:'Not found · Crosstown',description:'This page does not exist.',script:null,
  body:'<section class="hero wrap missing"><div class="intro"><div class="eyebrow"><i class="dot amber"></i>404</div><h1>Wrong turn.</h1><p>There is no page at this address. Try the docs or the home page.</p><div class="actions"><a class="primary" href="/docs/">Read the docs <span>→</span></a><a class="quiet" href="/">Go home <span>→</span></a></div></div></section>'}));
const routes=['/',...topics.map(t=>t.href)];
emit('sitemap.xml','<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n'+routes.map(r=>'  <url><loc>'+origin+r+'</loc></url>').join('\n')+'\n</urlset>\n');
emit('robots.txt','User-agent: *\nAllow: /\n\nSitemap: '+origin+'/sitemap.xml\n');
console.log('Built the landing page and '+topics.length+' guides.'+(noindex?' Every page asks search engines not to index it.':''));
