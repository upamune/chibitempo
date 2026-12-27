# chibitempo のブランドとデザインシステム

[English](README.md) · **日本語**

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="logo/lockup-reverse.svg">
  <img alt="chibitempo" src="logo/lockup-classic.svg" width="360">
</picture>

**止まっても、続きから。** ワーカーが落ちても、保存したステップの結果は残る。Chibi はその道を歩く黒うさぎです。耳のおもりが実行のテンポを、森を通る赤い糸と白い点が処理の経路とチェックポイントを表します。文章では動作を先に伝え、失敗時には保存済みの範囲と再開方法を添えます。

<img src="artwork/checkpoints.webp" alt="森のチェックポイントをたどる Chibi" width="840">

## 素材の選び方

| 場所 | ファイル | 使い方 |
| --- | --- | --- |
| README、ナビゲーション | [横組み](logo/lockup-classic.svg) / [暗い背景](logo/lockup-reverse.svg) | 幅 128 px 以上。周囲にマーク高の 1/4 以上を確保 |
| 正方形、縦組み | [単体](logo/mark-classic.svg) / [縦組み](logo/stacked-classic.svg) | 単体は 24 px から。小さいときは文字を省略 |
| タブとアプリアイコン | [favicon](icons/favicon.svg) / [アプリ](icons/app.png) / [アバター](icons/avatar.png) | 16〜23 px は小サイズ専用。favicon はテーマに追従 |
| 紙、ステッカー | [黒](logo/lockup-black.svg) / [白](logo/lockup-white.svg) | 1色のときは耳のおもりを切れ込みで区切る |
| キャラクター | [全身 SVG](chibi/chibi-walk.svg) / [透過 PNG](chibi/chibi-walk.png) | 高さ 96 px 以上。生成りの明るい背景で使用 |
| 3D モデル | [Blender](model/chibi.blend) / [glTF](model/chibi.glb) / [透過 WebP](model/chibi.webp) | [サイト](https://upamune.github.io/chibitempo/ja/)の先頭で回転表示 |
| OGP、リポジトリのソーシャルプレビュー | [1280 × 640 PNG](artwork/social-1280x640.png) | 背景込みのデータ。上に文字やロゴを重ねない |

ロゴの文字はすべてパスです。小文字表記、画面左の耳の切れ込み、右のおもりを維持します。縦横比の変更、左右反転、書体の置き換え、目の周囲の装飾は避けます。

## 基本色

| 名前 | 色 | 用途 |
| --- | --- | --- |
| Ink | `#171417` | うさぎ、文字 |
| Paper | `#F4EDE3` | 背景、反転ロゴ |
| Blood | `#EB3D3F` | おもりとチェックポイントを結ぶ糸 |
| Scarf | `#655584` | マフラー、操作色の基準 |
| Bone | `#F1DFC7` | 仮面 |
| Dusk | `#CEC1ED` | 暗い画面の主操作 |

UI では固定色の代わりに [テーマ別トークン](system/tokens.json) を使います。主操作は `--ct-action`、危険な操作は `--ct-danger`。各状態の前景と背景は対で指定し、ステータスにはアイコンと状態名を併記します。区切り線の `--ct-line` と入力欄の輪郭の `--ct-outline` は用途を分けます。[検証表](contrast.csv) は文字 4.5、輪郭とフォーカス 3 を下限にした色の組み合わせの確認です。

## Chibi

| 表情 | 用途 | 素材 |
| --- | --- | --- |
| awake | 通常。実行中は右耳を振る | [明](chibi/awake-classic.svg) / [暗](chibi/awake-reverse.svg) |
| happy | 完了を検知 | [明](chibi/happy-classic.svg) / [暗](chibi/happy-reverse.svg) |
| worried | 失敗または接続異常 | [明](chibi/worried-classic.svg) / [暗](chibi/worried-reverse.svg) |
| sleep | 変化がないとき | [明](chibi/sleep-classic.svg) / [暗](chibi/sleep-reverse.svg) |
| confused | 対象が見つからない | [明](chibi/confused-classic.svg) / [暗](chibi/confused-reverse.svg) |
| guard | 認証が必要 | [明](chibi/guard-classic.svg) / [暗](chibi/guard-reverse.svg) |

Chibi は画面全体の状況を示します。個々の run は pending、running、suspended、completed、failed、cancelled の6種類で表示します。retrying はステップの再試行です。目と耳は補助表現にとどめ、失敗を本文でも伝えます。動きは OS の設定に従って抑えます。

## 3D モデルの編集

[モデル](model/chibi.blend) は Blender 5.2 LTS で作成した、歩くポーズの Chibi です。仮面、耳、おもり、マフラー、手足を個別に編集できます。
ルートの `Chibi • turn here` を Z 軸で回すと、ライトやカメラを動かさずに全方向から確認できます。外部テクスチャやアドオンの追加は不要です。

ファイルを保存したら、リポジトリのルートで以下を実行します。Blender 同梱の Python で GLB、正面画像、サイト用の軽量メッシュ（`chibi.bin`）を再生成します。

```sh
blender -b --factory-startup assets/brand/model/chibi.blend --python-exit-code 1 -P scripts/render-chibi.py
```

軽量メッシュには頂点ごとの色と接触部分の影を記録します。[Three.js の描画処理](../../website/chibi.js) はマテリアル名の先頭 2 桁で仮面、目、おもり、マフラーの質感を区別します。編集時はこの番号を維持してください。

[サイトのビルド](../../website/README.md) は書き出し済みの素材を使用します。モデルと一緒に書き出し結果もコミットしてください。

## 組み込み

1. [tokens.css](system/tokens.css)、[components.css](system/components.css)、[chibi.css](system/chibi.css) をこの順で読み込みます。親に `class="ct-ui"`、テーマの切り替えには `data-theme="light"` または `data-theme="dark"` を指定します。
2. [chibi.html](system/chibi.html) の template を HTML に置き、`document.querySelector('#tpl-chibi').content.cloneNode(true)` を挿入します。`.ct-chibi` に `data-mood` と、実行中のみ `data-swing` を指定します。片道の時間は `--tempo` で制御します。
3. 文字は OS 標準のサンセリフ、ID と時刻は等幅。見出し 24 px、本文 14 px、コード 13 px、補足 12 px。余白は 4 px 単位、操作対象は通常 36 px、タッチ操作は 44 px を基準にします。

```html
<div class="ct-ui" data-theme="dark">
  <button class="ct-btn" type="button" data-kind="primary">Start run</button>
  <span class="ct-badge" data-status="completed"><span aria-hidden="true">✓</span> completed</span>
</div>
```

リポジトリのルートで次を実行すると、現行のダッシュボードに配色と Chibi を当てた確認用コピーを作れます。新しいファイル名を指定してください。埋め込み済みの本体には影響しません。

```sh
node assets/brand/system/preview-ui.mjs ui/index.html /tmp/chibitempo-preview.html
```

トークンを変更したときは、SDK の開発依存をインストールした上で CSS と検証表を再生成します。

```sh
node assets/brand/system/build.mjs
sdk/typescript/node_modules/.bin/biome check --write assets/brand/system
node assets/brand/system/check.mjs > assets/brand/contrast.csv
```
