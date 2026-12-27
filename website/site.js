const frames = [...document.querySelectorAll('[data-frame]')];
const moments = document.querySelector('.moments');
const faces = [...moments.querySelectorAll('button')];
const steps = [...document.querySelectorAll('[data-step]')];
const next = document.querySelector('#next');
const bunny = document.querySelector('.ct-chibi');
const labels = next.dataset.labels.split('|');
const [saved, sending, pending, interrupted, reused, waiting, done] = next.dataset.states.split('|');
const timeline = [
  { mood: 'awake', current: 1, states: [saved, sending, pending, pending] },
  { mood: 'worried', current: 1, states: [saved, interrupted, pending, pending] },
  { mood: 'sleep', current: 2, states: [reused, saved, waiting, pending] },
  { mood: 'happy', current: 4, states: [reused, saved, done, done] },
];

let index = 0;
function render(scene) {
  index = scene;
  const { mood, current, states } = timeline[index];
  for (const frame of frames) frame.hidden = Number(frame.dataset.frame) !== index;
  faces.forEach((face, i) => {
    face.setAttribute('aria-pressed', String(i === index));
  });
  steps.forEach((step, i) => {
    step.querySelector('small').textContent = states[i];
    const state = i < current ? 'saved' : i > current ? 'next' : mood === 'worried' ? 'error' : 'current';
    step.dataset.state = state;
    document.querySelector(`[data-line="${step.dataset.step}"]`).dataset.state = state;
  });
  bunny.dataset.mood = mood;
  bunny.toggleAttribute('data-swing', index === 0 && !document.hidden);
  next.textContent = labels[index];
}
faces.forEach((face, i) => {
  face.addEventListener('click', () => render(i));
});
next.addEventListener('click', () => render((index + 1) % timeline.length));
document.addEventListener('visibilitychange', () => {
  bunny.toggleAttribute('data-swing', index === 0 && !document.hidden);
});
render(0);
moments.hidden = false;
next.hidden = false;

const commands = document.querySelector('.code');
for (const button of commands.querySelectorAll('button')) {
  const label = button.textContent;
  const code = button.parentElement.nextElementSibling.querySelector('code');
  let reset;
  button.hidden = false;
  button.addEventListener('click', async () => {
    try {
      await navigator.clipboard.writeText(code.textContent);
      button.textContent = commands.dataset.copied;
    } catch {
      const range = document.createRange();
      range.selectNodeContents(code);
      const selection = window.getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
      button.textContent = commands.dataset.manual;
    }
    clearTimeout(reset);
    reset = setTimeout(() => {
      button.textContent = label;
    }, 2200);
  });
}
