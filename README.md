# jobque (Rust port)

English README: [README.en.md](README.en.md)

jobque は、1 台の Linux 上で Docker コンテナをバッチジョブ／常駐サービスとして実行するための、
小さくて壊れにくいジョブキューです。Rust 実装で、設計と仕様は `docs/実装仕様.md` を参照。
研究・開発チーム（1〜20 人程度）が共有サーバ 1 台で仕事を回すことを狙っています。
DAG エンジンや Kubernetes の置き換えではないが、`dependsOn` / `after` による
軽量な順序制御（オーケストレーション）は担う。外部制御プレーン、メッセージブローカー、
クラスタを必要としません。SQLite と 1 つのデーモンで完結し、導入・監視・復旧を
一人の運用者で回せることを重視しています。

## jobque の強み

### 1 台で完結する軽さ
`jqinit` / `jobqd` / `jobqtop` の 3 バイナリと SQLite だけで制御系が完結します。本番の
ジョブ実行には Docker を使いますが、外部 DB、Redis などのブローカー、コントローラ、
エージェントの常駐プロセスは不要です。`make install` で `~/.local/bin` と systemd user unit を
配置でき、共有サーバに直接入れて始められます。Docker が使えない開発環境でも、明示的に
有効化した local runner で同じ定義をテストできます。

### 落ちても壊れにくい
ジョブは 9 つの状態と lease で管理し、一時的な失敗は指数バックオフで再試行します。
デーモン再起動時は孤立コンテナの停止、stale lease の回収、中断ジョブの再開、サービスの
再投入を行います。実行中のジョブは 30 秒ごとに lease を更新するため、正常に動いている
ジョブが lease で打ち切られることはありません。実行時間を制限したいときは
`spec.maxRuntimeSeconds`（ジョブ全体）か `spec.timeoutSeconds`（ステップごと）を指定します
（どちらも既定は無期限）。バックアップは WAL チェックポイント後に取得し、SHA-256 サイドカ付きで
復元できます。監査ログは既定で 90 日・最大 100 万行保持します。

### 監査と安全側の設計
投入、ディスパッチ、再試行、完了、kill、通知などの操作を `audit_log` に残し、`history` で
追えます。F12 では状態遷移・ログ末尾・エンドポイントを確認できます。jobqd は既定で root
起動を拒否し、jobque が組み立てるコンテナ実行では非 root・`--cap-drop ALL`・
no-new-privileges を適用します。イメージ許可リスト、危険な docker オプションの
拒否リスト、DB／ソケット／トークンファイルの 0600／0700 権限も既定で有効です。secret は
ファイル参照だけを保存し、値は DB・`jobs.steps`・`audit_log` に残しません。

### TUI で「いま何が起きているか」が見える
`jobqtop` は htop 風の TUI で、クラス別の実行枠、待ち時間、優先度、状態遷移を一画面で
確認できます。F12 でログ末尾・エンドポイント・HTTP プローブを見たり、選択中のサービスへ
全画面 attach したりできます。`explain` は「なぜこのジョブがまだ待っているか」を表示し、
`--readonly` なら参照専用で安全に共有できます。同じ操作は CLI サブコマンドからも実行できます。

### CI とチーム運用につながる
HTTP API と Python SDK があるため、CI や外部システムから投入・照会・cancel・rerun を
自動化できます。Bearer トークンは `view` / `submit` / `admin` のロールに分かれ、jobque の
外側に別 UID の利用者を置けます。終端通知は Slack 互換 webhook とメールに対応し、
成功・失敗をジョブの外へ出せます。

### 依存辺で回す軽量オーケストレーション
`dependsOn` / `after` を宣言すると、親ジョブの成功を待って子を実行する順序制御を
YAML だけで書けます。オーケストレーションの範囲は「宣言した依存辺の評価」に限定し、
条件分岐や動的なグラフ生成は行いません。その代わり、待つ理由と失敗時の終局を
デーモンが一貫して扱います。

- 全辺が成功するまで子は `Q` に留まり、実行スロットを消費しない。待機理由は
  `jobqtop explain` と `jobqtop deps` で確認できる。
- 循環は猶予後に fail-all（全 `Q` を `A`/125）、`spec.dependencyTimeoutSeconds` は
  `A`/124、`spec.onDependencyFailure: fail` は失敗親・barrier 失敗を `A`/125 にする。
  削除された `after` 親も 125 で終局する。既定の `wait` は診断だけを残す。
- `spec.array.barrier: true` は配列の全要素成功を待つ。`service: true` の親は `R` で
  辺を満たす。TUI の `Q!`、`deps` の一覧、監査ログ、metrics、`dependency` / `stuck`
  通知で、どこで止まっているかを追える。
- `dependsOn` は最新ジョブ、`after` は固定 ID を見る。特定の実行にだけ後続を
  紐づける場合は `after` を使う。親の自動再実行はしない。

### 小チームで回すための機能
DSN テンプレート（`{index}` / `{date}` / `{attempt}` など）、失敗ステップからの再開、
`steps[].secrets` による secret 注入、per-owner の実行中・待ちクォータを備えています。
クラス重み付きの WRR と合わせて、クォータを設定すれば、1 人の大量アレイが共有サーバを
占有し続けるのを防げます。アプリケーション固有のチェックポイントは定義側で実装する前提です。

### 配布とライセンス
静的 musl バイナリ（`make dist`）と Docker イメージ（`make docker-build`）で配布できます。
Apache-2.0 ライセンスで、日本語・英語の README と実装仕様・運用手引書を同梱しています。

### 向いているチーム／向かない用途
向いているのは、1 台の Linux サーバで Docker ジョブを回す 1〜20 人程度の研究・開発チーム、
CI から投入しつつ TUI で運用を眺めたいチーム、監査ログとバックアップを重視するチームです。
向かないのは、複数ノードにまたがる大規模分散、複雑な分岐を持つ DAG の実行、Kubernetes の
置き換え、Windows／macOS ホストでの本番運用、ネットワークファイルシステム上の SQLite 運用です。

## ビルド

```sh
cd jobque
cargo build --release
cargo test
make build-musl   # 静的バイナリ。musl-tools (musl-gcc) と rustup target が必要
make install      # ~/.local/bin, systemd --user unit, 実行ディレクトリ, DB 初期化
```

依存: Rust 1.85+ / C コンパイラ（rusqlite の bundled SQLite をビルド）/ Docker（本番実行時）。
Docker が無い環境での開発・テストは `JOBQUE_RUNNER=local` で同一ホスト実行に切り替えられる。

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

## 用語: DSN（Data Source Name）

DSN（Data Source Name）は「データの置き場所」を表す論理パスで、データベースの接続文字列ではない。`inputs` / `outputs` の `dsn`、ジョブの `output` / `error` に書く。`--allowed-root` からの論理パスで、`/data/x` は `<allowed-root>/data/x` に解決され、コンテナ内でも同じ `/data/x` にマウントされる。`.jobque` は内部予約、`..` でのルート外脱出は拒否。データは DSN で渡すのが基本（`run` は通常の docker オプションを受け付けるが、ホスト bind mount・`--privileged`・`--network host` などは検証で拒否。`steps[].volumes` は名前付きボリューム専用）。`--allowed-root` には絶対パス（または `~` 展開済み）を渡してください。相対パスだと実行時解決がずれ、dsn を使うジョブは実行時に A で失敗します（R のまま残りません）。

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

## 0.16/0.17 の依存辺保護

- `after` は実在するジョブだけを指定できる。失敗・キャンセル済みの親は
  `--allow-dead-deps` がない限り拒否する。定義の `dependsOn` 循環、自己依存の初回、
  array の自己依存も投入時に拒否する。
- jobqd は `--dep-scan-interval` ごとに待機グラフを診断する。`jobqtop deps` で待機理由・
  action・timeout と循環を一覧でき、`explain` は循環成員を表示する。監査 action は
  `dependency_stuck` / `dependency_cycle`、metrics は `jobque_dependency_*`。
- 削除された `after` 親は `--dep-grace-seconds` 後に `A`・125 で終局する
  （`--no-dep-auto-fail` で診断のみ）。
- 0.17: 循環は既定で fail-all（猶予後に SCC 全 `Q` を `A`・125）。`spec.dependencyTimeoutSeconds`
  超過は `A`・124。`spec.onDependencyFailure: fail` は失敗親・barrier 失敗を 125 にし、
  `after` の子へ連鎖する。既定 `wait` は診断のみ。
- 0.17: `spec.array.barrier: true` は配列の全要素成功を待つ。`service: true` の親は `R` で
  辺を満たす。TUI は `Q!` と `N stuck` を表示し、通知は `dependency` / `stuck` イベントを
  送れる。
- キャンセルは `A`・130・監査 `cancel`。`E` はクラッシュ復旧専用。
- 回帰: `tests/e2e_deps.sh`（静的拒否、--def-id ガード、kill の再起動耐久、欠落 after の
  125 終局、実行時循環の fail-all、失敗親 wait/fail、timeout 124、after 連鎖、array
  latest/barrier、service 親）。TUI は `tests/tui_pty.py`、通知は `tests/e2e_api.sh` で確認する。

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
セキュリティポリシー: 既定の許可イメージは alpine / alpine:latest / alpine:3.20 / python:3.12-alpine（`--allowed-image` / `--image-allowlist` で変更）。
実行時は `jobqtop image add|remove|list` でユーザーが許可イメージを追加・削除できます（jobqd 再起動不要。`--no-user-images` で無効化）。
`0.0.0.0` 公開は `--allow-public-ports` 指定時のみ。jobqd は root 起動を拒否します（`--allow-root` で明示許可）。

# TUI（サブコマンドを省略すると起動。c で旧 jobqctl の制御パネル）
target/debug/jobqtop --db ... --socket ... --allowed-root ~/srv/jobque
```

## 検証結果（実実行）

| 検証 | コマンド | 結果 |
| --- | --- | --- |
| 単体/結合テスト | `cargo test` | 73 (lib) + 4 (jobqtop) + 30 (integration) = 107 全通過 |
| 通常フロー | `bash tests/e2e.sh` | Q→R→A、stdout/stderr への DSN（allowed-root 配下の論理パス）書込み、監査 4 行、UDS PING、メトリクス、0600 バックアップを確認 |
| UDS 制御 | `bash tests/e2e_control.sh` | PRIO+2→7、PAUSE→S、RESUME→R、KILL→A(130) を実 DB で確認 |
| 依存辺 | `bash tests/e2e_deps.sh` | 定義循環・未知 after・array 自己依存の拒否、--def-id ガード、kill の再起動耐久、欠落 after の A/125 終局、実行時循環の fail-all、失敗親 wait/fail、timeout 124、after 連鎖、array latest/barrier、service 親を確認 |
| Docker 実行 | `bash tests/e2e_docker.sh` | 実コンテナ（alpine:latest, `network: none`, `pullPolicy: never`）が完了し出力を確認。`run: -it`、`run: --entrypoint`、`run: -u`、`run: --rm` と `command` 省略（貼り付けた `docker run` 行）、任意の docker オプション（`--env`・`--hostname`・名前付きボリュームの `-v`）、`steps[].volumes` の名前付きボリューム（別コンテナから読めること）も確認 |
| イメージ許可リスト | `bash tests/e2e_user_images.sh` | `image add` で dry-run が通り `remove` で再び拒否、実コンテナ実行（ubuntu:latest）が完了することを確認 |
| TUI | `python3 tests/tui_pty.py` | PTY 上でヘッダ・job 行・F キーバーを描画、F4 フィルタ／F12 詳細のキー経路、依存 stuck の `Q!` と `N stuck`、exit code 0 を確認 |
| TUI ヘッダ | `python3 tests/tui_header_pty.py` | 80x24・40 ジョブで、即時折り返し／遅延折り返しの両ホストモデルで 4 行ヘッダが残ることを確認 |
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
セキュリティ監査と対応は `docs/security_review.md`、目的別のイメージ選定と
できる仕事は `docs/イメージ別ジョブガイド.md` に記録済み。残る差分は以下のとおり。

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
- WRR カーソルの `--persist-cursor` は cursor/credit/credit_cls を `meta` に保存する。
- HTTP API は `--http-listen` を指定したときだけ有効。ループバック以外を待受けるには
  `--allow-public-api` が必要で、TLS はリバースプロキシで終端する。チームの別 UID 利用者は UDS ではなく API を使う。
- per-owner クォータとファイル secret 注入は実装済み。重み付きフェアシェア、
  Vault/SOPS の直接連携、Web UI、成果物リネージ、Postgres/リモートワーカー、
  executor プラグイン、OTel export は未実装（P1/P2）。
- コンテナ UID は既定でデーモン UID（非 root 必須）。別 UID へのマッピングは Linux の chown 制約上、デーモン権限での運用に依存する。

## ライセンス

Apache License 2.0。全文は `LICENSE` を参照。
