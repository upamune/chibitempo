# chibitempo on GitHub Pages

The site uses local assets and plain HTML, JavaScript and CSS. Building it requires Python 3.9+ and Node.js 24 with npm. The recovery example runs on sample data in the browser. It never calls a chibitempo server.

The recovery example plays by itself while it is on screen. The worker crashes during the upload. After restarting, it reads the saved archive path from SQLite and retries the upload. `scenes` in `site.js` lists what each beat of the diagram shows. Picking a scene or pausing stops the loop, and with reduced motion it shows only the end of each scene.

From the repository root, build into a fresh directory and serve the output.

```sh
npm ci --prefix website --ignore-scripts
site=$(mktemp -d)
python3 scripts/build-site.py "$site"
python3 -m http.server --bind 127.0.0.1 --directory "$site" 8080
```

| URL | Source |
| --- | --- |
| `/` | `website/template.html` and `website/en.json` |
| `/ja/` | The same template with `website/ja.json` |

The public base URL is `https://upamune.github.io/chibitempo/`. Keep the canonical and social URLs in the templates in sync if you move the site. Each locale takes its agent prompt from the single fenced `text` block in `README.md` or `README.ja.md`. The manual setup link points to the quickstart in that README. Use `{{docSuffix}}` before `.md` in documentation links so Japanese pages open `.ja.md` files. The build checks that the linked files exist and match the page language. Only the contents of the build output belong at the Pages root.

## Chibi

The hero shows the Blender portrait immediately. When it enters the viewport, `turntable.js` imports the local Three.js module. The build bundles `assets/brand/model/chibi.bin` into that module. The source Blender and GLB files stay in the repository. See the [model instructions](../assets/brand/README.md#edit-the-3d-model) to regenerate the mesh.

Drag to rotate, tap to spin, or use the arrow keys and Home. When idle and facing the viewer, Chibi blinks after 2 seconds, then every 3–6 seconds. Each blink takes 220 ms. The renderer sleeps between blinks and the timer stops off screen. With reduced motion, Chibi keeps both eyes open and tapping turns the figure a quarter turn. Check both languages with WebGL 2 disabled as well. The portrait should remain visible.

## Publish

[Project website](../.github/workflows/pages.yml) builds the site on pull requests that change the website, READMEs, brand assets, build script or workflow. Pushing those changes to `main` publishes the same build output to GitHub Pages. To rebuild manually, run the workflow on `main`.

The repository's Pages source is GitHub Actions. Only the deployment job uses the `github-pages` environment and receives Pages and OIDC write permissions. Leave the environment restricted to the `main` branch. The old `gh-pages` branch is a snapshot and no longer needs updates.
