# boxpilot

[![ci](https://github.com/Negi000/boxpilot/actions/workflows/ci.yml/badge.svg)](https://github.com/Negi000/boxpilot/actions/workflows/ci.yml)
[![release](https://img.shields.io/github/v/release/Negi000/boxpilot)](https://github.com/Negi000/boxpilot/releases)
[![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

[English](README.en.md) | 日本語

**Docker も systemd も不要。3.3 MB の単一 Rust バイナリで、常駐管理・HTTPS 公開・超軽量 Supabase コアを動かす。**

Altare / Pterodactyl 系パネル / `proot` コンテナなどの制限付き Linux サンドボックスから、通常の軽量 VPS まで幅広く動作する、非特権プロセスマネージャ＆内蔵リバースプロキシ＆TUI ダッシュボード＆**Docker 無し Supabase スターター**です。

![boxpilot TUI demo](docs/demo.svg)

## 特徴
- **単一バイナリ（静的リンク `musl`）**: 依存ライブラリゼロ、置くだけで動作（`v0.6.0`: 約 `3.3 MB`・TLSスタック＆TUI＆`.tar.xz`展開器内蔵）。
- **Docker無しで動く本番対応 Supabase コア**: `boxpilot supabase up` 1発で **PostgreSQL（＋`pgvector`）＋ PostgREST (`/rest/v1`) ＋ Supabase Auth (`/auth/v1`) ＋ Kong互換APIゲートウェイ（CORS & `apikey` 検証 & `Authorization` 自動注入）** を起動。初回に安全なランダム `JWT_SECRET` / `ANON_KEY` / `SERVICE_ROLE_KEY` を自動発行するため、`@supabase/supabase-js` がそのまま接続できます。
- **非特権・非PID 1対応**: `systemd` や `cgroups` の操作権限がない `proot` 擬似root環境でも常駐・自動再起動・子孫プロセス清掃を実現。
- **単一ポート内蔵リバースプロキシ**: HTTP/1.1・SSEストリーミング・WebSocket Upgrade・静的ファイルストリーミング（`.wasm` 等のMIME自動判定＋パストラバーサル／シンボリックリンク脱出防止）を1ポートに集約。
- **追加ポートゼロでHTTPS公開**: `boxpilot tunnel start` で、素のコンテナ（`curl` / `ca-certificates` 無し）からでも自動でCAバンドル＆`cloudflared`（SHA-256検証済み）を取得し、公開HTTPS URL（`trycloudflare.com` または独自ドメイン `--token`）を発行。
- **リアルタイム TUI ダッシュボード**: `boxpilot top`（`ui` / `dash`）で cgroup v2 実メモリ・CPU上限・OOM kill・スロットル回数、サービス状態、プロキシ／トンネル情報、ライブカラーログを1画面で監視・操作（非TTYやAIエージェント向けの `--once` スナップショットにも対応）。
- **`systemctl` 互換シム**: 既存スクリプトやAIエージェントが叩く `systemctl start/stop/restart/status/is-active/daemon-reload` を安全に肩代わり。

## インストール

```bash
# バイナリを検証付きでインストール（x86_64 / aarch64 Linux musl）
curl -fsSL https://raw.githubusercontent.com/Negi000/boxpilot/main/install.sh | sh
```

ソースからビルドする場合:

```bash
cargo build --release --target x86_64-unknown-linux-musl
```

## 使い方

```bash
# 環境診断（OS / cgroup上限 / proot・Landlock等の機能 / 待ち受けポート）
boxpilot doctor
boxpilot doctor --json

# Docker無しで Supabase コア（PostgreSQL + pgvector + PostgREST + Auth）を起動
boxpilot supabase up
# 開発・デモ用にメール自動確認を有効化する場合:
# BOXPILOT_AUTOCONFIRM=1 boxpilot supabase up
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
# 既定の待受は 127.0.0.1:18080（外部公開したい場合は --listen 0.0.0.0:18080）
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

## セキュリティ

`v0.6.0` で以下のハードニングを実施しています。詳細は [SECURITY.md](SECURITY.md) を参照してください。

- **安全な既定待受**: リバースプロキシは既定で `127.0.0.1:18080` にバインド（`0.0.0.0` への公開は明示指定が必要）。
- **プロキシ防御**: hop-by-hop ヘッダー除去、WebSocket 以外の Upgrade 拒否、ヘッダー読込タイムアウト・サイズ上限・同時接続数上限・上流タイムアウト、定数時間 API キー比較、WebSocket 以外での `?apikey=` クエリ拒否、ループバック以外からの `X-Forwarded-For` 信頼禁止、静的ファイル配信のドットファイル・シンボリックリンク脱出防止。
- **IPC・ファイル権限**: `~/.boxpilot` を `0700`、設定・秘密情報・ログ・IPC ソケットを `0600`（`umask 0o177` 下で bind）、IPC リクエスト長上限（1 MiB）・タイムアウト・`SO_PEERCRED` UID 検証（`proot -0` 環境の実 UID にも互換対応）。
- **サプライチェーン検証**: PostgREST / Supabase Auth / `cloudflared` のバージョン固定と SHA-256 検証。
- **トンネル秘匿**: `--token` で渡した Cloudflare Tunnel トークンはコマンドライン引数ではなく `TUNNEL_TOKEN` 環境変数経由で渡し、`ps` からの露出を防止。
- **Supabase の安全な既定値**: メール自動確認・匿名サインインは既定で無効（開発時は `BOXPILOT_AUTOCONFIRM=1` で有効化）、新規テーブル等への `anon` 自動権限付与を廃止。

## ロードマップ

- **Phase 1（完了）**: 環境診断 (`boxpilot doctor`) & Altare実機テスト基盤
- **Phase 2（完了）**: 非特権プロセスマネージャ（`up` / `down` / `run` / `status` / `logs` / `autostart`、自動再起動、プロセスグループ清掃、`systemctl` 互換シム）
- **Phase 3（完了）**: 単一ポート内蔵リバースプロキシ（HTTP / SSE / WebSocket / 静的ストリーミング）＋追加ポートゼロ HTTPS トンネル連携＋内蔵HTTPSダウンローダ (`fetch`)
- **Phase 4（完了）**: リアルタイム TUI ダッシュボード（`boxpilot top` / `ui` / `--once`、cgroup v2 実メモリ・CPU・OOM/スロットル監視、ライブカラーログ、単一キー操作）
- **Phase 5（完了）**: Docker 無しの超軽量・本番対応 Supabase コア（`boxpilot supabase up / status / keys / sql / down`、PostgreSQL + `pgvector` + PostgREST + Auth + Kong 互換 API ゲートウェイ + HS256 JWT 自動発行）
- **Phase 6（完了）**: OSS公開対応・セキュリティハードニング（プロキシ／IPC／ファイル権限強化、SHA-256 検証、安全な Supabase 既定値、`TUNNEL_TOKEN` 環境変数化、`panic = "abort"` 軽量化、CI・ライセンス・文書整備）

## ライセンス

Dual-licensed under [MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE).
