# boxpilot

`systemd` や `Docker` が使えない制限付きLinuxサンドボックス（Altare 等）から、通常の軽量VPSまで幅広く動く、Rust製の超軽量・単一バイナリの非特権プロセスマネージャ＆内蔵リバースプロキシ＆TUIダッシュボード＆**Docker無しSupabaseスターター**です。

## 特徴
- **単一バイナリ（静的リンク `musl`）**: 依存ライブラリゼロ、置くだけで動作（`v0.5.0`: 約 `3.7 MB`・TLSスタック＆TUI＆`.tar.xz`展開器内蔵）。
- **Docker無しで動く本番対応 Supabase コア**: `boxpilot supabase up` 1発で **PostgreSQL（＋`pgvector`）＋ PostgREST (`/rest/v1`) ＋ Supabase Auth (`/auth/v1`) ＋ Kong互換APIゲートウェイ（CORS & `apikey` 検証 & `Authorization` 自動注入）** を起動。初回に安全なランダム `JWT_SECRET` / `ANON_KEY` / `SERVICE_ROLE_KEY` を自動発行するため、`@supabase/supabase-js` がそのまま接続できます。
- **非特権・非PID 1対応**: `systemd` や `cgroups` の操作権限がない `proot` 擬似root環境でも常駐・自動再起動・子孫プロセス清掃を実現。
- **単一ポート内蔵リバースプロキシ**: HTTP/1.1・SSEストリーミング・WebSocket Upgrade・静的ファイルストリーミング（`.wasm` 等のMIME自動判定＋パストラバーサル防止）を1ポートに集約。
- **追加ポートゼロでHTTPS公開**: `boxpilot tunnel start` で、素のコンテナ（`curl` / `ca-certificates` 無し）からでも自動でCAバンドル＆`cloudflared`を取得し、公開HTTPS URL（`trycloudflare.com` または独自ドメイン `--token`）を発行。
- **リアルタイム TUI ダッシュボード**: `boxpilot top`（`ui` / `dash`）で cgroup v2 実メモリ・CPU上限・OOM kill・スロットル回数、サービス状態、プロキシ／トンネル情報、ライブカラーログを1画面で監視・操作（非TTYやAIエージェント向けの `--once` スナップショットにも対応）。
- **`systemctl` 互換シム**: 既存スクリプトやAIエージェントが叩く `systemctl start/stop/restart/status/is-active/daemon-reload` を安全に肩代わり。

## 使い方

```bash
# 環境診断（OS / cgroup上限 / proot・Landlock等の機能 / 待ち受けポート）
boxpilot doctor
boxpilot doctor --json

# Docker無しで Supabase コア（PostgreSQL + pgvector + PostgREST + Auth）を起動
boxpilot supabase up
boxpilot supabase status
boxpilot supabase keys --env
boxpilot supabase sql "CREATE TABLE public.scores (id serial PRIMARY KEY, player text, score int);"
boxpilot supabase down           # データとキーは保持（完全削除は --purge）

# リアルタイム TUI ダッシュボード（SSH接続時は ssh -t で起動）
boxpilot top        # 別名: boxpilot ui / boxpilot dash
boxpilot top --once # 非TTY向け1回出力スナップショット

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

# curl/wget/ca-certs が無い環境でも使える内蔵HTTP/HTTPSクライアント
boxpilot fetch https://example.com -o index.html
boxpilot fetch -X POST -H "apikey: $ANON" -H "Content-Type: application/json" -d '{"email":"a@b.com","password":"password123"}' http://127.0.0.1:18080/auth/v1/signup

# 状態確認・ログ確認・停止・削除
boxpilot status
boxpilot logs my-ai -n 50
boxpilot stop my-ai
boxpilot rm my-ai

# 自動起動・互換シム
boxpilot autostart --enable
boxpilot install-shims
```

### TUI キー操作（`boxpilot top`）
- `↑` / `↓` (`j` / `k`): サービス選択
- `s`: 起動 / `x`: 停止 / `r`: 再起動 / `u`: デーモン起動・設定リロード
- `p`: リバースプロキシ ON/OFF 切替
- `t`: Cloudflare Quick Tunnel 開始/停止（バックグラウンド実行）
- `PgUp` / `PgDn` (`g` / `G`): ログスクロール（`G` で最新行へ追従復帰）
- `q` / `Esc` / `Ctrl+C`: 終了

## ロードマップ

- **Phase 1（完了）**: 環境診断 (`boxpilot doctor`) & Altare実機テスト基盤
- **Phase 2（完了）**: 非特権プロセスマネージャ（`up` / `down` / `run` / `status` / `logs` / `autostart`、自動再起動、プロセスグループ清掃、`systemctl` 互換シム）
- **Phase 3（完了）**: 単一ポート内蔵リバースプロキシ（HTTP / SSE / WebSocket / 静的ストリーミング）＋追加ポートゼロ HTTPS トンネル連携＋内蔵HTTPSダウンローダ (`fetch`)
- **Phase 4（完了）**: リアルタイム TUI ダッシュボード（`boxpilot top` / `ui` / `--once`、cgroup v2 実メモリ・CPU・OOM/スロットル監視、ライブカラーログ、単一キー操作）
- **Phase 5（完了）**: Docker 無しの超軽量・本番対応 Supabase コア（`boxpilot supabase up / status / keys / sql / down`、PostgreSQL + `pgvector` + PostgREST + Auth + Kong 互換 API ゲートウェイ + HS256 JWT 自動発行）
