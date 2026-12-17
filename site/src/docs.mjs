import './stars.mjs';
const input=document.querySelector('aside input[type=search]'), matches=document.querySelector('#matches');
const topics=document.querySelector('aside nav');
const active=topics.querySelector('[aria-current]');
if(active) topics.scrollLeft=active.offsetLeft-topics.offsetLeft-20;
let index;
input.onfocus=()=>{index??=fetch('/assets/search.json').then(r=>r.json()).catch(()=>[]);};
input.oninput=async()=>{
  input.onfocus();
  const data=await index;
  const query=input.value.trim().toLowerCase();
  matches.hidden=!query;
  topics.hidden=!!query;
  matches.replaceChildren();
  if(!query)return;
  for(const {label,href,search} of data) {
    const at=search.toLowerCase().indexOf(query);
    if(at<0 && !label.toLowerCase().includes(query)) continue;
    const link=document.createElement('a');
    link.href=href;link.textContent=label;
    const small=document.createElement('small');
    small.textContent=search.slice(Math.max(0,at-29),at+48);
    link.append(small);matches.append(link);
  }
  if(!matches.childNodes.length) matches.textContent='No results';
};
document.addEventListener('keydown',event=>{
  if(event.key==='/' && !event.target.closest('input,textarea,[contenteditable]') && !event.metaKey && !event.ctrlKey){
    event.preventDefault();input.focus();
  }
  if(event.key==='Escape' && document.activeElement===input){
    input.value='';input.oninput();input.blur();
  }
  if(event.key==='Enter' && document.activeElement===input)matches.querySelector('a')?.click();
});
for(const button of document.querySelectorAll('.copy')) {
  button.onclick=async()=>{
    const code=button.closest('.sample').querySelector('code');
    try {
      await navigator.clipboard.writeText(code.textContent);
      button.textContent='Copied';
    }catch{
      const selection=getSelection(),range=document.createRange();
      range.selectNodeContents(code);selection.removeAllRanges();selection.addRange(range);
      button.textContent='Selected';
    }
    setTimeout(()=>button.textContent='Copy',2000);
  };
}

const library=document.querySelector('#library');
if(library){
  const tools=library.querySelector('.service-tools');
  const search=tools.querySelector('input'), total=tools.querySelector('output');
  const filters=[...tools.querySelectorAll('button')];
  const cards=[...library.querySelectorAll('details.service')];
  const more=library.querySelector('.expand-list'), empty=library.querySelector('.no-services');
  let group='',expanded=false;
  function show(){
    const terms=search.value.toLowerCase().trim().split(/\s+/);
    const filtered=!!group || !!terms[0];
    let found=0;
    for(const card of cards){
      const text=[card.id.slice(8),card.dataset.category,card.querySelector('strong').textContent,card.querySelector('small').textContent].join(' ').toLowerCase();
      const match=(!group || card.dataset.category===group) && terms.every(t=>text.includes(t));
      if(match)found++;
      card.hidden=!match || (!filtered && !expanded && found>6);
      if(card.hidden)card.open=false;
    }
    for(const b of filters)b.setAttribute('aria-pressed',String(b.dataset.group===group));
    total.textContent=filtered?found+' of '+cards.length:cards.length+' services';
    more.hidden=filtered || found<=6;
    more.textContent=expanded?'Show fewer':'Show all '+cards.length+' connections';
    empty.hidden=found!==0;
  }
  function clear(){
    group='';expanded=false;search.value='';show();search.focus();
  }
  filters.forEach(b=>b.onclick=()=>{group=b.dataset.group;expanded=false;show();});
  search.oninput=show;
  search.onkeydown=e=>{
    if(e.key==='Escape') {e.preventDefault();clear();}
    if(e.key==='Enter'){
      e.preventDefault();
      const first=cards.find(c=>!c.hidden);
      if(first){first.open=true;first.querySelector('summary').focus();}
    }
  };
  empty.querySelector('button').onclick=clear;
  more.onclick=()=>{
    expanded=!expanded;show();
    if(!expanded)tools.scrollIntoView({block:'nearest'});
  };
  function reveal(){
    const card=cards.find(c=>'#'+c.id===location.hash);
    if(card){
      search.value='';group='';expanded=true;show();
      card.open=true;card.scrollIntoView({block:'start'});
    }
  }
  tools.hidden=false;
  show();
  reveal();
  window.addEventListener('hashchange',reveal);
}
