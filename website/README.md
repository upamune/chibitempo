# chibitempo on GitHub Pages

The site uses local assets and plain HTML, JavaScript and CSS. It needs Python 3.9+ to build. The recovery example and the brand page operate on samples in the browser. They never call a chibitempo server.

From the repository root, build into a fresh directory and serve the output.

```sh
site=$(mktemp -d)
python3 scripts/build-site.py "$site"
python3 -m http.server --bind 127.0.0.1 --directory "$site" 8080
```

| URL | Source |
| --- | --- |
| `/` | `website/template.html` and `website/en.json` |
| `/ja/` | The same template with `website/ja.json` |
| `/brand/` | `website/brand.html`, `website/brand.js` and [the design system](../assets/brand/) |
| `/chibitempo-brand.zip` | The contents of `assets/brand/` |

The public base URL is `https://upamune.github.io/chibitempo/`. Keep the canonical and social URLs in the templates in sync if you move the site. Only the contents of the build output belong at the Pages root.

## Publish

GitHub Pages serves the root of the `gh-pages` branch. The repository keeps editable sources on `main`. To publish an update, start with the clean build above and use a separate worktree. Review the staged changes before committing.

```sh
git fetch origin gh-pages:refs/remotes/origin/gh-pages
pages=$(mktemp -d)
git worktree add --detach "$pages" origin/gh-pages
git -C "$pages" rm -r --quiet .
cp -R "$site"/. "$pages"/
git -C "$pages" add -A
git -C "$pages" diff --cached --stat
git -C "$pages" commit -m "Publish the chibitempo project site"
git -C "$pages" push origin HEAD:gh-pages
git worktree remove "$pages"
```
