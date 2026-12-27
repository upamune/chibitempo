"""Build the bilingual project pages with Python 3 and esbuild."""

import html
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys

root = Path(__file__).resolve().parents[1]
assets = root / "assets/brand"
web = root / "website"
out = Path(sys.argv[1]) if len(sys.argv) > 1 else root / "build/site"
if out.exists() and any(out.iterdir()):
    raise SystemExit(f"Use an empty destination: {out}")
out.mkdir(parents=True, exist_ok=True)
(out / "ja").mkdir()
(out / ".nojekyll").touch()
shutil.copytree(assets, out / "assets", ignore=shutil.ignore_patterns("*.blend*", "*.glb", "*.bin"))
for name in ("site.js", "site.css", "turntable.js", "turntable.css"):
    shutil.copyfile(web / name, out / name)

# Inline the packed mesh in the lazy module so the site needs no fetch or CDN.
modules = web / "node_modules"
subprocess.run([
    modules / ".bin/esbuild", web / "chibi.js", "--bundle", "--minify", "--format=esm",
    "--loader:.bin=binary", f"--outfile={out / 'chibi.js'}",
], check=True)
shutil.copyfile(modules / "three/LICENSE", out / "three-LICENSE.txt")


def render(source, values):
    def lookup(match):
        return values[match[1]]
    return re.sub(r"\{\{(\w+)\}\}", lookup, source)

chibi = (assets / "system/chibi.html").read_text().strip().split(">", 1)[1].removesuffix("</template>")
chibi = chibi.replace('class="chibi ct-chibi"', 'class="chibi ct-chibi" data-mood="awake"')
turntable = (web / "turntable.html").read_text().strip()
external_icon = (web / "external-link.svg").read_text().strip()
template = (web / "template.html").read_text()
repo = "https://github.com/upamune/chibitempo"
for lang in ("en", "ja"):
    jp = lang == "ja"
    suffix = ".ja" if jp else ""
    setup_guide = f"{repo}/blob/main/docs/agent-setup{suffix}.md"
    strings = json.loads((web / f"{lang}.json").read_text())
    assert len(strings["labels"].split("|")) == 4
    assert len(strings["states"].split("|")) == 9
    values = {k: html.escape(v) for k, v in strings.items()}
    # Keep the copy button and the README's copyable prompt identical.
    readme = f"README{suffix}.md"
    prompts = re.findall(r"^```text\n(.+?)\n```$", (root / readme).read_text(), re.M | re.S)
    if len(prompts) != 1 or not prompts[0].endswith("\n" + setup_guide):
        raise SystemExit(f"Expected one setup prompt ending with the guide URL in {readme}")
    values.update(
        repo=repo, readme=readme, setupGuide=setup_guide, docSuffix=suffix,
        prompt=html.escape(prompts[0].removesuffix("\n" + setup_guide)),
        externalIcon=external_icon,
        chibi=chibi, base="../" if jp else "./",
        locale="ja/" if jp else "", otherLang="en" if jp else "ja",
        otherLink="../" if jp else "./ja/",
    )
    values["turntable"] = render(turntable, values)
    page = render(template.replace('<html lang="en">', f'<html lang="{lang}">'), values)
    for path in re.findall(rf'href="{re.escape(repo)}/blob/main/([^"#]+\.md)(?:#[^"]*)?"', page):
        if path.endswith(".ja.md") != jp or not (root / path).is_file():
            raise SystemExit(f"Invalid documentation link on the {lang} page: {path}")
    (out / values["locale"] / "index.html").write_text(page)

print(f"Built {out}")
