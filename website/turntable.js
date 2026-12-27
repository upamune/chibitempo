// Rendered in Blender. Keep the full-resolution portrait until the first interaction.
const viewer = document.querySelector('.turntable');
const portrait = viewer.querySelector('img');
const canvas = viewer.querySelector('canvas');
const ctx = canvas.getContext('2d');
const reduced = matchMedia('(prefers-reduced-motion: reduce)');
const columns = 8;
const count = columns * 6;
const atlas = new Image();
let angle = 0;
let motion = 0;
let drag;
let moved = false;

function show(frame) {
  angle = ((frame % count) + count) % count;
  if (angle) {
    const size = canvas.width;
    ctx.clearRect(0, 0, size, size);
    ctx.drawImage(atlas, (angle % columns) * size, Math.floor(angle / columns) * size, size, size, 0, 0, size, size);
  }
  portrait.hidden = angle !== 0;
  canvas.hidden = angle === 0;
}

function stop() {
  cancelAnimationFrame(motion);
  motion = 0;
}

function spin() {
  if (reduced.matches) {
    show(angle + count / 4);
    return;
  }
  const from = angle;
  const start = performance.now();
  function tick(now) {
    const t = Math.min(1, Math.max(0, now - start) / 2000);
    show(from + Math.round((count - from) * (1 - Math.cos(Math.PI * t)) * 0.5));
    motion = t < 1 ? requestAnimationFrame(tick) : 0;
  }
  motion = requestAnimationFrame(tick);
}

// One download per page. A new gesture supersedes any input queued during loading.
let ready = false;
let pending;
function whenReady(action) {
  if (ready) return action();
  pending = action;
  if (atlas.src) return;
  viewer.setAttribute('aria-busy', 'true');
  atlas.onload = () => {
    ready = true;
    viewer.removeAttribute('aria-busy');
    pending();
    pending = null;
  };
  atlas.onerror = () => {
    viewer.removeAttribute('aria-busy');
    viewer.disabled = true;
  };
  atlas.src = viewer.dataset.views;
}

viewer.addEventListener('click', (event) => {
  if (moved && event.detail > 0) return;
  if (motion) stop();
  else whenReady(spin);
});
viewer.addEventListener('keydown', (event) => {
  if (!['ArrowLeft', 'ArrowRight', 'Home'].includes(event.key)) return;
  event.preventDefault();
  stop();
  whenReady(() => show(event.key === 'Home' ? 0 : angle + (event.key === 'ArrowLeft' ? -1 : 1)));
});
viewer.addEventListener('pointerdown', (event) => {
  if (!event.isPrimary || event.button !== 0) return;
  moved = false;
  drag = { x: event.clientX, angle, id: event.pointerId, width: viewer.clientWidth };
  viewer.setPointerCapture(event.pointerId);
});
viewer.addEventListener('pointermove', (event) => {
  if (event.pointerId !== drag?.id) return;
  const distance = event.clientX - drag.x;
  if (!moved && Math.abs(distance) < 5) return;
  moved = true;
  stop();
  const frame = drag.angle + Math.round((distance / drag.width) * count);
  whenReady(() => show(frame));
});
viewer.addEventListener('lostpointercapture', () => {
  drag = null;
});
reduced.addEventListener('change', stop);
document.addEventListener('visibilitychange', () => {
  if (document.hidden) stop();
});
viewer.disabled = !ctx;
