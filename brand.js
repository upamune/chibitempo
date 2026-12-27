const one = (sel) => document.querySelector(sel);
const root = document.documentElement;
const theme = one('#theme');
const media = matchMedia('(prefers-reduced-motion: reduce)');
const rabbit = one('.ct-chibi');
const slider = one('#tempo');
const pause = one('#pause');
const controls = [...document.querySelectorAll('[data-face]')];
let stopped = false;
function setTheme(dark) {
  root.dataset.theme = dark ? 'dark' : 'light';
  theme.setAttribute('aria-pressed', String(dark));
}
setTheme(matchMedia('(prefers-color-scheme: dark)').matches);
theme.onclick = () => setTheme(root.dataset.theme !== 'dark');
function speed() {
  const n = Number(slider.value);
  const swing = n > 0 && !stopped && !media.matches && !document.hidden && rabbit.dataset.mood !== 'sleep';
  const seconds = Math.max(0.42, 1.15 - Math.log10(Math.max(1, n)) * 0.32).toFixed(2);
  rabbit.toggleAttribute('data-swing', swing);
  rabbit.style.setProperty('--tempo', `${seconds}s`);
  one('#rate').textContent = swing ? `片道 ${seconds} s` : '静止中';
  one('#count').textContent = String(n);
  pause.disabled = media.matches;
  pause.textContent = media.matches ? 'OS 設定で停止' : stopped ? '動きを再開' : '動きを止める';
  pause.setAttribute('aria-pressed', String(stopped || media.matches));
}
for (const btn of controls)
  btn.onclick = () => {
    for (const control of controls) control.setAttribute('aria-pressed', String(control === btn));
    rabbit.dataset.mood = btn.dataset.face;
    one('#meaning').textContent = btn.dataset.meaning;
    speed();
  };
slider.oninput = speed;
pause.onclick = () => {
  stopped = !stopped;
  speed();
};
document.addEventListener('visibilitychange', speed);
media.addEventListener('change', speed);
speed();
const statusSelect = one('#status');
const field = one('#search');
const body = one('tbody');
const seed = body.querySelector('[data-state="running"]').cloneNode(true);
function filter() {
  const needle = field.value.trim().toLowerCase();
  let count = 0;
  for (const row of body.rows) {
    row.hidden = Boolean(
      (statusSelect.value && row.dataset.state !== statusSelect.value) ||
        !row.cells[1].textContent.toLowerCase().includes(needle),
    );
    if (!row.hidden) count++;
  }
  one('#total').textContent = String(count);
  one('#empty').hidden = count > 0;
  one('#empty').textContent = body.rows.length
    ? '一致する run がありません。フィルターをリセットしてください。'
    : '履歴は空です。Start run でサンプルを追加できます。';
}
function reset() {
  statusSelect.value = '';
  field.value = '';
  filter();
}
statusSelect.onchange = filter;
field.oninput = filter;
one('#clear').onclick = reset;
let id = 0;
one('#add').onclick = () => {
  const row = seed.cloneNode(true);
  row.cells[0].textContent = `demo_${String(++id).padStart(3, '0')}`;
  row.cells[4].textContent = '0 ms';
  body.prepend(row);
  reset();
};
const modal = one('dialog');
one('#confirm').onclick = () => {
  modal.returnValue = '';
  modal.showModal();
};
modal.onclose = () => {
  if (modal.returnValue === 'delete') {
    body.replaceChildren();
    reset();
  }
};
filter();
one('#cancel').onclick = () => modal.close();
one('#remove').onclick = () => modal.close('delete');
