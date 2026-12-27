const viewer = document.querySelector('.turntable');
const canvas = viewer.querySelector('canvas');
const reduced = matchMedia('(prefers-reduced-motion: reduce)');
const turn = Math.PI * 2;
let angle = 0;
let motion = 0;
let drag;
let moved = false;
let draw;
let pendingSpin = false;

function show(value) {
  angle = ((value % turn) + turn) % turn;
  draw?.(angle, viewer.clientWidth);
}

function stop() {
  cancelAnimationFrame(motion);
  motion = 0;
  pendingSpin = false;
}

function spin() {
  if (reduced.matches) {
    show(angle + turn / 4);
    return;
  }
  if (!draw) {
    pendingSpin = true;
    return;
  }
  const from = angle;
  const start = performance.now();
  function tick(now) {
    const t = Math.min(1, Math.max(0, now - start) / 1800);
    show(from + (turn - from) * (1 - Math.cos(Math.PI * t)) * 0.5);
    motion = t < 1 ? requestAnimationFrame(tick) : 0;
  }
  motion = requestAnimationFrame(tick);
}

viewer.addEventListener('click', (event) => {
  if (moved && event.detail > 0) return;
  if (motion || pendingSpin) stop();
  else spin();
});
viewer.addEventListener('keydown', (event) => {
  if (!['ArrowLeft', 'ArrowRight', 'Home'].includes(event.key)) return;
  event.preventDefault();
  stop();
  show(event.key === 'Home' ? 0 : angle + (event.key === 'ArrowLeft' ? -1 : 1) * (turn / 24));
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
  show(drag.angle + (distance / drag.width) * turn);
});
viewer.addEventListener('lostpointercapture', () => {
  drag = null;
});
reduced.addEventListener('change', stop);
document.addEventListener('visibilitychange', () => {
  if (document.hidden) stop();
});

function fallback() {
  stop();
  canvas.hidden = true;
  viewer.disabled = true;
}

function reveal() {
  canvas.hidden = false;
  show(angle);
  viewer.disabled = false;
  if (pendingSpin) {
    pendingSpin = false;
    spin();
  }
}

// Start only when Chibi is in view. Keep the portrait while loading and
// accept gestures immediately, even on slower connections.
const visible = new IntersectionObserver(async ([entry]) => {
  if (!entry.isIntersecting) return;
  visible.disconnect();
  viewer.disabled = false;
  try {
    const { createViewer } = await import('./chibi.js');
    draw = createViewer(canvas);
    if (!draw) return fallback();
    canvas.addEventListener('webglcontextlost', fallback);
    canvas.addEventListener('webglcontextrestored', reveal);
    reveal();
    let width = viewer.clientWidth;
    new ResizeObserver(() => {
      if (width === viewer.clientWidth) return;
      width = viewer.clientWidth;
      if (!canvas.hidden) show(angle);
    }).observe(viewer);
  } catch {
    fallback();
  }
});
if ('WebGL2RenderingContext' in window) visible.observe(viewer);
