# boxpilot

`systemd` や `Docker` が使えない制限付きLinuxサンドボックス（Altare 等）から、通常の軽量VPSまで幅広く動く、Rust製の超軽量・単一バイナリの非特権プロセスマネージャ＆内蔵リバースプロキシです。

## 特徴
- **単一バイナリ（静的リンク `musl`）**: 依存ライブラリゼロ、置くだけで動作（`v0.3.0`: 約 `3.3 MB`・TLSスタック内蔵）。
- **非特権・非PID 1対応**: `systemd` や `cgroups` の操作権限がない `proot` 擬似root環境でも常駐・自動再起動・子孫プロセス清掃を実現。
- **超低メモリ**: デーモン＋リバースプロキシ常駐メモリは Altare 実機計測で約 `2.6 MiB`。
- **単一ポート内蔵リバースプロキシ**: HTTP/1.1・SSEストリーミング・WebSocket Upgrade・静的ファイルストリーミング（`.wasm` 等のMIME自動判定＋パストラバーサル防止）を1ポートに集約。
- **追加ポートゼロでHTTPS公開**: `boxpilot tunnel start` で、素のコンテナ（`curl` / `ca-certificates` 無し）からでも自動でCAバンドル＆`cloudflared`を取得し、公開HTTPS URL（`trycloudflare.com` または独自ドメイン `--token`）を発行。
- **`systemctl` 互換シム**: 既存スクリプトやAIエージェントが叩く `systemctl start/stop/restart/status/is-active/daemon-reload` を安全に肩代わり。

## 使い方

```bash
# 環境診断（OS / cgroup上限 / proot・Landlock等の機能 / 待ち受けポート）
boxpilot doctor
boxpilot doctor --json

# サービスを登録して常駐起動（SSH切断後も継続、クラッシュ時は自動再起動）
boxpilot run my-ai --health-port 19001 --wait-ready -- ./start-ai.sh

# 内蔵リバースプロキシで複数アプリ・ゲームを1ポートに集約
boxpilot proxy route /game --static-dir ./dist-game
boxpilot proxy route /ai --upstream 127.0.0.1:19001
boxpilot proxy status

# 追加ポート不要で公開HTTPSトンネルを起動（Quick Tunnel / 独自ドメイン）
boxpilot tunnel start
# または: boxpilot tunnel start --token <CLOUDFLARE_TUNNEL_TOKEN>
boxpilot tunnel status
boxpilot tunnel stop

# curl/wget/ca-certs が無い環境でも使える内蔵HTTPSダウンロード
boxpilot fetch https://example.com -o index.html

# 状態確認・ログ確認・停止・削除
boxpilot status
boxpilot logs my-ai -n 50
boxpilot stop my-ai
boxpilot rm my-ai

# 自動起動・互換シム
boxpilot autostart --enable
boxpilot install-shims
```

## ロードマップ

- **Phase 1（完了）**: 環境診断 (`boxpilot doctor`) & Altare実機テスト基盤
- **Phase 2（完了）**: 非特権プロセスマネージャ（`up` / `down` / `run` / `status` / `logs` / `autostart`、自動再起動、プロセスグループ清掃、`systemctl` 互換シム）
- **Phase 3（完了）**: 単一ポート内蔵リバースプロキシ（HTTP / SSE / WebSocket / 静的ストリーミング）＋追加ポートゼロ HTTPS トンネル連携＋内蔵HTTPSダウンローダ (`fetch`)
- **Phase 4（次）**: TUIダッシュボード（cgroup実メモリ・CPU監視＋サービス操作＋リアルタイムログ閲覧）
