import * as T from 'three';
import {RoundedBoxGeometry} from 'three/addons/geometries/RoundedBoxGeometry.js';
import {mergeGeometries} from 'three/addons/utils/BufferGeometryUtils.js';
import {straight, ramp, shortcut, mirror, signal} from './traffic.mjs';

const paint = new Map();
function material(color) {
  if (color.isMaterial) return color;
  if (!paint.has(color)) paint.set(color, new T.MeshStandardMaterial({color,roughness:.84,side:T.DoubleSide}));
  return paint.get(color);
}
const charcoal = 0x222629, glass = 0x3e515b, milk = 0xfff8df, stone = 0xabaaa3, yellow = 0xfdb347;
function mesh(root, shape, shade, x,y,z) {
  const object = new T.Mesh(shape,material(shade));
  object.position.set(x,y,z);
  root.add(object);
  object.castShadow = object.receiveShadow = true;
  return object;
}
function block(root,c,x,y,z,w,h,d,r=0) {
  return mesh(root,r ? new RoundedBoxGeometry(w,h,d,2,r) : new T.BoxGeometry(w,h,d),c,x,y,z);
}
function round(root,c,x,y,z,w,h,d=w) {
  const ball = mesh(root,new T.SphereGeometry(1,16,10),c,x,y,z);
  ball.scale.set(w,h,d);
  return ball;
}
function tube(root,c,x,y,z,r,h,top=r) {
  return mesh(root,new T.CylinderGeometry(top,r,h,16),c,x,y,z);
}
function group(root,x=0,y=0,z=0) {
  const node = new T.Group();
  root.add(node);
  node.position.set(x,y,z);
  return node;
}

// Merge static parts in local space, including the road markings and piers.
function bake(root) {
  const buckets = new Map();
  for (const part of root.children) {
    part.updateMatrix();
    const g = part.geometry.index ? part.geometry.toNonIndexed() : part.geometry;
    g.deleteAttribute('uv');
    g.applyMatrix4(part.matrix);
    if (!buckets.has(part.material)) buckets.set(part.material,[]);
    buckets.get(part.material).push(g);
  }
  root.clear();
  for (const [surface, shapes] of buckets) {
    mesh(root,mergeGeometries(shapes),surface,0,0,0);
  }
}

// A road is a strip swept along the same arc-length curve as the cars.
function strip(root,path,side,c,left,right,low,high,from=0,to=1) {
  const vertices=[],indices=[],count=Math.ceil((to-from)*path.getLength()*6);
  for(let i=0;i<=count;i++) {
    const u = from + (to-from)*i/count;
    const p = mirror(path.getPoint(u),side), d = mirror(path.getTangent(u),side);
    const length = Math.hypot(d.x,d.z);
    for (const [x,y] of [[left,low],[left,high],[right,high],[right,low]]) {
      vertices.push(p.x - d.z*x/length, p.y+y, p.z + d.x*x/length);
    }
    if(i) for(let j=0;j<4;j++){
      const a = (i-1)*4+j, b = (i-1)*4+(j+1)%4;
      indices.push(a,a+4,b, b,a+4,b+4);
    }
  }
  const g = new T.BufferGeometry();
  g.setAttribute('position',new T.Float32BufferAttribute(vertices,3));
  g.setIndex(indices);
  // Keep the deck normals separate from the vertical edges.
  const faces=g.toNonIndexed();
  faces.computeVertexNormals();
  mesh(root,faces,c,0,0,0);
}
function roads(root) {
  for (const side of [0,1]) {
    const offset = side ? .003 : 0;
    strip(root,straight,side,0x535859,-1,1,-.33,offset);
    for(const dir of [-1,1]) {
      for(const [a,b] of [[0,.282],[.718,1]]) {
        strip(root,straight,side,stone,dir*.98-.07,dir*.98+.07,-.34,.115,a,b);
        strip(root,straight,side,milk,dir*.79-.023,dir*.79+.023,.01,.025,a,b);
      }
    }
    const line = (x,z,w,d,shade=milk) => block(root,shade,side?z:x,.025,side?x:z,side?d:w,.018,side?w:d);
    line(-1.84,0,.093,1.56);
    for(let i=-3;i<=3;i++) line(-1.36,i*.226,.52,.124);
    for(let i=-1;i<=1;i+=2) {
      line(1.83,.12*i,.48,.092).rotation.y = side ? Math.PI/2+.55*i : .55*i;
    }
    line(1.75,0,.68,.077);
    for (const path of [shortcut,ramp]) {
      const high = path === ramp;
      const start = high ? .155 : .223;
      const end = high ? .843 : .767;
      strip(root,path,side,0x525759,-1,1,-.31,high?0:-.005);
      // Edge barriers separate only after the fork.
      const inside = (side ? -1 : 1) * (high ? -1 : 1);
      for(const dir of [1,-1]) {
        const a = dir === inside ? start : 0, b = dir === inside ? end : 1;
        strip(root,path,side,stone,dir*.97-.082,dir*.97+.082,-.34,.125,a,b);
        strip(root,path,side,milk,dir*.784-.021,dir*.784+.021,.01,.022,a,b);
        strip(root,path,side,0x797973,dir*1.04-.02,dir*1.04+.02,-.25,-.15,a,b);
      }
      const num = Math.round(path.getLength()/1.24);
      for (let i=0;i<num;i++) {
        const u = (i+.5)/num;
        if (!high && (u<.15 || u>.88)) continue;
        strip(root,path,side,0xf0d69a,-.031,.031,.009,.024,u-.18/num,u+.18/num);
      }
      for(const u of high?[.18,.295,.405,.505,.61,.725,.84]:[.32,.63]){
        const p = mirror(path.getPoint(u),side);
        const h = p.y + .56;
        tube(root,0x898984,p.x,h/2-.9,p.z,.255,h,.29);
        tube(root,0x606463,p.x,-.865,p.z,.395,.13);
        tube(root,stone,p.x,p.y-.405,p.z,.39,.19,.54);
      }
    }
  }
}

function landscaping(root) {
  // A pair of tiny planted verges gives the model a readable scale.
  for(const side of [-1,1]){
    const x = 2.86*side, z = -2.62*side;
    tube(root,0x62685b,x,-.46,z,1.22,.68,1.2);
    tube(root,0x7d8868,x,-.075,z,1.21,.105,1.17);
    for(const [dx,dz,h,c] of [[.34,-.43,1.32,0x5e886e],[-.39,.1,.9,0x85a37a],[.45,.47,.52,0x91a781]]) {
      tube(root,0x473b32,x+dx,.18,z+dz,.068,.42);
      round(root,c,x+dx,.22+h/2,z+dz,.32,h/2,.33);
    }
  }
  // Raised refuge for the warden.
  tube(root,stone,-1.8,-.36,-1.8,.635,.98);
  tube(root,yellow,-1.8,.13,-1.8,.65,.13);
  tube(root,0x393d40,-1.8,.22,-1.8,.59,.09);
}

export function setPiece(scene) {
  const staticParts = group(scene);
  roads(staticParts);
  landscaping(staticParts);
  bake(staticParts);
  const lights = [0,1].map(side=>{
    const stand = group(scene,side ? 1.08 : -1.97,0,side ? -1.97 : 1.08);
    stand.rotation.y = side ? .12 : .54;
    tube(stand,charcoal,0,.095,0,.19,.21);
    tube(stand,0x494e50,0,.74,0,.067,1.42);
    tube(stand,yellow,0,.69,0,.071,.14);
    block(stand,0x151918,0,1.77,0,.48,1.26,.41,.09);
    const bulbs = ['red','amber','green'].map((name,i)=>{
      const y = 2.15-i*.38;
      const backing = tube(stand,0x0c1010,0,y,.242,.177,.125);
      backing.rotation.x = Math.PI/2;
      const bulb = new T.MeshBasicMaterial();
      round(stand,bulb,0,y,.318,.129,.129,.072);
      const color = [0xff5349,0xffc044,0x59f69d][i];
      return active => bulb.color.set(active===name?color:0x34403e);
    });
    bake(stand);
    return time => bulbs.forEach(update=>update(signal(time,side)));
  });
  const officer = warden(scene);
  return t => {for (const light of lights) light(t); officer(t);};
}

export function vehicle(scene,car) {
  const body = group(scene), c=car.color;
  // Forward is +Z. Cars follow the grade of each bridge.
  const van = car.index === 3 || car.index === 2;
  block(body,charcoal,0,.175,0,.685,.15,1.285,.052);
  block(body,c,0,.313,0,.752,.345,1.344,.115);
  block(body,glass,0,.548,-.085,.636,van?.435:.315,van?1.02:.845,.144);
  block(body,c,0,van?.765:.692,-.086,.606,.108,van?.949:.701,.065);
  if(van) block(body,c,0,.579,-.26,.669,.39,.664,.075);
  block(body,charcoal,0,.21,.672,.52,.065,.025,.015);
  for(const sign of [-1,1]) {
    block(body,c,sign*.314,.542,.017,.044,.256,.054,.012);
    block(body,c,sign*.377,.474,.292,.115,.061,.097,.017);
    for(const axle of [-.412,.412]) {
      const tyre = tube(body,0x16191b,sign*.352,.155,axle,.157,.112);
      tyre.rotation.z=Math.PI/2;
      tube(body,0xbec2bd,sign*.411,.155,axle,.083,.012).rotation.z=Math.PI/2;
    }
    block(body,milk,sign*.219,.344,.663,.16,.097,.039,.017);
    block(body,0xaf3730,sign*.238,.332,-.66,.13,.09,.036,.016);
  }
  bake(body);
  return body;
}

function warden(scene) {
  const base=group(scene,-1.8,.27,-1.8), torso=group(base);
  const navy=0x273347, vest=0xffac2b, skin=0xc88c64;
  for (const s of [-1,1]) {
    block(torso,navy,s*.119,.295,0,.18,.52,.22,.055);
    block(torso,charcoal,s*.135,.084,.048,.203,.158,.344,.056);
  }
  block(torso,vest,0,.76,0,.522,.62,.354,.114);
  block(torso,milk,0,.67,0,.533,.085,.37,.042);
  for (const s of [-1,1]) block(torso,milk,s*.153,.889,0,.066,.34,.354,.018);
  tube(torso,navy,0,1.088,0,.176,.104);
  round(torso,skin,0,1.343,0,.28,.305,.263);
  round(torso,navy,0,1.37,-.107,.289,.258,.22);
  for(const s of [-1,1]){
    round(torso,skin,s*.264,1.32,0,.06,.075,.05);
    round(torso,charcoal,s*.1,1.35,.239,.023,.036,.025);
  }
  round(torso,skin,0,1.285,.257,.054,.05,.044);
  tube(torso,navy,0,1.58,0,.325,.169,.35);
  tube(torso,milk,0,1.548,0,.339,.07);
  block(torso,navy,0,1.5,.232,.497,.048,.328,.033);
  round(torso,yellow,0,1.6,.34,.05,.049,.015);
  bake(torso);
  const arms = [-1,1].map(side=>{
    const shoulder=group(base,.251*side,.988,0);
    const sleeve=group(shoulder);
    block(sleeve,navy,0,-.19,0,.171,.408,.175,.071);
    block(sleeve,vest,0,-.153,0,.18,.074,.18,.016);
    bake(sleeve);
    const elbow=group(shoulder,0,-.366,0);
    block(elbow,navy,0,-.158,0,.149,.366,.16,.055);
    block(elbow,milk,0,-.31,0,.173,.088,.18,.028);
    round(elbow,milk,0,-.443,0,.119,.157,.084);
    round(elbow,milk,.096*side,-.412,.018,.059,.09,.06);
    bake(elbow);
    return {shoulder,elbow,side};
  });
  // Face the junction. The hand on the closed approach stays raised.
  base.rotation.y=Math.PI*.25;
  return time=>{
    const phase = time%6;
    const active = signal(time,0)==='green' ? 1 : signal(time,1)==='green' ? -1 : 0;
    torso.rotation.y=.25*Math.sin(time*Math.PI/6);
    for (const {shoulder,elbow,side} of arms) {
      const weight = active===side ? T.MathUtils.smoothstep(Math.min(phase,3.65-phase),0,.36) : 0;
      const wave = Math.sin(phase*4.8);
      shoulder.rotation.z=side*(1.44+weight*(-.08+.21*wave));
      shoulder.rotation.x=-.14-.22*weight;
      elbow.rotation.z=side*(1.53+weight*(-1.28+.24*wave));
      elbow.rotation.x=-.13+weight*(-.32+.31*wave);
    }
  };
}
