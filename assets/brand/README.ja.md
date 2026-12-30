# Pulse のブランドとデザインシステム

[English](README.md) · **日本語**

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="logo/lockup-reverse.svg">
  <img alt="Pulse" src="logo/lockup-classic.svg" width="360">
</picture>

**止まっても、続きから。** ワーカーが落ちても、保存したステップの結果は残る。Pulse という名前は、Blood の鼓動とスケジューラーのリズムを重ねたものです。マークは心電図の 1 拍で、赤い点は今動いているステップを表します。文章では動作を先に伝え、失敗時には保存済みの範囲と再開方法を添えます。

<img src="artwork/social-1280x640.png" alt="Pulse のロゴと、途切れた後に再開する心電図の波形" width="840">

## 素材の選び方

| 場所 | ファイル | 使い方 |
| --- | --- | --- |
| README、ナビゲーション | [横組み](logo/lockup-classic.svg) / [暗い背景](logo/lockup-reverse.svg) | 幅 96 px 以上。周囲にマーク高の 1/4 以上を確保 |
| 正方形、縦組み | [単体](logo/mark-classic.svg) / [縦組み](logo/stacked-classic.svg) | 単体は 24 px から。小さいときは文字を省略 |
| 名前だけ | [ワードマーク](logo/wordmark-classic.svg) / [暗い背景](logo/wordmark-reverse.svg) | マークが近くにある場所で使用 |
| タブとアプリアイコン | [favicon](icons/favicon.svg) / [アプリ](icons/app.png) / [アバター](icons/avatar.png) | 16〜23 px は小サイズ専用。favicon はテーマに追従 |
| 紙、ステッカー | [黒](logo/lockup-black.svg) / [白](logo/lockup-white.svg) | 点も含めて 1 色 |
| OGP、リポジトリのソーシャルプレビュー | [1280 × 640 PNG](artwork/social-1280x640.png) | 背景込みのデータ。上に文字やロゴを重ねない |

ロゴの文字はすべてパスです。文章では「Pulse」、コマンドは `pulse` と書きます。波形と点は切り離さず、縦横比の変更、左右反転、書体の置き換えは避けます。

## 基本色

| 名前 | 色 | 用途 |
| --- | --- | --- |
| Ink | `#171417` | 波形、文字 |
| Paper | `#F4EDE3` | 背景、反転ロゴ |
| Blood | `#EB3D3F` | マークの点 |
| Violet | `#655584` | 操作色の基準 |
| Dusk | `#CEC1ED` | 暗い画面の主操作 |

UI では固定色の代わりに [テーマ別トークン](system/tokens.json) を使います。主操作は `--pulse-action`、危険な操作は `--pulse-danger`。各状態の前景と背景は対で指定し、ステータスにはアイコンと状態名を併記します。区切り線の `--pulse-line` と入力欄の輪郭の `--pulse-outline` は用途を分けます。[検証表](contrast.csv) は文字 4.5、輪郭とフォーカス 3 を下限にした色の組み合わせの確認です。

## マークの状態

| 状態 | 用途 | 見た目 |
| --- | --- | --- |
| awake | 通常。実行中は拍を打つ | ロゴと同じ |
| happy | 完了を検知 | 点が緑 |
| worried | 失敗または接続異常 | 赤い乱れた波形 |
| sleep | 変化がないとき | 淡い、ほぼ平らな波形 |
| confused | 対象が見つからない | 淡い波形に疑問符 |
| guard | 認証が必要 | 波形に鍵 |

マークは画面全体の状況を示します。個々の run は pending、running、suspended、completed、failed、cancelled の6種類で表示します。retrying はステップの再試行です。マークは補助表現にとどめ、失敗を本文でも伝えます。動きは OS の設定に従って抑えます。

## 組み込み

1. [tokens.css](system/tokens.css)、[components.css](system/components.css)、[pulse.css](system/pulse.css) をこの順で読み込みます。親に `class="pulse-ui"`、テーマの切り替えには `data-theme="light"` または `data-theme="dark"` を指定します。
2. [pulse.html](system/pulse.html) の template を HTML に置き、`document.querySelector('#tpl-pulse').content.cloneNode(true)` を挿入します。`.pulse` に `data-mood` と、実行中のみ `data-swing` を指定します。片道の時間は `--tempo` で制御します。
3. 文字は OS 標準のサンセリフ、ID と時刻は等幅。見出し 24 px、本文 14 px、コード 13 px、補足 12 px。余白は 4 px 単位、操作対象は通常 36 px、タッチ操作は 44 px を基準にします。

```html
<div class="pulse-ui" data-theme="dark">
  <button class="pulse-btn" type="button" data-kind="primary">Start run</button>
  <span class="pulse-badge" data-status="completed"><span aria-hidden="true">✓</span> completed</span>
</div>
```

リポジトリのルートで次を実行すると、現行のダッシュボードにブランドの配色を当てた確認用コピーを作れます。新しいファイル名を指定してください。埋め込み済みの本体には影響しません。

```sh
node assets/brand/system/preview-ui.mjs ui/index.html /tmp/pulse-preview.html
```

トークンを変更したときは、SDK の開発依存をインストールした上で CSS と検証表を再生成します。

```sh
node assets/brand/system/build.mjs
sdk/typescript/node_modules/.bin/biome check --write assets/brand/system
node assets/brand/system/check.mjs > assets/brand/contrast.csv
```
