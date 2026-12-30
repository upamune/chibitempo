import { readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const dir = fileURLToPath(new URL('.', import.meta.url));
const { foundation, modes } = JSON.parse(readFileSync(`${dir}tokens.json`, 'utf8'));
const key = (s) => s.replace(/[A-Z]/g, (c) => `-${c.toLowerCase()}`);
const decl = (obj, p = '--pulse') =>
  Object.entries(obj)
    .map(([k, v]) => (typeof v === 'object' ? decl(v, `${p}-${key(k)}`) : `  ${p}-${key(k)}: ${v};`))
    .join('\n');
const wrap = (target, content) => `${target} {\n${content}\n}\n`;
writeFileSync(
  `${dir}tokens.css`,
  wrap(':root', decl(foundation)) +
    wrap(':root, [data-theme="light"]', `${decl(modes.light)}\n  color-scheme: light;`) +
    wrap('[data-theme="dark"]', `${decl(modes.dark)}\n  color-scheme: dark;`),
);
const map = {
  bg: 'bg',
  surface: 'surface',
  'surface-2': 'subtle',
  'surface-3': 'raised',
  border: 'line',
  'border-strong': 'outline',
  text: 'fg',
  muted: 'muted',
  accent: 'action',
  'accent-fg': 'on-action',
  'accent-soft': 'selected',
  danger: 'danger',
  'danger-fg': 'on-danger',
  mono: 'font-mono',
  radius: 'radius-md',
  'ease-out': 'motion-ease',
  'pulse-ink': 'mark-ink',
  'pulse-dot': 'mark-dot',
  'tr-ink': 'brand-ink',
  'tr-win': 'brand-paper',
  'j-key': 'status-running-fg',
  'j-str': 'status-completed-fg',
  'j-num': 'status-cancelled-fg',
  'j-lit': 'status-suspended-fg',
};
for (const s of Object.keys(modes.light.status)) {
  map[`${s}-f`] = `status-${s}-fg`;
  map[`${s}-b`] = `status-${s}-bg`;
}
const aliases = Object.entries(map)
  .map(([k, v]) => `  --${k}: var(--pulse-${v});`)
  .join('\n');
writeFileSync(
  `${dir}legacy.css`,
  wrap(
    ':root, :root[data-theme="light"], :root[data-theme="dark"]',
    `${aliases}\n  --glow: transparent;\n  --dots: color-mix(in srgb, var(--pulse-fg) 8%, transparent);`,
  ) +
    '.brand .pulse-name { width: 112px; display:block; color:var(--pulse-fg) }\n@media (max-width: 640px){ .brand .pulse-name { width: 98px } }\n',
);
