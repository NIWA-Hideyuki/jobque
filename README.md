# jobque (Rust port)

English README: [README.en.md](README.en.md)

jobque ジョブキューシステムの Rust 実装。設計と仕様は `docs/実装仕様.md` を参照。`jobque-core` ライブラリ + 3 バイナリで構成する。

## 用語: DSN（Data Source Name）

DSN（Data Source Name）は「データの置き場所」を表す論理パスで、データベースの接続文字列ではない。`inputs` / `outputs` の `dsn`、ジョブの `output` / `error` に書く。`--allowed-root` からの論理パスで、`/data/x` は `<allowed-root>/data/x` に解決され、コンテナ内でも同じ `/data/x` にマウントされる。`.jobque` は内部予約、`..` でのルート外脱出は拒否。データは DSN で渡すのが基本（`run` は通常の docker オプションを受け付けるが、ホスト bind mount・`--privileged`・`--network host` などは検証で拒否。`steps[].volumes` は名前付きボリューム専用）。`--allowed-root` には絶対パス（または `~` 展開済み）を渡してください。相対パスだと実行時解決がずれ、dsn を使うジョブは実行時に A で失敗します（R では残りません）。

## ビルド

```sh
cd jobque
cargo build --release
cargo test
make build-musl   # 静的バイナリ。musl-tools (musl-gcc) と rustup target が必要
make install      # ~/.local/bin, systemd --user unit, 実行ディレクトリ, DB 初期化
```

依存: Rust 1.85+ / C コンパイラ（rusqlite の bundled SQLite をビルド）/ Docker（本番実行時）。
Docker が無い環境での開発・テストは `JOBQUE_RUNNER=local` で相同ホスト実行に切り替えられる。

## 構成

| 成果物 | 役割 |
| --- | --- |
| `jobque_core` (src/lib.rs) | 共有契約・DB・YAML・スケジュール・スケジューラ・実行・カタログ・UDS・HTTP API・通知・メトリクス |
| `jqinit` | DB スキーマと 4 既定クラスの初期化 |
| `jobqd` | ポーリング／WRR ディスパッチ／ワーカ／定期発効／UDS・HTTP サーバ／通知／メトリクス |
| `jobqtop` | crossterm 製 htop 風 TUI（クラス別表示、選択、F キー操作、定義管理、詳細ログ）＋旧 `jobqctl` の全操作。サブコマンド付きなら CLI として、省略時は TUI として起動 |

主要モジュール: `model.rs`（全共有型・状態コード）、`db.rs`（SQLite/トランザクション・監査）、
`yaml.rs`（スキーマ検証・`spec.extends` ディープマージ）、`schedule.rs`（周期系列・DST 規則）、
`sched.rs`（WRR・エージング・リソース filling・dequeue・explain）、
`exec.rs`（Docker/local 実行・lease・timeout・retry・scratch・復帰）、
`catalog.rs`（定義カタログ同期・定期サブミット）、`uds.rs`（`SO_PEERCRED` 認証）、
`http.rs`（HTTP API・トークン認証）、`notify.rs`（webhook / メール通知）。

### データモデルからの差分

`jobs` に 6 列を追加した（`steps` JSON / 環境変数に埋め込まれていた情報を明示化）:
`output_path`, `error_path`, `join_mode`, `service`, `resume_step`, `deps`。定期リトライの発効時刻は `execution_time` を
`T` 状態のバックオフ締切として再利用する（スキーマ変更を増やさないため）。

## 0.14 の追加機能

- HTTP API（`--http-listen` + `--api-token-file`）と Python SDK（`sdk/python`）。
  トークンは `view` / `submit` / `admin` のロールを持つ。
- 終端通知: Slack 互換 webhook / `sendmail` メール。`--notify-on success,failure`。
- `dependsOn`（定義の最新実行が成功するまで待つ）と `after`（ジョブ ID 指定）。
- DSN テンプレート: `{index}` `{date}` `{datetime}` `{attempt}` `{job_id}` `{seq}`
  `{name}` `{owner}`。`output` / `error` / `inputs` / `outputs` で使える。
- ステップ単位のチェックポイント再開。一時エラーの再試行は失敗ステップから実行し、
  scratch を保持する。
- 静的 musl tarball（`make dist`）と Docker イメージ（`Dockerfile` / `make docker-build`）。
- per-owner クォータ: `--max-running-per-owner`（実行中）と
  `--max-active-per-owner`（実行中＋待ち）。1 人の大量アレイが全体を埋めるのを防ぐ。
- secret ファイル注入: `steps[].secrets` で環境変数 → `--secrets-dir` 配下の
  ファイル名を指定。DB には参照だけを保存し、値は実行時に読む。
- 回帰: `tests/e2e_api.sh`（API、SDK、ロール、テンプレート、依存、再開、通知）。

## 使い方

```sh
# 初期化
target/debug/jqinit --db ~/.local/state/jobque/jobque.db

# 投入・照会（旧 jobqctl 相当のサブコマンド）
target/debug/jobqtop --db ... --allowed-root ~/srv/jobque submit job.yaml

# dry-run / バックアップ / 復元も同じサブコマンドで動く
target/debug/jobqtop --db ... dry-run job.yaml
target/debug/jobqtop --db ... backup
target/debug/jobqtop --db ... restore /path/to/backup.db

# 照会 / 説明 / 履歴
target/debug/jobqtop --db ... list
target/debug/jobqtop --db ... explain 1.jobque.local
target/debug/jobqtop --db ... history 1.jobque.local

# デーモン
target/debug/jobqd --db ... --socket ... --allowed-root ~/srv/jobque \
  --catalog-dir ~/.config/jobque/defs --poll-interval 1

`JOBQUE_RUNNER=local`（テスト用のホスト直接実行）は `--allow-local-runner` を同時に指定しないと起動を拒否します。
セキュリティポリシー: 既定の許可イメージは alpine / python:3.12-alpine のみ（`--allowed-image` / `--image-allowlist` で変更）。
実行時は `jobqtop image add|remove|list` でユーザーが許可イメージを追加・削除できます（jobqd 再起動不要。`--no-user-images` で無効化）。
`0.0.0.0` 公開は `--allow-public-ports` 指定時のみ。jobqd は root 起動を拒否します（`--allow-root` で明示許可）。

# TUI（サブコマンドを省略すると起動。c で旧 jobqctl の制御パネル）
target/debug/jobqtop --db ... --socket ... --allowed-root ~/srv/jobque
```

## 検証結果（実実行）

| 検証 | コマンド | 結果 |
| --- | --- | --- |
| 単体/結合テスト | `cargo test` | 64 (lib) + 2 (jobqtop) + 18 (integration) = 84 全通過 |
| 通常フロー | `bash tests/e2e.sh` | Q→R→A、stdout/stderr への DSN（allowed-root 配下の論理パス）書込み、監査 4 行、UDS PING、メトリクス、0600 バックアップを確認 |
| UDS 制御 | `bash tests/e2e_control.sh` | PRIO+2→7、PAUSE→S、RESUME→R、KILL→E を実 DB で確認 |
| Docker 実行 | `bash tests/e2e_docker.sh` | 実コンテナ（alpine:latest, `network: none`, `pullPolicy: never`）が完了し出力を確認。`run: -it`、`run: --entrypoint`、`run: -u`、`run: --rm` と `command` 省略（貼り付けた `docker run` 行）、任意の docker オプション（`--env`・`--hostname`・ホスト bind mount）、`steps[].volumes` の名前付きボリューム（別コンテナから読めること）も確認 |
| イメージ許可リスト | `bash tests/e2e_user_images.sh` | `image add` で dry-run が通り `remove` で再び拒否、実コンテナ実行（ubuntu:latest）が完了することを確認 |
| TUI | `python3 tests/tui_pty.py` | PTY 上でヘッダ・ job 行・F キーバーを描画、F4 フィルタ／F12 詳細のキー経路、exit code 0 を確認 |
| TUI 定義画面 | `python3 tests/tui_defs_pty.py` | F10 定義画面の a/e/d/Enter/s/p/v/r とナビゲーションを確認 |
| TUI attach | `python3 tests/tui_attach_pty.py` | F12→a の全画面 attach（端末ハンドオーバ、stdin 転送、jobqtop 復帰）を確認 |
| TUI 適合性 | `python3 tests/tui_conformance_pty.py` | F9 メニュー順、readonly ゲート、`-f` クイック投入を確認 |
| 制御パネル | `python3 tests/tui_control_pty.py` | `c` で制御パネルを開き、explain / queues / backup（サイドカ含む）を PTY で確認 |
| 文書適合性 | `bash tests/e2e_conformance.sh` | restore 安全性、`explain --dry-run`、検証ルール、永続エラーの非リトライ、v_job_timeline を確認 |
| セキュリティ | `bash tests/security_e2e.sh` | イメージ注入・symlink 脱出・UDS 停止・権限モード・local runner ゲートを確認 |
| サービス | `bash tests/e2e_service.sh` | 実コンテナの公開ポートへ HTTP 200、UDS KILL 後のクリーンアップを確認 |
| API/SDK/通知 | `bash tests/e2e_api.sh` | トークンロール、SDK の submit/wait、`{index}`/`{date}`、`dependsOn`、失敗ステップ再開、secret 注入（DB 非保存）、webhook の success/failure を確認 |

結合テストは実 SQLite ファイルに対して array 展開、WRR 重み（urgent=3 が 3 回連続）、
エージング上限、永続エラー即 A／一時エラー retry→A、アレイ fail-fast、定期サブミット発効、スキーマ拒否を検証する。

配備は `make install DESTDIR=/tmp/stage PREFIX=...` のステージングでも実 DB を触らずに動作し、
unit のパス置換と 0600 権限を確認済み。既存 DB に対しては `init_schema()` が
`output_path` / `error_path` / `join_mode` / `service` / `resume_step` / `deps` の 6 列を `ALTER TABLE` で追加する
（既存の jobs / queues / audit_log は保持、実 DB で動作確認済み）。

## 仕様との差分・未実装（率直な記載）

運用手順は `docs/jobque使用手引書.md`、実装の詳細は `docs/実装仕様.md`、
セキュリティ監査と対応は `docs/security_review.md` に記録済み。残る差分は以下のとおり。

- TUI は仕様 7-7 の「C + ncurses」ではなく crossterm で実装した（Rust 書き直しに伴う置換）。
  `c` は旧 jobqctl の操作を集約した制御パネルに割り当てた。F11 は Windows Terminal が
  全画面切替に使うため未割当。どうしても通したい場合は端末の `settings.json` の `actions` に
  `{ "keys": "f11", "command": null }`（旧形式は `keybindings` の
  `{ "id": null, "keys": "f11" }`）を追加して既定バインドを解除する。
  仕様側で未実装と決定済みの P9（drain 中投入拒否）と P11（Shift-F11）は存在しない。
- Web サービスジョブ（4.8）はスキーマ検証・ports 正規化・`docker -p` 受け渡し・lease 更新・
  F12 のエンドポイント表示と HTTP プローブを実装。`tests/e2e_service.sh` で公開ポートの
  HTTP 200 と UDS KILL 後のクリーンアップを確認し、130 秒以上の常駐（lease 更新）も確認済み。
  F12 のプローブ実表示は手動確認（PTY では F12 詳細のキー経路を確認）。
- リソース判定はノード容量の推定値（CPU≤64 / GPU≤16、メモリは追跡のみ）で、
  設定可能なワーカープールは持たない。
- WRR カーソルの `--persist-cursor` は cursor/credit/credit_cls を `meta` に保存する
。
- HTTP API は `--http-listen` を指定したときだけ有効。ループバック以外を待受けるには
  `--allow-public-api` が必要で、TLS はリバースプロキシで終端する。チームの別 UID 利用者は UDS ではなく API を使う。
- per-owner クォータとファイル secret 注入は実装済み。重み付きフェアシェア、
  Vault/SOPS の直接連携、Web UI、成果物リネージ、Postgres/リモートワーカー、
  executor プラグイン、OTel export は未実装（P1/P2）。
- コンテナ UID は既定でデーモン UID（非 root 必須）。別 UID へのマッピングは Linux の chown 制約上、デーモン権限での運用に依存する。

## ライセンス

Apache License 2.0。全文は `LICENSE` を参照。
