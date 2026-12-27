const frames = [...document.querySelectorAll('[data-frame]')];
const steps = [...document.querySelectorAll('[data-step]')];
const next = document.querySelector('#next');
const bunny = document.querySelector('.ct-chibi');
const labels = next.dataset.labels.split('|');
const [saved, sending, pending, interrupted, reused, waiting, done] = next.dataset.states.split('|');
const timeline = [
  [saved, sending, pending, pending],
  [saved, interrupted, pending, pending],
  [reused, saved, waiting, pending],
  [reused, saved, done, done],
];
let index = 0;
function render() {
  for (const frame of frames) frame.hidden = Number(frame.dataset.frame) !== index;
  steps.forEach((step, i) => {
    step.querySelector('small').textContent = timeline[index][i];
    const current = [1, 1, 2, 4][index];
    step.dataset.state = i < current ? 'saved' : i > current ? 'next' : index === 1 ? 'error' : 'current';
  });
  bunny.dataset.mood = ['awake', 'worried', 'sleep', 'happy'][index];
  bunny.toggleAttribute('data-swing', index === 0 && !document.hidden);
  next.textContent = labels[index];
}
next.addEventListener('click', () => {
  index = (index + 1) % frames.length;
  render();
});
document.addEventListener('visibilitychange', render);
render();
