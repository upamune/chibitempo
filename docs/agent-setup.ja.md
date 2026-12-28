# エージェント向けセットアップ (コピペ用)

[English](agent-setup.md) · **日本語** · [ドキュメント](README.ja.md)

Linux のホストに、Docker Compose([deploy/docker/compose.yaml](../deploy/docker/compose.yaml))で chibitempo を立てる手順を、
AI エージェントにそのまま渡せる形にしたものです。Docker での運用の詳細は [運用ガイドの Docker の節](operations.ja.md#docker) にあります。

下をエージェントに貼ると、Docker Compose で立ててくれる。

```text
Linux のホストで、Docker Compose を使って chibitempo を立ててください。タグが見つからないときと、トークンファイルを UID 65532 に chown できないときだけ止まって報告します。それ以外は聞き返さず進め、最後に結果だけ報告してください。

目的
- 127.0.0.1:7777 で待ち受ける
- API の認証トークンが設定されている
- /readyz が成功し、Bearer トークン付きの GET /v1/stats が 200 になる

守ること
- 既存のデータボリュームは削除しない。bsqlite 版はスキーマ 1002 専用で、自動移行はできない。旧版から切り替える場合は旧サーバーの停止後に新しい Compose プロジェクトとボリュームを使う
- ポートはループバックだけ。deploy/docker/compose.yaml の ports を 0.0.0.0 にしたり、追加の -p で外に出したりしない
- CHIBITEMPO_INSECURE_NO_AUTH は使わない。ユーザーが明示したときだけ
- トークンを表示しない。echo、cat の単独実行、ログ、チャット、set -x に出さない。curl ではコマンド置換の中だけで使う
- イメージタグを発明しない。:edge は存在しない。docs/operations.ja.md と compose.yaml に出てくる 202609261014-164feea は形式の見本であり、pull するタグではない
- auth-token と .env はコミットしない

リポジトリ
- https://github.com/upamune/chibitempo を clone するか、既存のチェックアウトのルートで作業する

イメージ (CHIBITEMPO_IMAGE は必須。未設定だと compose は起動しない)
公開タグは次だけです。
- main の各公開: YYYYMMDDHHmm-<7文字の commit SHA> (Asia/Tokyo)。例: 202609261014-164feea
- リリース (git の v* タグ): semver (1.2.3)、major.minor (1.2)、latest
既定は、実在する時刻タグのうちいちばん新しいもの。latest や semver は、ユーザーがリリースを指定したときだけ使ってください。

タグの決め方 (上から試し、実在するものだけ使う):
1. GHCR の package versions。所有者はユーザー upamune です。404 なら /orgs/upamune/... も試してください。
   gh api --paginate /users/upamune/packages/container/chibitempo/versions --jq '.[] | .metadata.container.tags[]'
   出力のうち ^[0-9]{12}-[0-9a-f]{7}$ に合う行を辞書順で最後 (時刻が新しい) を選ぶ
2. 空、404、403 のときは、main への push で成功した最新の Docker workflow のログから取る。pull request はイメージを公開しません。
   gh run list --repo upamune/chibitempo --workflow docker.yml --branch main --event push --status success --limit 1 --json databaseId --jq '.[0].databaseId'
   gh run view <id> --repo upamune/chibitempo --log | grep -oE 'image tag [0-9]{12}-[0-9a-f]{7}'
3. どちらも無ければ止まる。edge、latest の推測、時刻の捏造、commit SHA からのタグ作成で埋めない。公開がまだ無いか、権限が無いと報告する

プライベートな GHCR
- 公開パッケージを pull できるならログインは不要
- pull が unauthorized / denied / insufficient_scope のとき、または package API が 404 か 403 で private の可能性があるときだけログインする
  user=$(gh api user --jq .login)
  gh auth token | docker login ghcr.io -u "$user" --password-stdin
  gh api user が失敗するときは、GitHub のログイン名を USER にして次でもよい
  echo "$GH_TOKEN" | docker login ghcr.io -u USER --password-stdin
  トークンの値は表示しない。ログインできたら 1 からタグを取り直す

起動 (deploy/docker/compose.yaml。secret の ./auth-token は compose ファイルからの相対なので、このディレクトリで実行する)
  cd deploy/docker
  test -f auth-token || (umask 077; openssl rand -hex 32 > auth-token)
  既存の auth-token は上書きしない
  if [ "$(id -u)" -eq 0 ]; then chown 65532:65532 auth-token; else sudo chown 65532:65532 auth-token; fi
  モードは作成時の umask 077 (600) のまま。644 にしない。コンテナの UID 65532 が読む
  sudo が非対話で使えず chown できないときは、権限を緩めることも認証を外すこともせず、止まって報告する
  export CHIBITEMPO_IMAGE="ghcr.io/upamune/chibitempo:<上で選んだタグ>"
  if [ ! -e .env ]; then printf 'CHIBITEMPO_IMAGE=%s\n' "$CHIBITEMPO_IMAGE" > .env; fi
  既存の .env がある場合は他の設定を保ち、CHIBITEMPO_IMAGE だけを更新する
  この .env はリポジトリの deploy/docker/.env。コミットしない
  docker compose up -d
  pull が認証エラーなら、上のログインのあとで同じ up を再実行する

確認
  /readyz は認証不要。トークン付きの確認は /v1/stats。set -x は使わない
  for _ in $(seq 1 30); do curl -fsS -o /dev/null http://127.0.0.1:7777/readyz && break; sleep 1; done
  curl -fsS -o /dev/null -w 'readyz %{http_code}\n' http://127.0.0.1:7777/readyz
  if [ "$(id -u)" -eq 0 ]; then reader=(cat); else reader=(sudo cat); fi
  curl -sS -o /tmp/chibitempo-stats.json -w 'stats %{http_code}\n' \
    -H "Authorization: Bearer $(${reader[@]} auth-token)" http://127.0.0.1:7777/v1/stats
  docker compose port chibitempo 7777
  表示は 127.0.0.1:7777 であること。0.0.0.0 なら ports を戻して上げ直す
成功: readyz が 200、トークン付き stats が 200、待受が 127.0.0.1:7777。stats の JSON は報告してよい。トークンは書かない。

報告
- 使ったイメージ (ghcr.io/upamune/chibitempo:<tag>)
- readyz と /v1/stats の HTTP ステータス
- 待受アドレス
- Web UI は http://127.0.0.1:7777/ 、API ドキュメントは http://127.0.0.1:7777/docs

このあと (操作手順の全文はここに書かない)
- chibitempo guide が概念、コマンド、落とし穴。chibitempo mcp が MCP (読むだけなら --read-only)
- イメージにシェルは無い。コンテナの中なら docker compose exec -T chibitempo /usr/local/bin/chibitempo guide
- 接続は CHIBITEMPO_URL=http://127.0.0.1:7777 と、クライアントのユーザーだけが読める CHIBITEMPO_AUTH_TOKEN_FILE (0600)。トークンは表示しない
- 詳細は docs/cli.ja.md(CLI と MCP)と skills/chibitempo/SKILL.md
```
