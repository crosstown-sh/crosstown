import './stars.mjs';
import './copy.mjs';
const stage = document.querySelector('.scene'), button=document.querySelector('.play');
const reduced = matchMedia('(prefers-reduced-motion: reduce)');
const poster = new URLSearchParams(location.search).has('poster');
async function start(){
  try {
    const {mount}=await import('./junction.mjs');
    mount(stage,button,poster);
  } catch (error) {
    stage.classList.remove('rendering');
    button.hidden=true;
    console.warn('Using the still junction',error);
  }
}
if(!reduced.matches || poster) start();
else {
  button.hidden=false;
  button.dataset.play='true';
  button.setAttribute('aria-label','Play traffic');
  button.onclick=start;
}

// A small, deterministic queue. Hosts have equal speed and jobs take one
// slot each. Changing the comparison restarts the same batch from zero.
const jobs=['cargo test','pnpm build','go test ./…','pytest'].map((command,i)=>{
  const row=document.createElement('div');
  row.className='qrow';
  row.innerHTML='<code></code><span></span><span></span><i></i>';
  row.firstChild.textContent=command.replace('…','...');
  document.querySelector('#jobs').append(row);
  return {row,duration:[7,5,6,4][i]};
});
const choices=document.querySelectorAll('[data-slots]'), result=document.querySelector('#result');
let mode=2, timer, hasPlayed=false;
function replay(run=true){
  clearInterval(timer);
  document.querySelector('#fleet-summary').textContent=mode+' slots';
  for(const option of choices) option.setAttribute('aria-pressed',String(Number(option.dataset.slots)===mode));
  const free=Array(mode).fill(0);
  for(const job of jobs){
    job.start=Math.min(...free);
    const slot=free.indexOf(job.start);
    job.end=job.start+job.duration;
    free[slot]=job.end;
    job.machine=slot<2?'Laptop':'Worker';
  }
  const start=performance.now();
  function draw(){
    const elapsed=run ? (performance.now()-start)/1000 : 1;
    let waiting=0,running=0;
    for(const {row,start,end,duration,machine} of jobs){
      const status=elapsed<start?'Queued':elapsed<end?'Running':'Passed';
      waiting+=Number(status==='Queued');
      running+=Number(status==='Running');
      if(row.dataset.state!==status){
        row.dataset.state=status;
        row.children[1].textContent=status==='Queued'?'Waiting':machine;
        row.children[2].textContent=status;
      }
      row.lastChild.style.transform='scaleX('+Math.min(1,Math.max(0,(elapsed-start)/duration))+')';
    }
    const summary=running ? running+' running · '+waiting+' queued' : '4 passed in '+Math.max(...free)+'s';
    if(result.textContent!==summary) result.textContent=summary;
    if(!running) clearInterval(timer);
  }
  draw();
  if(run) timer=setInterval(draw,110);
}
for(const option of choices) option.onclick=()=>{hasPlayed=true;mode=Number(option.dataset.slots);replay();};
document.querySelector('#replay').onclick=()=>{hasPlayed=true;replay();};
replay(false);
const view=new IntersectionObserver(([entry])=>{
  if(entry.isIntersecting && !hasPlayed && !reduced.matches){
    hasPlayed=true;replay();view.disconnect();
  }
},{threshold:.75});
view.observe(document.querySelector('.queue'));
