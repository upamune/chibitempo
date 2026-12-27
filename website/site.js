const frames = [...document.querySelectorAll('[data-frame]')];
const moments = document.querySelector('.moments');
const faces = [...moments.querySelectorAll('button')];
const steps = [...document.querySelectorAll('[data-step]')];
const next = document.querySelector('#next');
const bunny = document.querySelector('.ct-chibi');
const labels = next.dataset.labels.split('|');
const [saved, sending, pending, interrupted, reused, waiting, done, creating, verifying] =
  next.dataset.states.split('|');
const [working, down, idle] = next.dataset.workers.split('|');
const play = document.querySelector('#play');
const stage = document.querySelector('.stage');
const narration = document.querySelector('.narration');
const slots = [...stage.querySelectorAll('.store i')];
const reduced = matchMedia('(prefers-reduced-motion: reduce)');

// A scene is a list of beats. Each beat holds for `ms` and describes the whole diagram:
// the state and words of the four steps, what each worker does and who holds the lease.
// `send` moves a result along a worker's wire, to SQLite or back to the worker.
const scenes = [
  {
    mood: 'awake',
    beats: [
      { ms: 1000, steps: 'current next next next', words: [creating, pending, pending, pending] },
      { ms: 800, steps: 'current next next next', words: [creating, pending, pending, pending], send: ['a', 0] },
      { ms: 3200, steps: 'saved current next next', words: [saved, sending, pending, pending] },
    ].map((beat) => ({ a: working, b: idle, lease: 'a', ...beat })),
  },
  {
    mood: 'worried',
    beats: [
      { ms: 3000, lease: 'expiring' },
      { ms: 1500, lease: '' },
    ].map((beat) => ({
      steps: 'saved error next next',
      words: [saved, interrupted, pending, pending],
      a: down,
      b: idle,
      ...beat,
    })),
  },
  {
    mood: 'sleep',
    beats: [
      { ms: 700, steps: 'saved error next next', words: [saved, interrupted, pending, pending] },
      {
        ms: 800,
        steps: 'saved error next next',
        words: [saved, interrupted, pending, pending],
        send: ['b', 0, 'back'],
      },
      { ms: 1400, steps: 'saved current next next', words: [reused, sending, pending, pending] },
      { ms: 800, steps: 'saved current next next', words: [reused, sending, pending, pending], send: ['b', 1] },
      // A sleeping run gives its worker back.
      { ms: 3200, steps: 'saved saved current next', words: [reused, saved, waiting, pending], b: idle, lease: '' },
    ].map((beat) => ({ a: down, b: working, lease: 'b', ...beat })),
  },
  {
    mood: 'happy',
    beats: [
      { ms: 1300, steps: 'saved saved saved current', words: [reused, saved, done, verifying] },
      { ms: 800, steps: 'saved saved saved current', words: [reused, saved, done, verifying], send: ['b', 3] },
      { ms: 4500, steps: 'saved saved saved saved', words: [reused, saved, done, done], b: idle, lease: '' },
    ].map((beat) => ({ a: down, b: working, lease: 'b', ...beat })),
  },
];

let index = 0;
let auto = !reduced.matches;
let visible = false;
let timer = 0;
let packet;

function send(worker, step, back) {
  const wire = stage.querySelector(`[data-wire="${worker}"]`);
  packet = document.createElement('b');
  packet.textContent = slots[step].textContent;
  wire.append(packet);
  const ends = [0, wire.clientWidth - packet.offsetWidth];
  // Worker A is to the left of SQLite, worker B to the right.
  if ((worker === 'b') !== Boolean(back)) ends.reverse();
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
  for (const worker of ['a', 'b']) {
    const node = stage.querySelector(`[data-worker="${worker}"]`);
    node.querySelector('small').textContent = beat[worker];
    node.dataset.state = beat[worker] === working ? 'working' : beat[worker] === down ? 'down' : 'idle';
  }
  stage.dataset.lease = beat.lease;
}

function narrate() {
  for (const frame of frames) frame.hidden = Number(frame.dataset.frame) !== index;
  bunny.dataset.mood = scenes[index].mood;
}

function run(at) {
  const { beats } = scenes[index];
  const beat = beats[at];
  draw(beat);
  if (beat.send) send(...beat.send);
  // The last scene announces success once the result is saved.
  if (index < scenes.length - 1 || at === beats.length - 1) narrate();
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
if (auto) draw(scenes[0].beats[0]);
else show(0, false);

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
