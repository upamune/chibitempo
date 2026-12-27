# chibitempo on GitHub Pages

The site uses local assets and plain HTML, JavaScript and CSS. It needs Python 3.9+ to build. The recovery example and the brand page operate on samples in the browser. They never call a chibitempo server.

The recovery example plays by itself while it is on screen. `scenes` in `site.js` lists what each beat of the diagram shows. Picking a scene or pausing stops the loop, and with reduced motion it shows only the end of each scene.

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

The public base URL is `https://upamune.github.io/chibitempo/`. Keep the canonical and social URLs in the templates in sync if you move the site. The download command takes its version from `package.blood`. Only the contents of the build output belong at the Pages root.
The landing pages and brand guide share `turntable.html`, `turntable.css` and `turntable.js`. The still image loads first. Rotating Chibi loads a single 8 × 6 WebP sheet rendered in Blender. The full Blender and GLB files are downloads only. See the [model instructions](../assets/brand/README.md#3d-モデルの編集) for re-exporting the assets.


## Publish

[Project website](../.github/workflows/pages.yml) builds the site on pull requests that change the website, brand assets, build script or workflow. Pushing those changes to `main` publishes the same build output to GitHub Pages. To rebuild manually, run the workflow on `main`.

The repository's Pages source is GitHub Actions. Only the deployment job uses the `github-pages` environment and receives Pages and OIDC write permissions. Leave the environment restricted to the `main` branch. The old `gh-pages` branch is a snapshot and no longer needs updates.
