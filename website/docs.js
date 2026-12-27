const find = (selector) => document.querySelector(selector);
const ja = document.documentElement.lang === 'ja';
const menu = find('.menu');
function setMenu(open) {
  menu.setAttribute('aria-expanded', String(open));
  find('#sidebar').classList.toggle('open', open);
}
menu.onclick = () => setMenu(menu.getAttribute('aria-expanded') !== 'true');
document.addEventListener('click', (e) => {
  if (!menu.contains(e.target)) setMenu(false);
});

for (const block of document.querySelectorAll('pre > code')) {
  const button = document.createElement('button');
  button.type = 'button';
  const copy = ja ? 'コピー' : 'Copy';
  button.textContent = copy;
  button.onclick = async () => {
    try {
      await navigator.clipboard.writeText(block.textContent);
      button.textContent = ja ? 'コピーしました' : 'Copied';
    } catch {
      const range = document.createRange();
      range.selectNodeContents(block);
      window.getSelection().removeAllRanges();
      window.getSelection().addRange(range);
      button.textContent = ja ? '選択しました' : 'Selected';
    }
    setTimeout(() => {
      button.textContent = copy;
    }, 1800);
  };
  block.parentElement.append(button);
}

const sections = [...document.querySelectorAll('article h2')];
const links = [...document.querySelectorAll('aside a')];
let current;
function showSection() {
  const active = sections.findLastIndex((h) => h.getBoundingClientRect().top < 125);
  if (active === current) return;
  links[current]?.removeAttribute('aria-current');
  links[active]?.setAttribute('aria-current', 'location');
  current = active;
}
window.addEventListener('scroll', showSection, { passive: true });
showSection();

const dialog = find('dialog');
const input = find('input');
const results = find('.results');
const base = document.body.dataset.base;
let index;
let selected = 0;
function select(i) {
  const items = results.children;
  if (!items.length) return;
  items[selected]?.classList.remove('selected');
  selected = (i + items.length) % items.length;
  items[selected].classList.add('selected');
  items[selected].scrollIntoView({ block: 'nearest' });
}

function render() {
  if (!index) return;
  const terms = input.value.trim().toLowerCase().split(/\s+/).filter(Boolean);
  const matches = [];
  for (const section of index) {
    const title = [section.label, section.title, section.heading].join(' ').toLowerCase();
    const body = section.body.toLowerCase();
    if (!terms.length && section.heading) continue;
    if (!terms.every((word) => title.includes(word) || body.includes(word))) continue;
    const score = terms.reduce(
      (sum, word) => sum + (title.includes(word) ? 5 : 0) + (section.heading.toLowerCase().includes(word) ? 3 : 0),
      0,
    );
    const position = terms.map((word) => body.indexOf(word)).find((i) => i >= 0) ?? 0;
    matches.push({ section, score, position });
  }
  results.replaceChildren();
  for (const { section, position } of matches.sort((a, b) => b.score - a.score).slice(0, 18)) {
    const item = document.createElement('a');
    item.href = base + section.href;
    item.textContent = section.label + (section.heading ? ` / ${section.heading}` : '');
    if (terms.length) {
      const snippet = document.createElement('span');
      const start = Math.max(0, position - 36);
      snippet.textContent =
        (start ? '…' : '') + section.body.slice(start, start + 130) + (section.body.length > start + 130 ? '…' : '');
      item.append(snippet);
    }
    results.append(item);
  }
  if (!matches.length) results.textContent = ja ? '該当するページはありません。' : 'No matching pages.';
  select(0);
}
async function openSearch() {
  setMenu(false);
  dialog.showModal();
  input.select();
  if (!index) {
    results.textContent = ja ? '読み込み中…' : 'Loading…';
    try {
      const response = await fetch(`${base}search.json`);
      if (!response.ok) throw new Error('Search index missing');
      index = await response.json();
    } catch {
      results.textContent = ja ? '検索データを取得できませんでした。' : 'Could not load the search index.';
      return;
    }
  }
  render();
}
find('.search').onclick = openSearch;
find('dialog button').onclick = () => dialog.close();
dialog.onclick = (e) => {
  if (e.target === dialog || e.target.closest('a')) dialog.close();
};
input.oninput = render;
input.onkeydown = (e) => {
  if (e.isComposing) return;
  if (e.key === 'Enter') {
    e.preventDefault();
    results.children[selected]?.click();
  } else if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
    e.preventDefault();
    select(selected + (e.key === 'ArrowDown' ? 1 : -1));
  }
};
document.addEventListener('keydown', (event) => {
  if (dialog.open || event.isComposing) return;
  if (event.key === 'Escape') setMenu(false);
  if (event.key === '/' || ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === 'k')) {
    event.preventDefault();
    openSearch();
  }
});
