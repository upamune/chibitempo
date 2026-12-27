import { readFileSync } from 'node:fs';

const { modes } = JSON.parse(readFileSync(new URL('tokens.json', import.meta.url), 'utf8'));
function luminance(hex) {
  if (!/^#[a-f\d]{6}$/i.test(hex)) throw Error(hex);
  return hex
    .slice(1)
    .match(/../g)
    .map((h) => parseInt(h, 16) / 255)
    .map((n) => (n <= 0.04045 ? n / 12.92 : ((n + 0.055) / 1.055) ** 2.4))
    .reduce((a, x, i) => a + x * [0.2126, 0.7152, 0.0722][i], 0);
}
const result = ['theme,pair,fg,bg,ratio,minimum'];
for (const [mode, t] of Object.entries(modes)) {
  function test(label, fg, bg, min = 4.5) {
    const [x, y] = [luminance(fg), luminance(bg)].sort((a, b) => b - a);
    const r = (x + 0.05) / (y + 0.05);
    result.push([mode, label, fg, bg, r.toFixed(2), min].join(','));
    if (r < min) {
      console.error(result.at(-1));
      process.exitCode = 1;
    }
  }
  for (const c of ['fg', 'muted', 'action', 'danger', 'outline', 'focus'])
    for (const b of ['bg', 'surface', 'subtle', 'selected'])
      test(`${c} on ${b}`, t[c], t[b], ['focus', 'outline'].includes(c) ? 3 : 4.5);
  for (const bg of ['action', 'hover']) test(`onAction on ${bg}`, t.onAction, t[bg]);
  for (const bg of ['danger', 'dangerHover']) test(`onDanger on ${bg}`, t.onDanger, t[bg]);
  for (const [s, p] of Object.entries(t.status)) test(s, p.fg, p.bg);
}
console.log(result.join('\n'));
