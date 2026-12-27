const frames = [...document.querySelectorAll('[data-frame]')];
const moments = document.querySelector('.moments');
const faces = [...moments.querySelectorAll('button')];
const steps = [...document.querySelectorAll('[data-step]')];
const next = document.querySelector('#next');
const bunny = document.querySelector('.ct-chibi');
const labels = next.dataset.labels.split('|');
const [saved, sending, pending, interrupted, reused, waiting, done, creating, verifying] =
  next.dataset.states.split('|');
const [working, down, idle, starting] = next.dataset.workers.split('|');
const statuses = { working, down, idle, starting };
const play = document.querySelector('#play');
const stage = document.querySelector('.stage');
const node = stage.querySelector('.node');
const wire = stage.querySelector('.wire');
const narration = document.querySelector('.narration');
const slots = [...stage.querySelectorAll('.store i')];
const reduced = matchMedia('(prefers-reduced-motion: reduce)');

// One machine, one worker at a time. Each beat fully describes the run so
// a visitor can jump straight to any scene, including its final still frame.
const scenes = [
  {
    worker: 'A',
    mood: 'awake',
    beats: [
      { ms: 1000, frame: 'archive', steps: 'current next next next', words: [creating, pending, pending, pending] },
      {
        ms: 800,
        frame: 'archive',
        steps: 'current next next next',
        words: [creating, pending, pending, pending],
        write: 0,
      },
      { ms: 3200, steps: 'saved current next next', words: [saved, sending, pending, pending] },
    ],
  },
  {
    worker: 'A',
    mood: 'worried',
    beats: [
      { ms: 3000, lease: 'expiring' },
      { ms: 1500, lease: '' },
    ].map((beat) => ({
      steps: 'saved error next next',
      words: [saved, interrupted, pending, pending],
      status: 'down',
      ...beat,
    })),
  },
  {
    worker: 'B',
    mood: 'sleep',
    beats: [
      {
        ms: 850,
        frame: 'resume',
        status: 'starting',
        lease: '',
        steps: 'saved error next next',
        words: [saved, interrupted, pending, pending],
      },
      {
        ms: 800,
        frame: 'resume',
        read: 0,
        steps: 'saved error next next',
        words: [saved, interrupted, pending, pending],
      },
      { ms: 1400, frame: 'resume', steps: 'saved current next next', words: [reused, sending, pending, pending] },
      {
        ms: 800,
        frame: 'resume',
        steps: 'saved current next next',
        words: [reused, sending, pending, pending],
        write: 1,
      },
      // A sleeping run gives its worker back.
      {
        ms: 3200,
        steps: 'saved saved current next',
        words: [reused, saved, waiting, pending],
        status: 'idle',
        lease: '',
      },
    ],
  },
  {
    worker: 'B',
    mood: 'happy',
    beats: [
      { ms: 1300, frame: 'verify', steps: 'saved saved saved current', words: [reused, saved, done, verifying] },
      {
        ms: 800,
        frame: 'verify',
        steps: 'saved saved saved current',
        words: [reused, saved, done, verifying],
        write: 3,
      },
      { ms: 4500, steps: 'saved saved saved saved', words: [reused, saved, done, done], status: 'idle', lease: '' },
    ],
  },
];

let index = 0;
let auto = !reduced.matches;
let visible = false;
let timer = 0;
let packet;

function send({ read, write }) {
  const step = read ?? write;
  const action = read !== undefined ? 'read' : write !== undefined ? 'write' : 'lease';
  wire.querySelector('small').textContent = wire.dataset[action];
  if (step === undefined) return;
  packet = document.createElement('b');
  packet.textContent = slots[step].textContent;
  wire.append(packet);
  const ends = [0, wire.clientWidth - packet.offsetWidth];
  if (read !== undefined) ends.reverse();
  packet.animate(
    { transform: ends.map((x) => `translateX(${x}px)`), opacity: [0, 1, 1, 1, 0] },
    { duration: 800, easing: 'ease-in-out', fill: 'both' },
  );
}

function draw(beat) {
  packet?.remove();
  const states = beat.steps.split(' ');
  steps.forEach((step, i) => {
    step.querySelector('small').textContent = beat.words[i];
    step.dataset.state = states[i];
    slots[i].dataset.state = states[i];
    document.querySelector(`[data-line="${step.dataset.step}"]`).dataset.state = states[i];
  });
  const { worker } = scenes[index];
  const status = beat.status ?? 'working';
  node.dataset.worker = worker;
  node.dataset.state = status;
  node.querySelector('b').textContent = worker;
  node.querySelector('span').textContent = worker === 'A' ? node.dataset.a : node.dataset.b;
  node.querySelector('small').textContent = statuses[status];
  stage.dataset.lease = beat.lease ?? 'held';
}

function narrate(name) {
  for (const frame of frames) frame.hidden = frame.dataset.frame !== name;
  bunny.dataset.mood = name === 'resume' || name === 'verify' ? 'awake' : scenes[index].mood;
}

function run(at) {
  const { beats } = scenes[index];
  const beat = beats[at];
  draw(beat);
  send(beat);
  narrate(beat.frame ?? String(index));
  if (at < beats.length - 1) timer = setTimeout(run, beat.ms, at + 1);
  else if (auto) timer = setTimeout(show, beat.ms, (index + 1) % scenes.length);
}

function show(scene, moving = true) {
  clearTimeout(timer);
  index = scene;
  faces.forEach((face, i) => {
    face.setAttribute('aria-pressed', String(i === index));
  });
  next.textContent = labels[index];
  const still = !moving || reduced.matches;
  stage.parentElement.toggleAttribute('data-still', still);
  bunny.toggleAttribute('data-swing', index === 0 && !still);
  run(still ? scenes[index].beats.length - 1 : 0);
}

function setAuto(on) {
  auto = on;
  play.textContent = auto ? play.dataset.pause : play.dataset.play;
  // Screen readers hear the scenes that someone asks for, not the loop.
  narration.setAttribute('aria-live', auto ? 'off' : 'polite');
}

function choose(scene) {
  setAuto(false);
  show(scene);
}
faces.forEach((face, i) => {
  face.addEventListener('click', () => choose(i));
});
next.addEventListener('click', () => choose((index + 1) % scenes.length));
play.addEventListener('click', () => {
  setAuto(!auto);
  show(index, auto);
});

// The loop runs only while someone can see it.
function wake() {
  if (!auto) return;
  if (visible && !document.hidden) show(index);
  else clearTimeout(timer);
}
new IntersectionObserver(
  ([entry]) => {
    visible = entry.isIntersecting;
    wake();
  },
  { threshold: 0.4 },
).observe(stage.parentElement);
document.addEventListener('visibilitychange', wake);
reduced.addEventListener('change', () => {
  play.hidden = reduced.matches;
  setAuto(!reduced.matches);
  show(index, visible && auto);
});

stage.hidden = false;
moments.hidden = false;
next.hidden = false;
play.hidden = reduced.matches;
setAuto(auto);
if (auto) {
  const first = scenes[0].beats[0];
  draw(first);
  narrate(first.frame);
} else show(0, false);

for (const button of document.querySelectorAll('.code button')) {
  const commands = button.closest('.code');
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
