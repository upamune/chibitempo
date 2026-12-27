"""Build the bilingual project pages and the downloadable brand kit with Python 3."""

import html
import json
from pathlib import Path
import re
import shutil
import sys
import zipfile

root = Path(__file__).resolve().parents[1]
assets = root / "assets/brand"
web = root / "website"
out = Path(sys.argv[1]) if len(sys.argv) > 1 else root / "build/site"
if out.exists() and any(out.iterdir()):
    raise SystemExit(f"Use an empty destination: {out}")
out.mkdir(parents=True, exist_ok=True)
(out / "ja").mkdir()
(out / "brand").mkdir()
(out / ".nojekyll").touch()
shutil.copytree(assets, out / "assets")
for name in ("site.js", "site.css", "brand.js", "brand.css", "turntable.js", "turntable.css"):
    shutil.copyfile(web / name, out / name)

def render(source, values):
    def lookup(match):
        return values[match[1]]
    return re.sub(r"\{\{(\w+)\}\}", lookup, source)

chibi = (assets / "system/chibi.html").read_text().strip().split(">", 1)[1].removesuffix("</template>")
chibi = chibi.replace('class="chibi ct-chibi"', 'class="chibi ct-chibi" data-mood="awake"')
turntable = (web / "turntable.html").read_text().strip()
template = (web / "template.html").read_text()
version = re.search(r'^    version: "([^"]+)"$', (root / "package.blood").read_text(), re.M)[1]
for lang in ("en", "ja"):
    jp = lang == "ja"
    strings = json.loads((web / f"{lang}.json").read_text())
    assert len(strings["labels"].split("|")) == 4
    assert len(strings["states"].split("|")) == 7
    values = {k: html.escape(v) for k, v in strings.items()}
    values.update(
        repo="https://github.com/upamune/chibitempo",
        version=version,
        chibi=chibi, base="../" if jp else "./",
        locale="ja/" if jp else "", otherLang="en" if jp else "ja",
        otherLink="../" if jp else "./ja/",
    )
    values["turntable"] = render(turntable, values)
    if jp:
        rotate_ja = values["rotate"]
    page = render(template.replace('<html lang="en">', f'<html lang="{lang}">'), values)
    (out / values["locale"] / "index.html").write_text(page)

def badge(state):
    icon = (assets / f"icons/{state}.svg").read_text().strip()
    return f'<span class="ct-badge" data-status="{state}">{icon}{state}</span>'

def row(state, name, run_id, attempt, duration):
    return (
        f'<tr data-state="{state}"><td class="ct-code">{run_id}</td><td>{name}</td>'
        f'<td>{badge(state)}</td><td class="ct-code">{attempt}</td><td class="ct-code">{duration}</td></tr>'
    )

moods = {
    "awake": "通常。実行数に応じて右耳が振れます。",
    "happy": "完了を検知。両目を細めて喜びます。",
    "worried": "新たな失敗や接続の問題を検知。詳細は画面の警告で伝えます。",
    "sleep": "しばらく変化がありません。耳を止めて眠ります。",
    "confused": "対象が見つかりません。検索条件の確認を促します。",
    "guard": "認証が必要です。鍵の印を添えます。",
}
samples = [
    ("running", "nightly-backup", "8dcf21a0", 2, "427 ms"),
    ("completed", "send-report", "421a976c", 1, "1.2 s"),
    ("suspended", "wait-for-approval", "839a1bde", 1, "10 min"),
    ("pending", "sync-contacts", "075b2cc4", 1, "—"),
    ("failed", "upload-archive", "d7ee231f", 3, "12 s"),
    ("cancelled", "stale-export", "54a19d20", 1, "18 ms"),
]
palette = json.loads((assets / "system/tokens.json").read_text())["foundation"]["brand"]
guide = render((web / "brand.html").read_text(), dict(
    chibi=chibi,
    turntable=render(turntable, dict(base="../", rotate=rotate_ja, alt="紫のマフラーと白い仮面を身につけた黒うさぎの Chibi")),
    moods="".join(
        f'<button type="button" class="ct-btn" data-face="{m}" data-meaning="{desc}" '
        f'aria-pressed="{str(m == "awake").lower()}">{m}</button>' for m, desc in moods.items()
    ),
    palette="".join(f'<div class="{k}">{k.title()}<code>{v}</code></div>' for k, v in palette.items()),
    options="".join(f'<option>{s[0]}</option>' for s in samples),
    rows="".join(row(*sample) for sample in samples),
    retry=badge("retrying"),
))
(out / "brand/index.html").write_text(guide)
with zipfile.ZipFile(out / "chibitempo-brand.zip", "w", zipfile.ZIP_DEFLATED) as bundle:
    for path in sorted(assets.rglob("*")):
        if path.is_file():
            meta = zipfile.ZipInfo("chibitempo-brand/" + path.relative_to(assets).as_posix())
            bundle.writestr(meta, path.read_bytes(), compress_type=zipfile.ZIP_DEFLATED)
print(f"Built {out}")
