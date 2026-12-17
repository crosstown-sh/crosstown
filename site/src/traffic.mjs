// The route graph consists of two one-way ramps back to the stop lines.
// Cars going straight alternate approaches. The third in each group takes
// the short turn home. A whole fleet repeats every three light cycles.
import { Vector3, CurvePath, CubicBezierCurve3, LineCurve3 } from 'three';

const stop = 2.75, interval = 1.54, speed = 2.5;
export const cycle = 12;
export const period = 3 * cycle;
const v = (x,z,h = 0) => new Vector3(x,h,z);
const join = (p, ...segments) => {
  const path = new CurvePath();
  for (const [a,b,c] of segments) {
    path.add(c ? new CubicBezierCurve3(p,a,b,c) : new LineCurve3(p,a));
    p = c || a;
  }
  return path;
};
const e = v(stop,0), n = v(0,-stop), w = v(-stop,0);
export const straight = join(w, [e]);
const turn = join(n, [v(0,-1.22), v(1.22,0), e]);
export const ramp = join(e,
  [v(5.6,0),v(8.7,.22,1.06),v(8.7,-3.65,1.67)],
  [v(8.7,-6.52,2.1),v(6.95,-7.84,2.01),v(4.32,-7.84,1.86)],
  [v(.92,-7.84,1.66),v(0,-6.12),n]);
export const shortcut = join(e,
  [v(5,.02),v(5.42,-.95),v(5.42,-2.72)],
  [v(5.42,-4.24),v(4.46,-5.04),v(2.84,-5.04)],
  [v(.88,-5.04),v(0,-4.63),n]);
export function mirror(point, side) {
  if (side) [point.x, point.z] = [point.z, point.x];
  return point;
}

const codes = [
  ['cargo test','#f6b047'], ['pnpm build','#e7e6dc'], ['go test','#71ab9b'],
  ['pytest','#ed7654'], ['make lint','#92adbc'], ['npm test','#f8d592'],
  ['tsc','#e7e6dc'], ['go build','#dc6950'],
];
export const fleet = codes.map(([command, color],index) => {
  const slot = index < 6 ? Math.floor(index/3) : 2;
  const step = index < 6 ? 6 : 12;
  const offset = (index < 6 ? index % 3 * step : (7-index) * 6) + slot * interval;
  return {command,color,slot,offset,index};
});
const wrap = (x, span) => (x%span+span)%span;
export function signal(t, side) {
  const age = wrap(t-6*side, cycle);
  return age < 3.65 ? 'green' : age < 4.8 ? 'amber' : 'red';
}

// Integrate a linear acceleration, cruise and linear braking profile.
// Each following vehicle advances one car length later in the queue.
function distance(t, span, length, slot) {
  const start = slot * interval;
  const gap = speed * start / 2;
  const arrive = span - start - 2.25 + slot * .78;
  const depart = span - start;
  if (t >= depart && slot) return length - gap + speed * (t - depart)**2 / (2 * start);
  if (t >= arrive) return length - gap;
  const accel = slot ? 2.4 : 1.05, brake = 1.65;
  const initial = slot ? speed : 0;
  const cruise = (length - gap - initial * accel / 2) / (arrive - (accel+brake)/2);
  if (t < accel) return initial*t + (cruise-initial)*t*t/(2*accel);
  if (t > arrive - brake) return length - gap - cruise*(arrive-t)**2/(2*brake);
  return cruise * (t - accel/2) + initial * accel/2;
}

export function pose(t, car) {
  const turning = car.slot === 2;
  const span = turning ? cycle : cycle * 1.5;
  const elapsed = wrap(t - car.offset, period);
  const side = turning ? car.index-6 : (Math.floor(elapsed / span) + car.index % 3) % 2;
  const across = turning ? turn : straight;
  const road = turning ? shortcut : ramp;
  const split = across.getLength();
  const d = distance(elapsed % span,span,split+road.getLength(),car.slot);
  const path = d < split ? across : road;
  const u = (d < split ? d : d-split)/path.getLength();
  return {
    position: mirror(path.getPoint(u),side),
    direction: mirror(path.getTangent(u),side),
    side: turning ? 1-side : side,
    distance: d,
  };
}
