# Pulse brand and design system

**English** · [日本語](README.ja.md) · [Documentation](../../docs/README.md)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="logo/lockup-reverse.svg">
  <img alt="Pulse" src="logo/lockup-classic.svg" width="360">
</picture>

**Pick up where you left off.** Completed step results survive a worker crash. The name joins the
heartbeat of Blood with the rhythm of a scheduler. The mark is one beat of a heartbeat trace, and the
red dot is the step that runs now. When describing a failure, tell the reader what happened, which
results are safe, and how to resume.

<img src="artwork/social-1280x640.png" alt="The Pulse logo above a heartbeat trace that resumes after a gap" width="840">

## Choose an asset

| Use | Files | Guidance |
|---|---|---|
| README or navigation | [Horizontal](logo/lockup-classic.svg) / [Dark background](logo/lockup-reverse.svg) | At least 96 px wide. Leave a quarter of the mark's height clear on all sides. |
| Square or vertical layout | [Mark](logo/mark-classic.svg) / [Stacked](logo/stacked-classic.svg) | Use the mark alone at small sizes, starting at 24 px. |
| Name only | [Wordmark](logo/wordmark-classic.svg) / [Dark background](logo/wordmark-reverse.svg) | Use it where the mark already appears nearby. |
| Tabs and app icons | [Favicon](icons/favicon.svg) / [App](icons/app.png) / [Avatar](icons/avatar.png) | Use the small-size asset at 16–23 px. The favicon adapts to the theme. |
| Print and stickers | [Black](logo/lockup-black.svg) / [White](logo/lockup-white.svg) | One color, including the dot. |
| Social preview | [1280 × 640 PNG](artwork/social-1280x640.png) | Includes the background. Leave the artwork free of extra text or logos. |

The logo lettering consists of paths. Write the name as “Pulse” in text and `pulse` for the command.
Keep the trace and the dot together, and preserve the proportions and orientation.

## Colors

| Name | Color | Use |
|---|---|---|
| Ink | `#171417` | Trace and text |
| Paper | `#F4EDE3` | Background and reversed logo |
| Blood | `#EB3D3F` | Dot of the mark |
| Violet | `#655584` | Base action color |
| Dusk | `#CEC1ED` | Primary action in dark mode |

Use [theme tokens](system/tokens.json) in the UI. Apply `--pulse-action` to primary actions and
`--pulse-danger` to destructive ones. Pair status foregrounds with their backgrounds and include both
an icon and a label. Use `--pulse-line` for dividers and `--pulse-outline` for input borders.
The [contrast report](contrast.csv) checks a minimum ratio of 4.5 for text and 3 for borders and focus indicators.

## States of the mark

| State | When to use it | Look |
|---|---|---|
| awake | Default. Beats during a run. | The logo |
| happy | A run completed | Green dot |
| worried | A run failed or the connection dropped | Red, irregular trace |
| sleep | No recent changes | Muted, nearly flat trace |
| confused | An item could not be found | Muted trace with a question mark |
| guard | Authentication required | Trace with a key |

The mark reflects the whole screen. Label individual runs as pending, running, suspended, completed,
failed, or cancelled. Retrying describes a step. Explain failures in text and respect the system's
reduced-motion preference.

## Use the UI components

1. Load [tokens.css](system/tokens.css), [components.css](system/components.css), and
   [pulse.css](system/pulse.css) in that order. Put `class="pulse-ui"` on a parent and choose
   `data-theme="light"` or `data-theme="dark"`.
2. Include the template from [pulse.html](system/pulse.html) and insert
   `document.querySelector('#tpl-pulse').content.cloneNode(true)`. Set `data-mood` on `.pulse`
   and add `data-swing` only while running. `--tempo` sets the time for one direction.
3. Use system sans-serif with monospace IDs and timestamps. Use 24 px headings, 14 px body text,
   13 px code, and 12 px captions. Space elements in 4 px increments. Aim for 36 px controls
   and 44 px touch targets.

```html
<div class="pulse-ui" data-theme="dark">
  <button class="pulse-btn" type="button" data-kind="primary">Start run</button>
  <span class="pulse-badge" data-status="completed"><span aria-hidden="true">✓</span> completed</span>
</div>
```

Preview the dashboard in the brand colors in a separate file. Choose a new output filename.
The embedded dashboard stays unchanged.

```sh
node assets/brand/system/preview-ui.mjs ui/index.html /tmp/pulse-preview.html
```

After changing tokens, install SDK development dependencies and regenerate CSS and the contrast report.

```sh
node assets/brand/system/build.mjs
sdk/typescript/node_modules/.bin/biome check --write assets/brand/system
node assets/brand/system/check.mjs > assets/brand/contrast.csv
```
