import { copyFileSync, cpSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, relative } from 'node:path';
import GithubSlugger from 'github-slugger';
import { Marked } from 'marked';

const output = process.argv[2];
const site = 'https://upamune.github.io/chibitempo/';
const repo = 'https://github.com/upamune/chibitempo';
const blob = `${repo}/blob/main/`;
const template = readFileSync('website/docs.html', 'utf8');
const external = readFileSync('website/external-link.svg', 'utf8');
const groups = [
  [
    'Get started',
    '使い始める',
    [
      ['', 'Overview', '概要', 'docs/README'],
      ['install', 'Installation', 'インストール', 'README'],
      ['agent-setup', 'Agent setup', 'エージェントで設定'],
      ['quickstart', 'First TypeScript job', '最初の TypeScript ジョブ'],
      ['shell-jobs', 'Shell jobs', 'シェルジョブ'],
      ['web-ui', 'Dashboard', 'ダッシュボード'],
    ],
  ],
  [
    'Build a workflow',
    'ワークフローを作る',
    [
      ['concepts', 'How recovery works', '再開の仕組み'],
      ['blood', 'Blood SDK', 'Blood SDK', 'sdk/blood/README'],
      ['sdk', 'TypeScript SDK', 'TypeScript SDK', 'sdk/typescript/README'],
      ['cli', 'CLI and MCP', 'CLI と MCP'],
      ['http-api', 'HTTP API', 'HTTP API'],
    ],
  ],
  [
    'Operate and develop',
    '運用と開発',
    [
      ['operations', 'Operations', '運用ガイド'],
      ['performance', 'Performance', 'パフォーマンス'],
      ['development', 'Development', '開発'],
      ['verification', 'Verify recovery', '再開の検証', 'verification/README'],
      ['security', 'Security policy', 'セキュリティ', 'SECURITY'],
    ],
  ],
];

function encodeHtml(text) {
  return text.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;').replaceAll('"', '&quot;');
}
function plain(html) {
  return html
    .replace(/<[^>]*>/g, ' ')
    .replaceAll('&lt;', '<')
    .replaceAll('&gt;', '>')
    .replaceAll('&quot;', '"')
    .replaceAll('&#39;', "'")
    .replaceAll('&amp;', '&')
    .replace(/\s+/g, ' ')
    .trim();
}
function write(path, data) {
  const file = join(output, path);
  mkdirSync(dirname(file), { recursive: true });
  writeFileSync(file, data);
}
for (const file of ['docs.js', 'docs.css']) copyFileSync(`website/${file}`, join(output, file));
cpSync('docs/images', join(output, 'assets/docs/images'), { recursive: true });

for (const ja of [false, true]) {
  const t = (en, jp) => (ja ? jp : en);
  const locale = t('', 'ja/');
  const dir = `${locale}docs/`;
  const lang = t('en', 'ja');
  const pages = groups.flatMap(([en, jp, items]) =>
    items.map(([key, title, titleJa, file = `docs/${key}`]) => ({
      group: t(en, jp),
      key,
      label: t(title, titleJa),
      source: file + t('.md', '.ja.md'),
      route: key ? `${key}/` : '',
    })),
  );
  const search = [];
  const summary = t(
    'A durable workflow engine written in Blood. Run Blood, TypeScript and shell jobs on one machine. Completed steps are saved in SQLite and reused after a restart.',
    'Blood で書かれた、1 台で動くワークフローエンジンです。Blood、TypeScript、シェルのジョブを実行し、再起動後は SQLite に保存したステップの結果を再利用します。',
  );
  const index = ['# chibitempo', `> ${summary}`];
  const full = [index.join('\n\n')];
  let last = '';
  for (const [i, page] of pages.entries()) {
    const { key, group, route, source, label } = page;
    const here = dir + route;
    const root = `${relative(here, '.')}/`;
    const base = key ? '../' : './';
    const other = `${t('ja/', '')}docs/${route}`;
    const url = site + here;
    const raw = readFileSync(source, 'utf8');
    const title = key ? (raw.match(/^# (.+)$/m)?.[1] ?? label) : t('Documentation', 'ドキュメント');
    // Keep the source prompt, code fences and example output byte-for-byte.
    const body = raw
      .replace(/^<h1>[\s\S]*?<\/h1>\s*/, '')
      .replace(/^# .+\n+/, '')
      .replace(/^(?:\*\*English\*\*|\[English\]).*\n+/, '')
      .replace(/^\[README\].*\n+/, '');
    if (group !== last) {
      index.push(`## ${group}`);
      last = group;
    }
    const markdown = `https://raw.githubusercontent.com/upamune/chibitempo/main/${source}`;
    index.push(`- [${title}](${markdown})`);

    function resolve(href) {
      if (href.startsWith('#')) return href;
      const local = new URL(href, blob + source).href;
      if (!local.startsWith(blob))
        return local.startsWith('https:') || local.startsWith('mailto:') || local.startsWith('http:') ? local : '#';
      const [file, anchor] = local.slice(blob.length).split('#');
      if (file.startsWith('docs/images/')) return `${root}assets/${file}`;
      const target = pages.find((p) => p.source === file);
      if (!target) return file.endsWith('/') ? `${repo}/tree/main/${file}` : local;
      return base + target.route + (anchor ? `#${anchor}` : '');
    }
    const toc = [];
    const slugger = new GithubSlugger();
    const parser = new Marked({
      gfm: true,
      renderer: {
        heading({ tokens, depth }) {
          const html = this.parser.parseInline(tokens);
          const text = plain(html.replace(/<[^>]*>/g, ''));
          const id = slugger.slug(text);
          if (depth === 2) toc.push({ id, text });
          return `<h${depth} id="${encodeHtml(id)}">${html}<a class="anchor" aria-label="${t('Link to', 'リンク')} ${encodeHtml(text)}" href="#${encodeHtml(id)}">#</a></h${depth}>\n`;
        },
        link({ href, tokens }) {
          return `<a href="${encodeHtml(resolve(href))}">${this.parser.parseInline(tokens)}</a>`;
        },
        image({ href, text }) {
          return `<img loading="lazy" src="${encodeHtml(resolve(href))}" alt="${encodeHtml(text)}">`;
        },
        html({ text }) {
          return encodeHtml(text);
        },
      },
    });
    const html = parser
      .parse(body)
      .replaceAll('<table>', '<div class="table"><table>')
      .replaceAll('</table>', '</table></div>');
    // Absolute references make the combined Markdown readable outside the repository.
    const standalone = body
      .split(/(^```[^\n]*\n[\s\S]*?^```$)/gm)
      .map((piece, n) =>
        n % 2
          ? piece
          : piece.replace(/(\]\()([^\s)]+)\)/g, (_, open, href) => `${open + new URL(resolve(href), url).href})`),
      )
      .join('');
    full.push(`# ${title}\n\n${url}\n\n${standalone.trim()}`);
    const sections = html.split(/<h2 id="[^"]+">.*?<\/h2>/);
    sections.forEach((part, j) => {
      const heading = toc[j - 1];
      search.push({
        title,
        label,
        heading: heading?.text ?? '',
        href: route + (heading ? `#${heading.id}` : ''),
        body: plain(part) || (!key ? summary : ''),
      });
    });
    const nav = groups
      .map(([en, jp, items]) => {
        const links = items
          .map(
            ([slug, l, lja]) =>
              `<a href="${base}${slug ? `${slug}/` : ''}" ${slug === key ? 'aria-current="page"' : ''}>${t(l, lja)}</a>`,
          )
          .join('');
        return `<h2>${t(en, jp)}</h2>${links}`;
      })
      .join('');
    const pager = [pages[i - 1], pages[i + 1]]
      .map((p, j) =>
        p
          ? `<a rel="${j ? 'next' : 'prev'}" href="${base + p.route}"><small>${j ? t('Next', '次へ') : t('Previous', '前へ')}</small>${p.label}</a>`
          : '',
      )
      .join('');
    const values = {
      lang,
      root,
      base,
      locale,
      url,
      otherLang: t('ja', 'en'),
      other,
      otherLabel: t('日本語', 'English'),
      external,
      repo,
      nav,
      group,
      title: encodeHtml(title),
      pager,
      description: encodeHtml((key ? plain(html) : summary).slice(0, 165)),
      intro: key
        ? ''
        : `<p class="summary">${summary}</p><img class="walk" alt="" width="164" height="164" src="${root}assets/chibi/chibi-walk.png">`,
      html,
      source: blob + source,
      raw: markdown,
      view: t('View source', 'ソースを見る'),
      menu: t('Menu', 'メニュー'),
      contents: t('On this page', 'このページの内容'),
      toc: toc.map(({ id, text }) => `<a href="#${encodeHtml(id)}">${encodeHtml(text)}</a>`).join(''),
      search: t('Search docs', 'ドキュメントを検索'),
      close: t('Close', '閉じる'),
      skip: t('Skip to content', '本文へ移動'),
      agents: t('For agents', 'エージェント向け'),
    };
    write(
      `${here}index.html`,
      template.replace('<html lang="en">', `<html lang="${lang}">`).replace(/\{\{(\w+)\}\}/g, (_, name) => {
        if (!(name in values)) throw new Error(`Missing ${name}`);
        return values[name];
      }),
    );
  }
  write(`${dir}search.json`, JSON.stringify(search));
  write(`${locale}llms.txt`, `${index.join('\n\n').replaceAll('\n\n- [', '\n- [')}\n`);
  write(`${locale}llms-full.txt`, `${full.join('\n\n---\n\n')}\n`);
}
