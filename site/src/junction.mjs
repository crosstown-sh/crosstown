import * as T from 'three';
import {fleet, pose, period} from './traffic.mjs';
import {setPiece, vehicle} from './model.mjs';

export function mount(stage, button, poster) {
  const scene = new T.Scene();
  const camera = new T.OrthographicCamera(-12,12,9,-9,.1,90);
  camera.position.set(7,20,20);
  camera.lookAt(0,.55,0);
  camera.updateMatrixWorld();
  const renderer = new T.WebGLRenderer({alpha:true,antialias:true,powerPreference:'low-power'});
  renderer.setPixelRatio(Math.min(2, window.devicePixelRatio));
  renderer.shadowMap.enabled=true;
  renderer.shadowMap.type=T.PCFShadowMap;
  const key = new T.DirectionalLight(0xffefd7,2.28);
  key.position.set(-5,17,8);
  key.castShadow = true;
  Object.assign(key.shadow.camera,{left:-14,right:14,top:14,bottom:-14,near:.1,far:42});
  key.shadow.mapSize.set(1024,1024);
  key.shadow.normalBias=.022;
  key.shadow.bias=-.0004;
  const rim = new T.DirectionalLight(0xf7fbff,1.44);
  rim.position.set(2,6,-8);
  scene.add(new T.HemisphereLight(0xfafcff,0x766c63,1.62),key,rim);
  const ground = new T.Mesh(new T.PlaneGeometry(60,60),new T.ShadowMaterial({opacity:.47}));
  ground.rotation.x=-Math.PI/2;
  ground.position.y=-.95;
  ground.receiveShadow=true;
  scene.add(ground);
  const setTime=setPiece(scene);
  const canvas=renderer.domElement;
  stage.append(canvas);
  const cars = fleet.map(car=>{
    const label=document.createElement('span');
    label.className='car-label';
    label.textContent=car.command;
    label.style.setProperty('--car',car.color);
    stage.append(label);
    return {car,body:vehicle(scene,car),label};
  });
  let w,h,frame,last=0,time=1.75,shown=false,paused=false;
  const pos=new T.Vector3(), up=new T.Vector3(0,1,0);
  const aim=new T.Vector3();
  function paint(t) {
    setTime(t);
    const labels=[];
    for(const {car,body,label} of cars){
      const {position,direction}=pose(t,car);
      body.position.copy(position);
      body.position.y+=.045;
      body.lookAt(aim.copy(position).add(direction));
      pos.copy(position).addScaledVector(up,.97).project(camera);
      const x=(pos.x+1)*w/2, y=(1-pos.y)*h/2;
      // Preserve the crossing and avoid labels overlapping as queues compress.
      const width=label.offsetWidth;
      const hide=labels.length >= (w<500?3:5) || x<width/2+3 || x>w-width/2-3 || y<49 ||
        Math.hypot(position.x,position.z)<2.1 ||
        (Math.abs(x-w*.45)<width/2+32 && Math.abs(y-h*.39)<60) ||
        labels.some(p=>Math.abs(p.x-x)<(p.width+width)/2+7 && Math.abs(p.y-y)<46);
      label.style.visibility=hide?'hidden':'visible';
      if(!hide){
        labels.push({x,y,width});
        label.style.transform=`translate3d(${x-width/2}px,${y-45}px,0)`;
      }
    }
    renderer.render(scene,camera);
  }
  function resize() {
    w=stage.clientWidth; h=stage.clientHeight;
    renderer.setSize(w,h,false);
    const width=Math.max(23.9,14.9*w/h);
    camera.left=-width/2; camera.right=width/2;
    camera.top=width*h/w/2; camera.bottom=-camera.top;
    camera.updateProjectionMatrix();
    paint(time);
  }
  const tick=now=>{
    if(last && now-last<30){frame=requestAnimationFrame(tick);return;}
    time=(time+(last?Math.min((now-last)/1000,.1):0))%period;
    last=now;
    paint(time);
    frame=requestAnimationFrame(tick);
  };
  function playback(){
    cancelAnimationFrame(frame);
    last=0;
    if(!paused && shown && !document.hidden) frame=requestAnimationFrame(tick);
    button.setAttribute('aria-label',paused?'Play traffic':'Pause traffic');
    button.dataset.play=String(paused);
  }
  const visibility=new IntersectionObserver(([entry])=>{shown=entry.isIntersecting;playback();});
  const sizes=new ResizeObserver(resize);
  resize();
  stage.classList.add('rendering');
  if(poster){
    stage.dataset.poster=canvas.toDataURL('image/webp',.95);
    return;
  }
  sizes.observe(stage); visibility.observe(stage);
  document.addEventListener('visibilitychange',playback);
  button.onclick=()=>{paused=!paused;playback();};
  const stop=()=>{paused=true;playback();};
  matchMedia('(prefers-reduced-motion: reduce)').addEventListener('change',e=>{if(e.matches)stop();});
  canvas.addEventListener('webglcontextlost',()=>{
    stop();visibility.disconnect();sizes.disconnect();
    stage.classList.remove('rendering');
    button.hidden=true;
  });
  button.hidden=false;
  playback();
}
