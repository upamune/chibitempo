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
let inView = false;
let hasBlinked = false;
let blinkTimer;
let blinkFrame = 0;

function ease(t) {
  return (1 - Math.cos(Math.PI * t)) * 0.5;
}

// One timer between blinks. Only request frames for the short lid movement.
function resetBlink() {
  clearTimeout(blinkTimer);
  if (blinkFrame) {
    cancelAnimationFrame(blinkFrame);
    blinkFrame = 0;
    if (!canvas.hidden) show(angle);
  }
  if (!inView || canvas.hidden || document.hidden || reduced.matches || drag || motion) return;
  if (Math.cos(angle) <= 0) return;
  blinkTimer = setTimeout(blink, hasBlinked ? 3000 + Math.random() * 3000 : 2000);
}

function blink() {
  hasBlinked = true;
  const start = performance.now();
  function tick(now) {
    // Close in 80 ms, hold for 20 ms, then reopen over 120 ms.
    const elapsed = now - start;
    const closed = Math.max(0, Math.min(elapsed / 80, 1, (220 - elapsed) / 120));
    draw(angle, viewer.clientWidth, ease(closed));
    blinkFrame = elapsed < 220 ? requestAnimationFrame(tick) : 0;
    if (!blinkFrame) resetBlink();
  }
  blinkFrame = requestAnimationFrame(tick);
}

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
    show(from + (turn - from) * ease(t));
    motion = t < 1 ? requestAnimationFrame(tick) : 0;
    if (!motion) resetBlink();
  }
  motion = requestAnimationFrame(tick);
}

viewer.addEventListener('click', (event) => {
  if (moved && event.detail > 0) return;
  if (motion || pendingSpin) stop();
  else spin();
  resetBlink();
});
viewer.addEventListener('keydown', (event) => {
  if (!['ArrowLeft', 'ArrowRight', 'Home'].includes(event.key)) return;
  event.preventDefault();
  stop();
  show(event.key === 'Home' ? 0 : angle + (event.key === 'ArrowLeft' ? -1 : 1) * (turn / 24));
  resetBlink();
});
viewer.addEventListener('pointerdown', (event) => {
  if (!event.isPrimary || event.button !== 0) return;
  moved = false;
  drag = { x: event.clientX, angle, id: event.pointerId, width: viewer.clientWidth };
  resetBlink();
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
  resetBlink();
});
reduced.addEventListener('change', () => {
  stop();
  resetBlink();
});
document.addEventListener('visibilitychange', () => {
  if (document.hidden) stop();
  resetBlink();
});

function fallback() {
  stop();
  canvas.hidden = true;
  viewer.disabled = true;
  resetBlink();
}

function reveal() {
  canvas.hidden = false;
  show(angle);
  viewer.disabled = false;
  if (pendingSpin) {
    pendingSpin = false;
    spin();
  }
  resetBlink();
}

// Start only when Chibi is in view. Keep the portrait while loading and
// accept gestures immediately, even on slower connections.
async function loadViewer() {
  viewer.disabled = false;
  try {
    const { createViewer } = await import('./chibi.js?v=2');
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
}

let started = false;
const visible = new IntersectionObserver(([entry]) => {
  inView = entry.isIntersecting;
  if (inView && !started) {
    started = true;
    loadViewer();
  } else {
    resetBlink();
  }
});
if ('WebGL2RenderingContext' in window) visible.observe(viewer);
