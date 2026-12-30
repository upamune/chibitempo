import { readFileSync, writeFileSync } from 'node:fs';

const [src, dst] = process.argv.slice(2);
if (!src || !dst) throw Error('node system/preview-ui.mjs /path/to/ui/index.html /tmp/preview.html');
const file = (p) => readFileSync(new URL(p, import.meta.url), 'utf8').trim();
let doc = readFileSync(src, 'utf8');
if (doc.includes('id="pulse-identity"')) throw Error('This file already has the identity layer.');
function replace(pattern, fragment) {
  const n = [...doc.matchAll(pattern)].length;
  if (n !== 1) throw Error(`Expected one match, found ${n} for ${pattern}`);
  doc = doc.replace(pattern, () => fragment);
}
const icon = file('../icons/favicon.svg');
const word = file('../logo/wordmark-classic.svg')
  .replace('<svg ', '<svg class="pulse-name" aria-hidden="true" ')
  .replaceAll('#171417', 'currentColor');
const css = ['tokens.css', 'legacy.css', 'pulse.css'].map(file).join('\n');
replace(/<link rel="icon"[^>]*>/g, `<link rel="icon" href="data:image/svg+xml,${encodeURIComponent(icon)}">`);
replace(/<template id="tpl-pulse">[\s\S]*?<\/template>/g, file('pulse.html'));
replace(/<span>Pulse<\/span>/g, word);
replace(/<\/head>/g, `<style id="pulse-identity">\n${css}\n</style>\n</head>`);
writeFileSync(dst, doc, { flag: 'wx' });
