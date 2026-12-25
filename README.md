# hakokeel

[![ci](https://github.com/Negi000/hakokeel/actions/workflows/ci.yml/badge.svg)](https://github.com/Negi000/hakokeel/actions/workflows/ci.yml)
[![release](https://img.shields.io/github/v/release/Negi000/hakokeel)](https://github.com/Negi000/hakokeel/releases)
[![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

[English](README.en.md) | 日本語

**Docker も systemd も不要。3.7 MB の単一 Rust バイナリで、常駐管理・HTTPS 公開・軽量 Supabase 互換コアを動かす。**

Altare / Pterodactyl 系パネル / `proot` コンテナなどの制限付き Linux サンドボックスから、通常の軽量 VPS まで動作する、**開発初期段階（`v0.6.3`）**の個人開発・小規模運用向けツールです。
名前の由来は **`hako`（箱）+ `keel`（竜骨）** — 小さな箱の底で揺れずに支える基盤をイメージしています（旧名 `boxpilot`）。

![hakokeel TUI demo](docs/demo.svg)

> 実戦記録：[Altare サンドボックスで Supabase Core と Hermes を常駐させる](docs/field-report-01-altare.md)
> （Docker・systemd 無しの proot 環境、2026-12-25〜観測中）

## 特徴
- **単一バイナリ（静的リンク `musl`）**: 依存ライブラリゼロ、置くだけで動作（`v0.6.3`: `x86_64` 約 `3.7 MB`・`panic = "unwind"` 維持によりタスク単位の panic でデーモン全体が落ちない構成）。
- **堅牢な非特権プロセスマネージャ**: `systemd` や `cgroups` 操作権限がない `proot -0` 環境でも動作。指数バックオフ再起動、`max_restarts` 上限による `failed` 状態遷移（無関係なリロードでの自動再起動を抑止）、稼働中 TCP ヘルスチェック（`health_port`）、親終了時の孫プロセスへの `SIGTERM` 猶予付き清掃、5 MiB ログローテーション、`systemctl` 互換シム、**プロセスツリー全体の PSS/RSS メモリ集計（`MEM(TREE)`）**を搭載。
- **Docker 無し Supabase 互換コア（縮小版）**: `hakokeel supabase up` で **PostgreSQL（＋`pgvector`）＋ PostgREST (`/rest/v1`) ＋ Supabase Auth (`/auth/v1`) ＋ Kong 互換 API ゲートウェイ** を起動。初回に CSPRNG でランダム `JWT_SECRET` / HS256 `anon`・`service_role` キーを生成し、内部ポートも空きポートを自動割当します。
- **単一ポート内蔵リバースプロキシ**: HTTP/1.1・SSE・WebSocket Upgrade・静的ファイル配信（`.wasm` 等 MIME 判定＋パストラバーサル／ドットファイル／シンボリックリンク脱出防止）を 1 ポートに集約。
- **追加ポートゼロで HTTPS 公開**: `hakokeel tunnel start` で、素のコンテナ（`curl` / `ca-certificates` 無し）からでも自動で CA バンドル＆SHA-256 検証済み `cloudflared` を取得し、公開 HTTPS URL（`trycloudflare.com` または独自ドメイン `--token`）を発行。
- **リアルタイム TUI ダッシュボード＆自己アップデート**: `hakokeel top`（`ui` / `dash`）で cgroup v2 実使用（`working`）メモリ・回収可能キャッシュ内訳・CPU 上限・OOM・スロットル回数、サービス状態、プロキシ／トンネル情報、ライブカラーログを監視・操作。新バージョン検知バッジと `U` キー／`hakokeel update` で SHA-256 検証付きの原子的な自己アップデートに対応（非 TTY 向け `--once` 出力あり）。

## Supabase 互換範囲（重要）

公式のフル Supabase とはスコープが異なります。期待値のズレを防ぐため、現状の対応・非対応を明記します。

| 機能 | 対応状況 | 備考 |
| :--- | :---: | :--- |
| PostgreSQL 16 (+ `pgvector`) | ✅ | 自動インストールは Debian/Ubuntu (`apt-get`) のみ。Alpine / Fedora / Rocky は手動インストール済みのバイナリを自動検出 |
| PostgREST (`/rest/v1`) | ✅ | 静的バイナリを SHA-256 検証付きで自動取得 |
| Supabase Auth / GoTrue (`/auth/v1`) | ✅ | バイナリとマイグレーションを自動取得。autoconfirm / 匿名サインインは既定 OFF |
| HS256 JWT (`anon` / `service_role`) | ✅ | 静的 JWT 2 本を発行（Kong 互換 `apikey` 検証＋`Authorization` 注入） |
| 新形式 API キー (`sb_publishable_*` 等) | ❌ | 未対応 |
| Storage | ❌ | 未対応 |
| Realtime | ❌ | 未対応 |
| Edge Functions | ❌ | 未対応 |
| Studio（管理 UI） | ❌ | 未対応（CLI の `hakokeel supabase sql` を使用） |

## 競合ツールとの比較

| ツール | systemd 不要 | Docker 不要 | リバプロ / トンネル内蔵 | Supabase 互換コア | 主な用途 |
| :--- | :---: | :---: | :---: | :---: | :--- |
| **hakokeel** | ✅ | ✅ | ✅ | ✅（縮小版） | 制限付きサンドボックス・小規模 VPS でのオールインワン常駐 |
| `systemd` | ❌ | ✅ | ❌ | ❌ | 通常の Linux サーバー標準管理 |
| `supervisord` / `pm2` | ✅ | ✅ | ❌ | ❌ | 単体プロセスの常駐・再起動管理 |
| Docker Compose + 公式 Supabase | — | ❌ | △ | ✅（フル） | 本番運用・フル機能 Supabase が必要な構成 |
| PocketBase | ✅ | ✅ | ❌（TLS内蔵） | ❌（SQLite独自API） | 単一バイナリの超軽量 BaaS |

## 向いていないケース
- Storage・Realtime・Edge Functions・Studio を含む**フル機能の本番 Supabase** が必要な場合（公式セルフホストまたはマネージド版を推奨）。
- 大規模・高可用性クラスタや複数ノード構成（Docker / Kubernetes を推奨）。
- Windows / macOS（Linux `x86_64` / `aarch64` の `musl` 静的バイナリのみ対応）。
- 成熟した長期運用実績が必須のミッションクリティカル用途（現在 `v0.6.3` の初期リリースです）。

## インストール

```bash
# バイナリを SHA-256 検証付きでインストール（x86_64 / aarch64 Linux musl）
curl -fsSL https://raw.githubusercontent.com/Negi000/hakokeel/main/install.sh | sh
```

ソースからビルドする場合:

```bash
cargo build --release --target x86_64-unknown-linux-musl
```

## 使い方

```bash
# 環境診断（OS / cgroup上限 / proot・Landlock等の機能 / 待ち受けポート）
hakokeel doctor
hakokeel doctor --json

# Docker無しで Supabase 互換コアを起動（Debian/Ubuntu は PostgreSQL を自動導入）
# Alpine: apk add postgresql postgresql-client / Fedora・Rocky: dnf install postgresql-server postgresql
hakokeel supabase up
# 開発・デモ用にメール自動確認を有効化する場合:
# HAKOKEEL_AUTOCONFIRM=1 hakokeel supabase up
hakokeel supabase status
hakokeel supabase keys --env
hakokeel supabase sql "CREATE TABLE public.scores (id serial PRIMARY KEY, player text, score int);"
hakokeel supabase down           # データとキーは保持（完全削除は --purge）

# リアルタイム TUI ダッシュボード（SSH接続時は ssh -t で起動）
hakokeel top        # 別名: hakokeel ui / hakokeel dash
hakokeel top --once # 非TTY向け1回出力スナップショット

# サービスを登録して常駐起動（既定: max_restarts=10, 稼働中ヘルスチェック間隔=10s）
hakokeel run my-ai --health-port 19001 --max-restarts 10 --health-check-interval-secs 10 --wait-ready -- ./start-ai.sh

# 内蔵リバースプロキシ（既定待受: 127.0.0.1:18080、外部公開は --listen 0.0.0.0:18080）
hakokeel proxy route /game --static-dir ./dist-game
hakokeel proxy route /ai --upstream 127.0.0.1:19001
hakokeel proxy status

# 追加ポート不要で公開HTTPSトンネルを起動（Quick Tunnel / 独自ドメイン）
hakokeel tunnel start
# または: hakokeel tunnel start --token <CLOUDFLARE_TUNNEL_TOKEN>
hakokeel tunnel status
hakokeel tunnel stop

# curl/wget/ca-certs が無い環境でも使える内蔵HTTP/HTTPSクライアント
hakokeel fetch https://example.com -o index.html

# 状態確認・ログ確認・停止・削除
hakokeel status
hakokeel logs my-ai -n 50
hakokeel stop my-ai
hakokeel rm my-ai

# 自動起動・互換シム
hakokeel autostart --enable
hakokeel install-shims

# 更新確認・自己アップデート（SHA-256検証付き・既定では稼働中サービスを止めない）
hakokeel update --check
hakokeel update                # バイナリのみ原子的に置換
hakokeel update --restart      # 置換後にデーモンも再起動
# 自動更新チェックを無効化する環境変数: HAKOKEEL_NO_UPDATE_CHECK=1
```

### TUI キー操作（`hakokeel top`）
- `↑` / `↓` (`j` / `k`): サービス選択
- `s`: 起動 / `x`: 停止 / `r`: 再起動 / `u`: デーモン起動・設定リロード
- `U`: 最新リリースへ自己アップデート（SHA-256 検証付き・バックグラウンド実行・稼働中サービスは止めない）
- `p`: リバースプロキシ ON/OFF 切替
- `t`: Cloudflare Quick Tunnel 開始/停止（バックグラウンド実行）
- `PgUp` / `PgDn` (`g` / `G`): ログスクロール（`G` で最新行へ追従復帰）
- `q` / `Esc` / `Ctrl+C`: 終了

## セキュリティ

詳細は [SECURITY.md](SECURITY.md) を参照してください。

- **安全な既定待受**: リバースプロキシは既定で `127.0.0.1:18080` にバインド（`0.0.0.0` 公開は明示指定）。
- **プロキシ防御**: hop-by-hop ヘッダー除去、WebSocket 以外の Upgrade 拒否、ヘッダー読込 10s / 64 KiB / 100 本上限、同時接続上限 1024、上流タイムアウト、定数時間 API キー比較、WebSocket 以外での `?apikey=` 拒否、ループバック以外からの XFF 非信頼、ドットファイル・シンボリックリンク脱出防止、CRLF を含むリダイレクトヘッダー拒否。
- **IPC・ファイル権限**: `~/.hakokeel` を `0700`、設定・秘密情報・ログ・IPC ソケットを `0600`（`umask 0o177` 下で bind）、IPC 1 MiB / 10s 制限、`SO_PEERCRED` UID 検証（`proot -0` 実 UID 対応）。
- **サプライチェーン・秘密情報**: PostgREST / Supabase Auth / `cloudflared` の版固定＋SHA-256 検証、`TUNNEL_TOKEN` の環境変数渡し、CSPRNG＋リジェクションサンプリングによる秘密値生成。
- **Supabase 安全な既定値**: メール自動確認・匿名サインイン既定 OFF（`HAKOKEEL_AUTOCONFIRM=1` で有効化）、新規テーブルへの `anon` 自動権限付与廃止。

## ロードマップ

- **Phase 1–5（完了）**: 環境診断 (`doctor`)・非特権スーパーバイザ・リバプロ＆トンネル・TUI ダッシュボード・Docker 無し Supabase 互換コア
- **Phase 6 / v0.6.0（完了）**: セキュリティハードニング・OSS 公開基盤整備（CI / Release / ライセンス / 日英ドキュメント）
- **v0.6.1–v0.6.2（完了）**: デーモン生存性強化（`panic = "unwind"`・本番 `unwrap` ゼロ・指数バックオフ・稼働中 TCP ヘルスチェック・孫プロセス `SIGTERM` 清掃）・`hakokeel` へ改名
- **v0.6.3（現在）**: 実戦記録 #1 反映（プロセスツリー PSS/RSS メモリ集計・cgroup v2 working-set / cache 分離表示・更新検知＆SHA-256 自己アップデート `hakokeel update` / TUI `U`・原子的 `install.sh`）

## ライセンス

Dual-licensed under [MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE).
