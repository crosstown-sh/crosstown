// Show the repository's star count beside the header's Star link. Keep just "Star" when GitHub
// doesn't answer, for example while the repository is private. One request per browser session.
const compact=new Intl.NumberFormat('en',{notation:'compact',maximumFractionDigits:1});
const whole=new Intl.NumberFormat('en');
function cached(key){
  try{return sessionStorage.getItem(key);}catch{return null;}
}
function remember(key,value){
  try{sessionStorage.setItem(key,value);}catch{}
}
async function stars(repository){
  const key='stars:'+repository,known=cached(key);
  if(known==='none')return null;
  if(known!==null && /^\d+$/.test(known))return Number(known);
  try{
    const response=await fetch('https://api.github.com/repos/'+repository,{headers:{Accept:'application/vnd.github+json'}});
    const count=response.ok?(await response.json())?.stargazers_count:null;
    if(!Number.isInteger(count) || count<0)throw Error('No star count');
    remember(key,String(count));
    return count;
  }catch{
    remember(key,'none');
    return null;
  }
}
for(const link of document.querySelectorAll('a[data-github-stars]')){
  const segment=link.querySelector('.github-stars-count'),number=segment?.querySelector('[data-count]');
  if(!number)continue;
  stars(link.dataset.githubStars).then(count=>{
    if(count===null)return segment.remove();
    number.textContent=compact.format(count).toLowerCase();
    link.setAttribute('aria-label',`Star ${link.dataset.name} on GitHub, ${whole.format(count)} ${count===1?'star':'stars'}`);
    segment.hidden=false;
  });
}
