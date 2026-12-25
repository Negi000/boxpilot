# boxpilot

`systemd` や `Docker` が使えない制限付きLinuxサンドボックス（Altare 等）から、通常の軽量VPSまで幅広く動く、Rust製の超軽量・単一バイナリの非特権プロセスマネージャ＆内蔵リバースプロキシです。

## 特徴
- **単一バイナリ（静的リンク `musl`）**: 依存ライブラリゼロ、置くだけで動作（`v0.2.0`: 約 `1.5 MB`）。
- **非特権・非PID 1対応**: `systemd` や `cgroups` の操作権限がない `proot` 擬似root環境でも常駐・自動再起動・子孫プロセス清掃を実現。
- **超低メモリ**: デーモン常駐メモリは Altare 実機計測で約 `1.5 MiB`。
- **cgroup実クォータ可視化**: コンテナ環境でホスト全体ではなく実際に割り当てられたメモリ・CPU上限を把握。
- **`systemctl` 互換シム**: 既存スクリプトやAIエージェントが叩く `systemctl start/stop/restart/status/is-active/daemon-reload` を安全に肩代わり（実 `systemd` 環境では誤上書きを拒否）。

## 使い方

```bash
# 環境診断（OS / cgroup上限 / proot・Landlock等の機能 / 待ち受けポート）
boxpilot doctor
boxpilot doctor --json

# サービスを登録して常駐起動（SSH切断後も継続、クラッシュ時は自動再起動）
boxpilot run my-worker -- /bin/sh -c 'echo hello; sleep 10'

# 状態確認・ログ確認・停止・削除
boxpilot status
boxpilot logs my-worker -n 50
boxpilot stop my-worker
boxpilot rm my-worker

# 再起動・全停止
boxpilot up
boxpilot down

# ログインシェル起動時の自動起動（~/.profile）
boxpilot autostart --enable
boxpilot autostart --status

# 非systemd環境での互換シンボリックリンク（/usr/local/bin/systemctl）
boxpilot install-shims
```

## ロードマップ

- **Phase 1（完了）**: 環境診断 (`boxpilot doctor`) & Altare実機テスト基盤
- **Phase 2（完了）**: 非特権プロセスマネージャ（`up` / `down` / `run` / `status` / `logs` / `autostart`、自動再起動、プロセスグループ清掃、`systemctl` 互換シム）
- **Phase 3（次）**: ポート節約・内蔵リバースプロキシ（単一公開ポートでのHTTP/WebSocketパス振り分け — ブラウザゲーム＆自律型AI Web UI対応）＋オプションのトンネル連携
- **Phase 4**: TUIダッシュボード（cgroup実メモリ・CPU監視＋ログ閲覧）
