# chibitempo brand and design system

**English** · [日本語](README.ja.md) · [Documentation](../../docs/README.md)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="logo/lockup-reverse.svg">
  <img alt="chibitempo" src="logo/lockup-classic.svg" width="360">
</picture>

**Pick up where you left off.** Completed step results survive a worker crash. Chibi, the black
rabbit, follows that path through the forest. The weight on one ear keeps time. The red thread
traces the workflow and the white dots mark checkpoints. When describing a failure, tell the
reader what happened, which results are safe, and how to resume.

<img src="artwork/checkpoints.webp" alt="Chibi follows checkpoints through the forest" width="840">

## Choose an asset

| Use | Files | Guidance |
|---|---|---|
| README or navigation | [Horizontal](logo/lockup-classic.svg) / [Dark background](logo/lockup-reverse.svg) | At least 128 px wide. Leave a quarter of the mark's height clear on all sides. |
| Square or vertical layout | [Mark](logo/mark-classic.svg) / [Stacked](logo/stacked-classic.svg) | Use the mark alone at small sizes, starting at 24 px. |
| Tabs and app icons | [Favicon](icons/favicon.svg) / [App](icons/app.png) / [Avatar](icons/avatar.png) | Use the small-size asset at 16–23 px. The favicon adapts to the theme. |
| Print and stickers | [Black](logo/lockup-black.svg) / [White](logo/lockup-white.svg) | Keep the cutout around the ear weight in monochrome. |
| Character | [Full-body SVG](chibi/chibi-walk.svg) / [Transparent PNG](chibi/chibi-walk.png) | At least 96 px tall on a light, warm background. |
| 3D model | [Blender](model/chibi.blend) / [glTF](model/chibi.glb) / [Transparent WebP](model/chibi.webp) | The [homepage](https://upamune.github.io/chibitempo/) shows the rotating model. |
| Social preview | [1280 × 640 PNG](artwork/social-1280x640.png) | Includes the background. Leave the artwork free of extra text or logos. |

The logo lettering consists of paths. Keep the lowercase wordmark, notch on the viewer's left,
and weight on the right. Preserve the proportions and orientation. Keep the original lettering
and leave the eyes free of decoration.

## Colors

| Name | Color | Use |
|---|---|---|
| Ink | `#171417` | Rabbit and text |
| Paper | `#F4EDE3` | Background and reversed logo |
| Blood | `#EB3D3F` | Weight and checkpoint thread |
| Scarf | `#655584` | Scarf and base action color |
| Bone | `#F1DFC7` | Mask |
| Dusk | `#CEC1ED` | Primary action in dark mode |

Use [theme tokens](system/tokens.json) in the UI. Apply `--ct-action` to primary actions and
`--ct-danger` to destructive ones. Pair status foregrounds with their backgrounds and include both
an icon and a label. Use `--ct-line` for dividers and `--ct-outline` for input borders.
The [contrast report](contrast.csv) checks a minimum ratio of 4.5 for text and 3 for borders and focus indicators.

## Chibi

| Expression | When to use it | Assets |
|---|---|---|
| awake | Default. Swing the right ear during a run. | [Light](chibi/awake-classic.svg) / [Dark](chibi/awake-reverse.svg) |
| happy | A run completed | [Light](chibi/happy-classic.svg) / [Dark](chibi/happy-reverse.svg) |
| worried | A run failed or the connection dropped | [Light](chibi/worried-classic.svg) / [Dark](chibi/worried-reverse.svg) |
| sleep | No recent changes | [Light](chibi/sleep-classic.svg) / [Dark](chibi/sleep-reverse.svg) |
| confused | An item could not be found | [Light](chibi/confused-classic.svg) / [Dark](chibi/confused-reverse.svg) |
| guard | Authentication required | [Light](chibi/guard-classic.svg) / [Dark](chibi/guard-reverse.svg) |

Chibi reflects the whole screen. Label individual runs as pending, running, suspended, completed,
failed, or cancelled. Retrying describes a step. Explain failures in text and respect the system's
reduced-motion preference.

## Edit the 3D model

The [Blender 5.2 LTS model](model/chibi.blend) shows Chibi walking. Edit the mask, ears, weight,
scarf, and limbs separately. Rotate the `Chibi • turn here` root around Z to keep the lights and
camera fixed. The file needs no extra textures or add-ons.

Save your changes and run the following command from the repository root. Blender's bundled Python
regenerates the GLB, front portrait, and compact `chibi.bin` mesh.

```sh
blender -b --factory-startup assets/brand/model/chibi.blend --python-exit-code 1 -P scripts/render-chibi.py
```

The compact mesh stores vertex colors and contact shadows. The [Three.js renderer](../../website/chibi.js)
reads the first two digits of material names to distinguish the mask, eyes, weight, and scarf.
Preserve those numbers. The [site build](../../website/README.md) uses exported files, so commit
them with the model.

## Use the UI components

1. Load [tokens.css](system/tokens.css), [components.css](system/components.css), and
   [chibi.css](system/chibi.css) in that order. Put `class="ct-ui"` on a parent and choose
   `data-theme="light"` or `data-theme="dark"`.
2. Include the template from [chibi.html](system/chibi.html) and insert
   `document.querySelector('#tpl-chibi').content.cloneNode(true)`. Set `data-mood` on `.ct-chibi`
   and add `data-swing` only while running. `--tempo` sets the time for one direction.
3. Use system sans-serif with monospace IDs and timestamps. Use 24 px headings, 14 px body text,
   13 px code, and 12 px captions. Space elements in 4 px increments. Aim for 36 px controls
   and 44 px touch targets.

```html
<div class="ct-ui" data-theme="dark">
  <button class="ct-btn" type="button" data-kind="primary">Start run</button>
  <span class="ct-badge" data-status="completed"><span aria-hidden="true">✓</span> completed</span>
</div>
```

Preview the dashboard colors and mascot in a separate file. Choose a new output filename.
The embedded dashboard stays unchanged.

```sh
node assets/brand/system/preview-ui.mjs ui/index.html /tmp/chibitempo-preview.html
```

After changing tokens, install SDK development dependencies and regenerate CSS and the contrast report.

```sh
node assets/brand/system/build.mjs
sdk/typescript/node_modules/.bin/biome check --write assets/brand/system
node assets/brand/system/check.mjs > assets/brand/contrast.csv
```
