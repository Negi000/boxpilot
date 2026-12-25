# boxpilot

`systemd` や `Docker` が使えない制限付きLinuxサンドボックス（Altare 等）から、通常の軽量VPSまで幅広く動く、Rust製の超軽量・単一バイナリの非特権プロセスマネージャ＆内蔵リバースプロキシです。

## 特徴（目指す構成）
- **単一バイナリ（静的リンク `musl`）**: 依存ライブラリゼロ、置くだけで動作。
- **非特権・非PID 1対応**: `systemd` や `cgroups` の操作権限がない環境でも動作。
- **cgroup実クォータ可視化**: コンテナ環境でホスト全体ではなく実際に割り当てられたメモリ・CPU上限を把握。
- **単一公開ポートの節約**: 内蔵リバースプロキシ（HTTP / WebSocket対応）で複数のWebアプリやブラウザゲームを1ポートで公開。

## 使い方

```bash
# 現在の環境（OS / cgroup上限 / サンドボックス機能 / 待ち受けポート）を診断
boxpilot doctor

# JSON形式で出力
boxpilot doctor --json
```

## ロードマップ

- **Phase 1（現在）**: 環境診断 (`boxpilot doctor`) & Altare実機テスト基盤
- **Phase 2**: 非特権プロセスマネージャ（`up` / `down` / `status` / `logs`、自動再起動、`PR_SET_CHILD_SUBREAPER` 子孫プロセス管理、ヘルスチェック待機、`systemctl` 互換シム）
- **Phase 3**: ポート節約・内蔵リバースプロキシ（単一公開ポートでのHTTP/WebSocketパス振り分け — ブラウザゲーム＆自律型AI Web UI対応）
- **Phase 4**: TUIダッシュボード（cgroup実メモリ・CPU監視＋ログ閲覧）
