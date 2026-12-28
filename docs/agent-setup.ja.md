# AI エージェントに chibitempo のインストールを任せる

[English](agent-setup.md) · **日本語** · [ドキュメント](README.ja.md)

Linux に公式バイナリをインストールし、[systemd サービス](operations.ja.md#systemd)として起動します。サーバーはデータベースエンジンを内蔵しています。ワーカーは別途起動してください。

## ホストの確認

x86_64 または ARM64 の Linux で、systemd と sudo が使えることを確認し、Bash で作業します。トークンはログ、コマンドの引数、チャットに出さないでください。
最初に既存のバイナリ、サービス、データディレクトリ、ポート 7777 の使用状況を調べます。導入済みなら、設定を変更する前に稼働状況を確認してください。既存の DB は上書きせず、旧版から切り替えるときは[アップグレード手順](operations.ja.md#データの保持とアップグレード)に従います。

## 配布ファイルの検証

[GitHub Releases の最新安定版](https://github.com/upamune/chibitempo/releases/latest)を使います。ホストに合ったアーカイブを専用の一時ディレクトリにダウンロードし、チェックサムを検証してから展開します。

```bash
set -euo pipefail
set +x
umask 077
work=$(mktemp -d)
cd "$work"
repo=https://github.com/upamune/chibitempo
url=$(curl -fsSL -o /dev/null -w '%{url_effective}' "$repo/releases/latest")
version=${url##*/}
[[ $version =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]
case "$(uname -m)" in
  x86_64) arch=x86_64 ;;
  aarch64|arm64) arch=arm64 ;;
  *) exit 1 ;;
esac
name="chibitempo-$version-$arch-linux-static"
for file in "$name.tar.gz" "$name.tar.gz.sha256"; do
  curl -fsSLO --retry 3 "$repo/releases/download/$version/$file"
done
sha256sum -c "$name.tar.gz.sha256"
tar -xzf "$name.tar.gz" "$name/chibitempo" "$name/deploy/systemd/chibitempo.service"
cd "$name"
./chibitempo --version
```

バイナリのバージョンがリリースと一致することを確認します。検証に失敗したら中止してください。GitHub CLI が使える場合は `gh attestation verify "$work/$name.tar.gz" --repo upamune/chibitempo` でビルド証明も確認します。

## サービスの起動

新規インストールの場合は同じシェルで続けます。既存のトークンは表示せず、そのまま使います。systemd が `LoadCredential` でトークンを渡し、サーバーが `/var/lib/chibitempo` に DB を作ります。

```bash
sudo install -m 0755 chibitempo /usr/local/bin/chibitempo
sudo install -d -m 0700 /etc/chibitempo
if ! sudo test -e /etc/chibitempo/auth-token; then
  openssl rand -hex 32 > "$work/token"
  sudo install -o root -g root -m 0600 "$work/token" /etc/chibitempo/auth-token
  rm "$work/token"
fi
sudo install -m 0644 deploy/systemd/chibitempo.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now chibitempo
```

## 動作確認

```bash
systemctl is-active chibitempo
sudo ss -ltnp 'sport = :7777'
base=http://127.0.0.1:7777
curl -fsS --retry 5 --retry-connrefused -o /dev/null -w 'readyz %{http_code}\n' "$base/readyz"
curl -sS -o /dev/null -w 'anonymous %{http_code}\n' "$base/v1/stats"
printf 'Authorization: Bearer %s\n' "$(sudo cat /etc/chibitempo/auth-token)" |
  curl -fsS -H @- -o /dev/null -w 'authenticated %{http_code}\n' "$base/v1/stats"
```

chibitempo の待ち受けが `127.0.0.1:7777` のみで、順に **200、401、200** が返ることを確認してください。バージョン、待ち受け先、各ステータスコード、[ダッシュボードの URL](http://127.0.0.1:7777/) を報告します。失敗した場合は認証情報を伏せて、どの確認に失敗したかを伝えてください。

CLI の使い方は `chibitempo guide` で確認できます。クライアントの認証は [CLI と MCP](cli.ja.md)、ジョブの操作は[エージェント用スキル](../skills/chibitempo/SKILL.md)を参照してください。
