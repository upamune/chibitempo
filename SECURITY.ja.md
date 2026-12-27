# セキュリティポリシー

[English](SECURITY.md) · **日本語**

## 脆弱性を報告する

[@upamune の GitHub プロフィール](https://github.com/upamune) に記載のメールアドレスへ、件名に
「chibitempo security report」と入れてご連絡ください。修正や回避策が用意できるまで、公開の Issue や
プルリクエスト、ディスカッションへの詳細の投稿はお控えください。

サーバーと SDK のバージョン、OS、運用方法、影響、架空のデータを使った最小限の再現手順をお知らせください。
ログから認証情報、実際のジョブの入出力、非公開の URL を取り除いてください。
データベースやトークンファイルの送付は不要です。

## サポート対象

[サーバー](https://github.com/upamune/chibitempo/releases/latest) と
[npm SDK](https://www.npmjs.com/package/chibitempo) の最新安定版を対象に修正します。
それぞれ独立してリリースします。旧版と開発版には専用の保守ブランチがありません。

## サーバーの運用

待ち受けはループバックに限定し、認証を有効にしてトークンファイルを使ってください。
シェルジョブの実行権限は信頼できる人だけに渡してください。
導入前に[サーバーのアクセス制御](docs/operations.ja.md#セキュリティ)と
[シェルの入力制限](sdk/typescript/README.ja.md#セキュリティ)をご確認ください。
