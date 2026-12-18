# jobque 使用手引書

| 項目 | 内容 |
| --- | --- |
| 文書名 | jobque 使用手引書 |
| バージョン | 0.17.1（`src/model.rs` の `VERSION` と一致） |
| 作成日 | 2026-11-29 |
| 更新日 | 2026-12-17 |
| ステータス | 現行（実装済み動作を記載） |
| 対象 | 単一ホスト。UDS はデーモンと同一 UID、HTTP API はトークン認証で別 UID から利用可 |
| 関連資料 | `README.md`、`docs/実装仕様.md`、`docs/job設定方法説明書.md`、`docs/security_review.md`、`docs/イメージ別ジョブガイド.md` |
| 改訂履歴 | 2026-12-17 0.17.1: セキュリティ／バグレビューの修正（rerun/hold の二重実行防止、secret の argv 露出、メールヘッダ注入、再起動時の R/S 復旧、自己依存の同時投入、API secret 許可リスト、restore の WAL 残存、資源フラグ再指定の拒否、HTTP の接続上限と期限、sendmail のタイムアウト、executionTime のオフセット）。2026-12-16 0.17.0: §1.3 にオーケストレーションの範囲、§5.3.7 に循環の fail-all、`dependencyTimeoutSeconds`、`onDependencyFailure` と `after` 連鎖、`array.barrier`、service 親、TUI の `Q!`、通知イベント `dependency`/`stuck` を追記。2026-12-16 0.16.0: §5.3.7 に依存辺の投入時検査、実行時診断、`after` 欠落の自動終局、キャンセルの `A`/130 化、`jobqtop deps` を追記。2026-12-15 0.15.0: lease をワーカ生存の確認に戻し、非 service ジョブも 30 秒ごとに更新するようにした。ジョブ全体の実行時間上限 `spec.maxRuntimeSeconds` を追加し、§5.3.8・§6.2・§6.3・§11 の 120 秒記述を実行時間の上限の説明に置き換えた。2026-12-15 目的別イメージの仕事と jobque での実行形を `docs/イメージ別ジョブガイド.md` に分離し、§5.5 から参照。2026-12-14 §5.3.6 に名前付きボリュームの生成・確認・削除（docker コマンド）を追加。0.14.0 の HTTP API・通知・クォータを §5.2.1〜5.2.3 に、依存・再試行と再開・secret を §5.3.7〜5.3.9 に分け、機能・目的と手順を追記。2026-12-10 構成を再整理（初期化を §3 へ移動、run の使い分けを詳細の前に移動、TUI 画面説明・クイックスタート・復元手順を追加）。§5.8 にバックアップの仕組み・restore の検証項目・監査ログ保持の説明を追加。2026-12-12 0.14.0 の HTTP API / 通知 / 依存 / ステップ再開 / secret / クォータを追記。2026-12-13 TUI の描画クリップ（端末幅・最終行）を §5.7.1 に追記。2026-11-29 初版。 |

## 目次

1. jobque とは
2. ビルド（開発者向け）
3. インストールと初期化
   3.1 インストール
   3.2 初期化
   3.3 パスと権限
   3.4 バージョンアップ
4. アンインストール
5. 運用操作
   5.1 最初のジョブを動かす
   5.2 起動と終了
      5.2.1 HTTP API
      5.2.2 終端通知
      5.2.3 owner ごとの実行上限
   5.3 ジョブ定義の書き方
      5.3.1 DSN（論理パス）
      5.3.2 最小構成とフィールド
      5.3.3 run を使う場合と使わない場合の違い
      5.3.4 run の詳細（オプションと実行主体）
      5.3.5 volumes（名前付きボリューム）
      5.3.6 名前付きボリュームの生成・確認・削除（docker コマンド）
      5.3.7 依存関係（dependsOn / after）と軽量オーケストレーション
      5.3.8 再試行とステップ再開
      5.3.9 secret（steps[].secrets）
   5.4 定義を検証して投入する
   5.5 イメージ許可リストを操作する
   5.6 定期ジョブを設定する
   5.7 TUI の画面と操作
      5.7.1 画面の見方
      5.7.2 操作キー
      5.7.3 docker attach
   5.8 履歴・バックアップ・復元
   5.9 トラブルシューティング
6. 構成（付録 A: 開発者向け）
7. 構造図（付録 B: 開発者向け）

## 1. jobque とは

jobque は「定義ファイルを唯一の情報源とし、単一ホスト上でジョブを安全に繰り返し実行する」
ことを目的とする。設計上の判断は次の 5 つに集約される。

| 理念 | 具体的な現れ方 |
| --- | --- |
| 定義が唯一の情報源 | `~/.config/jobque/defs/*.yaml` がカタログ。jobqd 起動時と F10 の再スキャンで DB へ同期する。DB を直接書き換えても定義は変わらない。 |
| 状態を明示 | 状態を 9 種に分け、恒久失敗は即 `A`、一時失敗は `E` → `T` → `Q` で再試行。`explain` と `history` で理由を参照できる。 |
| 最小権限 | イメージ許可リスト、ローカルランナーの明示オプトイン、DB/ソケット 0600・ディレクトリ 0700。 |
| 運用のやり直しが効く | WAL チェックポイント後の backup、SHA-256 サイドカ付き restore、監査ログ 90 日保持。 |
| 設定可能な範囲を明示する | クラス同時実行数と重み、リソース推定値はノード固定。設定できない項目は「既知の制約」として文書に残す。 |

### 1.1 用語

| 用語 | 意味 |
| --- | --- |
| 定義（Job YAML） | `~/.config/jobque/defs/*.yaml` に置くジョブの設計図。jobqd 起動時と F10 の再スキャンで DB へ同期する。DB を直接書き換えても定義は変わらない。 |
| ジョブ | 定義を投入した実行単位。ID は `<連番>.jobque.local`。`array` を指定すると 1 回の投入で複数ジョブになる。 |
| クラス | `batch` / `urgent` / `low` / `gpu`。`queues` の `max_concurrent` と `weight` で同時実行数と取得順を制御する。 |
| DSN | データの置き場所を表す `--allowed-root` 配下の論理パス。§5.3.1 で説明する。 |
| `run` | ステップに `docker run` の引数行を書くフィールド。§5.3.3 で説明する。 |
| service ジョブ | 常駐するジョブ。`service: true` または `run` の `-d` で指定する。 |

### 1.2 ジョブ状態

ジョブ状態: `Q`(待ち) / `H`(保持) / `W`(遅延) / `R`(実行中) / `S`(中断) /
`E`(終了処理中) / `T`(リトライ待ち) / `C`(完了) / `A`(アーカイブ)。
`C` は完了時に自動で `A` へ遷移する。画面での見え方は §5.7.1 を参照。

### 1.3 オーケストレーションの範囲

jobque は、複数のジョブを依存辺でつなぎ、親の成功を待って子を実行する
「軽量なオーケストレーション」を担う。汎用の DAG エンジンではなく、Job YAML に
宣言した `dependsOn` / `after` の評価に範囲を限定する。条件分岐、ループ、動的な
グラフ生成、複数ホストへの分散は行わない。

| 項目 | jobque の扱い |
| --- | --- |
| 順序の単位 | 定義 ID の最新ジョブ（`dependsOn`）または固定ジョブ ID（`after`） |
| 実行の可否 | 全辺が成功するまで子は `Q`。実行スロットは消費しない |
| 親の成功 | `A` かつ `exit_status=0`。service 親は `R` で起動済みとみなす |
| 配列の合流 | `array.barrier: true` なら全要素の成功を待つ。既定は最新要素のみ |
| 失敗時 | `wait`（診断のみ）/ `fail`（猶予後に 125）/ 削除済み `after` は常に 125 |
| 待機上限 | `dependencyTimeoutSeconds` 超過で 124。0 は無制限 |
| 循環 | 猶予後に SCC 内の全 `Q` を 125 にする fail-all。診断のみにもできる |
| 観測 | `explain` / `deps` / TUI の `Q!` / 監査 / metrics / `dependency`・`stuck` 通知 |
| 範囲外 | 条件分岐、動的グラフ、fan-out の一般形、クロスホスト、health check |

実行モデルは次の 4 段階である。

1. 投入時に `dependsOn` / `after` を静的検査し、`jobs.deps` に保存する。
   親を `dependsOn` で参照する場合は `--def-id` を付けて投入する。
2. jobqd が `--dep-scan-interval` ごとに待機グラフを診断し、辺の状態
   （満足・待機・先行なし・欠落・失敗・配列の部分失敗）を求める。
3. dequeue は全辺が満足したジョブだけを `R` にする。待機中のジョブは
   実行枠を消費せず、`explain` と `deps` に理由が残る。
4. 失敗・循環・タイムアウトはポリシーに従って `A` に終局し、監査・metrics・
   通知へ流す。親は自動再実行しない。

詳細なフィールド、失敗ポリシー、array barrier、service 親の扱いは §5.3.7 に示す。

## 2. ビルド（開発者向け）

リポジトリルート（`Cargo.toml` のあるディレクトリ）で実行する。

```sh
cargo build --release          # make build と同じ
cargo test                     # 単体 + 結合テスト
make test                      # cargo test に E2E/TUI テストを追加
```

| 要件 | 用途 |
| --- | --- |
| Rust 1.85 以上 | ビルド（`edition = 2021`） |
| C コンパイラ | `rusqlite` の bundled SQLite をビルドするため |
| Docker | 本番のジョブ実行。無い環境では `JOBQUE_RUNNER=local` と `--allow-local-runner` を併用 |
| Python 3 | TUI の PTY テスト（`tests/tui_pty.py` など）のみ |

成果物は `target/release/`（または `cargo build` なら `target/debug/`）に
`jqinit` / `jobqd` / `jobqtop` が生成される。`jobqctl` は廃止され、`jobqtop` の
サブコマンドと TUI の制御パネルに統合された。
`cargo build` で作り直しても稼働中のデーモンは入れ替わらない。再起動して状態を確認する。

```sh
systemctl --user restart jobqd
systemctl --user show -p ActiveState -p StatusText jobqd.service
```

## 3. インストールと初期化

### 3.1 インストール

`make install` がサポートされているインストール経路。手動で unit をコピーせず、必ずこのターゲットを使う。

```sh
make install
systemctl --user daemon-reload
systemctl --user enable --now jobqd
systemctl --user show -p ActiveState -p StatusText jobqd.service
```

`make install` が行うこと:

1. 3 バイナリを `$(BINDIR)` に 0755 で配置。既存の `jobqctl` は削除する。
2. `$(STATEDIR)` / `$(CATALOGDIR)` / `$(ALLOWEDROOT)` を 0700 で作成。
3. `jqinit --db $(DB_PATH)` でスキーマと既定 4 クラスを初期化。
4. `systemd/jobqd.service` の `@PREFIX@` / `@DB_PATH@` / `@SOCKET_PATH@` /
   `@ALLOWED_ROOT@` / `@CATALOG_DIR@` を置換して `$(UNITDIR)/jobqd.service` へ配置。

| 変数 | 既定値 |
| --- | --- |
| `PREFIX` | `$(HOME)` |
| `BINDIR` | `$(PREFIX)/.local/bin` |
| `STATEDIR` | `$(PREFIX)/.local/state/jobque` |
| `CATALOGDIR` | `$(PREFIX)/.config/jobque/defs` |
| `ALLOWEDROOT` | `$(PREFIX)/srv/jobque` |
| `UNITDIR` | `$(PREFIX)/.config/systemd/user` |
| `DB_PATH` | `$(STATEDIR)/jobque.db` |
| `DESTDIR` | 空（ステージング用） |

ステージング検証では実 DB とサービスを触らない。

```sh
make install DESTDIR=/tmp/jobque-stage PREFIX=/home/test
# ステージング後にバイナリ、unit の置換結果、0700 権限、初期 4 クラスを確認する
```

`make install` は `jqinit` も実行する。手動での初期化や既存 DB の再初期化は §3.2 を参照。
バージョンアップは §3.4 を参照。

### 3.2 初期化

通常は `make install` が実行する。手動で初期化する場合や、既存 DB を作り直す場合に使う。

```sh
jqinit --db ~/.local/state/jobque/jobque.db
# busy-timeout は既定 5000 ms
jqinit --db ~/.local/state/jobque/jobque.db --busy-timeout 5000
```

成功すると `initialized <path> (queues: 4)` を表示する。
既存 DB に対しても冪等で、`jobs` の `output_path` / `error_path` / `join_mode` / `service` /
`resume_step` / `deps` の 6 列を `ALTER TABLE` で追加する（既存の jobs / queues / audit_log は保持）。

初期クラスは更新されない。再インストールしても利用者が F2 で調整した
`max_concurrent` / `weight` は上書きされない。

| クラス | max_concurrent | weight | 説明 |
| --- | --- | --- | --- |
| batch | 4 | 1 | 既定クラス |
| urgent | 2 | 3 | 優先ジョブ |
| low | 2 | 1 | 低優先ジョブ |
| gpu | 1 | 1 | GPU ジョブ |

初期化後、DB とソケットの所有者 UID はデーモンの実行 UID と一致させる。
不一致の場合 jobqd は起動を拒否する。

### 3.3 パスと権限

| パス | 用途 | 権限 |
| --- | --- | --- |
| `~/.local/state/jobque/jobque.db` | Job Store (SQLite + WAL) | 0600 |
| `~/.local/state/jobque/jobqd.sock` | UDS 制御チャネル | 0600（親 0700） |
| `~/.local/state/jobque/metrics.prom` | Prometheus 形式メトリクス | 一時ファイル 0600 + rename |
| `~/.config/jobque/defs/` | 定義カタログ | 0700 |
| `~/srv/jobque/` | DSN（§5.3.1）の論理ルート（`--allowed-root`）、scratch / ログ / 成果物 | 0700（ファイル 0600） |
| `~/.config/systemd/user/jobqd.service` | systemd --user unit | make install が生成 |

scratch は `<allowed-root>/.jobque/scratch/<job_id>/work/` に作られる（試行間で共有し、完了時に削除）。

### 3.4 バージョンアップ

バージョンアップは `make upgrade`。停止 → `jobqtop backup` → install → 起動 →
`ActiveState=active` かつ `StatusText=running` まで待機し、失敗時はロールバック手順を表示する。
`DESTDIR` 指定時はサービス制御をスキップする。

## 4. アンインストール

```sh
make uninstall                     # バイナリと unit を削除。DB・カタログ・成果物は保持
make uninstall PURGE=1             # 上記に加えて DB・カタログ・allowed-root を削除
make uninstall -- --purge          # 同じく完全削除
make uninstall-purge               # PURGE=1 の別名
```

既定は非破壊。データまで消す場合は明示的に `PURGE=1` を付ける。
再インストール後は §3.2 の初期化状態（4 クラスと UID）を確認する。

## 5. 運用操作

### 5.1 最初のジョブを動かす

インストール済みで jobqd を起動できる状態を前提に、定義から結果確認までを 1 回通す。

1. デーモンを起動する（詳細は §5.2）。

```sh
systemctl --user enable --now jobqd
systemctl --user show -p ActiveState -p StatusText jobqd.service
```

2. 定義を `~/.config/jobque/defs/hello.yaml` に置く。

```yaml
apiVersion: jobque/v1
kind: Job
metadata: { name: guide-probe }
spec:
  class: batch
  timeoutSeconds: 60
  retryLimit: 1
  steps:
    - name: hello
      image: python:3.12-alpine
      command: ["python3", "-c", "print('hello', file=open('/out/guide-probe.txt','w'))"]
      outputs: [{ name: out, dsn: /out/guide-probe.txt, disp: NEW }]
```

3. 検証する。DB には登録されない。

```sh
jobqtop --allowed-root ~/srv/jobque explain --dry-run ~/.config/jobque/defs/hello.yaml
# 成功例: "valid: yes" / "class: batch" / "queued in class: 0" / "db unchanged: no INSERT was performed"
```

4. 投入する。

```sh
jobqtop --allowed-root ~/srv/jobque submit ~/.config/jobque/defs/hello.yaml
# 成功例: "submitted: 1.jobque.local"
```

5. 状態と理由を確認する。

```sh
jobqtop list
jobqtop explain <job-id>
```

6. 成果物を確認する。`outputs` の `dsn` は `--allowed-root` 配下の論理パスである（§5.3.1）。

```sh
cat ~/srv/jobque/out/guide-probe.txt
```

`jobqtop` の `--db` / `--socket` / `--allowed-root` は jobqd と同じ値を使う。
jobqd を既定値で起動している場合は省略できる。別のルートを使う場合は `--allowed-root` を明示する。

### 5.2 起動と終了

```sh
# systemd --user を使う場合
systemctl --user enable --now jobqd
systemctl --user stop jobqd            # SIGTERM。drain-timeout 既定 300 秒
systemctl --user start jobqd
systemctl --user status jobqd

# 直接起動（検証用）
jobqd --db ~/.local/state/jobque/jobque.db \
      --socket ~/.local/state/jobque/jobqd.sock \
      --allowed-root ~/srv/jobque \
      --catalog-dir ~/.config/jobque/defs \
      --poll-interval 1
```

| オプション | 既定 | 意味 |
| --- | --- | --- |
| `--db` | `~/.local/state/jobque/jobque.db` | Job Store |
| `--socket` | `~/.local/state/jobque/jobqd.sock` | UDS 制御チャネル |
| `--catalog-dir` | `~/.config/jobque/defs/` | 定義 YAML の置き場所 |
| `--allowed-root` | `~/srv/jobque`（jobqtop。jobqd では必須） | dsn の論理ルート。成果物はここ配下 |
| `--poll-interval` | 1 | ポーリング秒。0.2〜60 |
| `--drain-timeout` | 300 | 停止時の排出待ち秒 |
| `--busy-timeout` | 5000 | SQLite の busy timeout (ms) |
| `--metrics` | `~/.local/state/jobque/metrics.prom` | Prometheus 形式の出力先 |
| `--persist-cursor` | 無効 | WRR カーソルを `meta` に保存 |
| `--audit-days` | 90 | 監査保持日数 |
| `--admin-uid` | なし（複数指定可） | `PRIO` 引き上げを許可する UID |
| `--allowed-image` / `--image-allowlist` | 既定リスト | 実行可能イメージの上書き |
| `--no-user-images` | 無効 | `jobqtop image add` による実行時追加を無効化（jobqd・jobqtop 共通） |
| `--allow-public-ports` | 無効 | `0.0.0.0` 公開を許可 |
| `--allow-root` | 無効 | root 起動を明示許可 |
| `--allow-local-runner` | 無効 | `JOBQUE_RUNNER=local` を許可 |
| `--container-uid` | なし（デーモン UID） | コンテナの実行 UID |
| `--container-gid` | なし（デーモン GID） | コンテナの実行 GID |
| `--http-listen` | 無効 | HTTP API の待受（例 `127.0.0.1:8765`）。`--api-token-file` が必須（§5.2.1） |
| `--api-token-file` | なし | HTTP API のトークン JSON。0600 の通常ファイル（§5.2.1） |
| `--allow-public-api` | 無効 | HTTP API の非ループバック待受を許可（TLS はプロキシで終端、§5.2.1） |
| `--secrets-dir` | なし | `steps[].secrets` が参照する secret ファイルの 0700 ディレクトリ（§5.3.9） |
| `--notify-webhook` | なし | 終端通知の webhook URL（Slack 互換 JSON、§5.2.2） |
| `--notify-email` | なし | 終端通知のメール宛先（`sendmail -t`、§5.2.2） |
| `--notify-on` | `failure` | 通知イベント。`success` / `failure` / `dependency` / `stuck` のカンマ区切り（§5.2.2） |
| `--max-running-per-owner` | 0（無制限） | owner ごとの実行中ジョブ上限（§5.2.3） |
| `--max-active-per-owner` | 0（無制限） | owner ごとの実行中＋待ちジョブ上限（提出時に検査、§5.2.3） |
| `--dep-scan-interval` | 5 | 依存辺の診断間隔（秒、0.2〜3600）。§5.3.7 |
| `--dep-grace-seconds` | 30 | 依存の失敗・循環・欠落を自動終局するまでの猶予（秒）。§5.3.7 |
| `--no-dep-auto-fail` | 無効 | 依存辺の自動終局を行わず、診断のみにする。§5.3.7 |

表は jobqd の起動オプション。jobqtop が受け付けるのは `--db` / `--socket` /
`--catalog-dir` / `--allowed-root` / `--allowed-image` / `--image-allowlist` /
`--allow-public-ports` / `--no-user-images` と、UI 用の `-d` / `-C` / `--readonly` / `-f`。
`jobqtop --help` で確認できる。

既定の許可イメージは `alpine` / `alpine:latest` / `alpine:3.20` / `python:3.12-alpine`。
`JOBQUE_RUNNER=local` は `--allow-local-runner` を同時に指定しないと起動を拒否する。
`--allowed-root` は jobqd では必須、jobqtop では省略時 `~/srv/jobque` が既定である。jobqd が別のルートを使う場合だけ jobqtop にも同じ値を渡す。複数指定を受け付けるが、どちらも先頭の値だけを使用する。

許可イメージはデーモンの再起動や unit 編集をしなくても `jobqtop image` サブコマンドで
追加・削除できる（§5.5 参照）。`--no-user-images` を jobqd と jobqtop の両方に渡せば
この実行時追加を無効にし、起動時フラグの許可リストだけに限定できる。

#### 5.2.1 HTTP API（別 UID・外部ツールからの操作）

HTTP API は、jobqd と別 UID のプロセスや CI・ダッシュボードから、ジョブの投入・照会・
cancel・rerun を行うための入口である。UDS はデーモンと同一 UID のプロセスしか接続できない
（§3.3）ため、別主体から操作する場合は HTTP API を使う。

有効にする手順:

1. トークンファイルを 0600 の通常ファイルで作る（symlink 不可）。JSON 配列で、
   `name` は提出者名、`role` は `view` / `submit` / `admin`。

   ```json
   [
     {"name": "ci", "token": "<長いランダム文字列>", "role": "submit", "secrets": ["api_token"]},
     {"name": "dash", "token": "<別のランダム文字列>", "role": "view"}
   ]
   ```

   ```sh
   chmod 600 ~/.config/jobque/tokens.json
   ```

2. `--http-listen` と `--api-token-file` を付けて jobqd を起動する。
   `--http-listen` を省略すると API は無効である。

   ```sh
   jobqd ... --http-listen 127.0.0.1:8765 \
             --api-token-file ~/.config/jobque/tokens.json
   ```

3. `/healthz` で疎通を確認する。ここだけは認証不要。

   ```sh
   curl -sS http://127.0.0.1:8765/healthz
   ```

4. 以後は `Authorization: Bearer <token>` を付ける。トークンはリクエストごとに
   再読込されるため、追加・失効に jobqd の再起動は不要。

| ロール | できること |
| --- | --- |
| `view` | GET のみ |
| `submit` | GET と、自分のジョブの submit / rerun / cancel。`secrets` に列挙した参照名だけを使用可能 |
| `admin` | 全操作（他 owner のジョブも含む）。secret の許可リストなしで全参照を使用可能 |

API から投入したジョブの owner はトークンの `name` になる。監査ログの actor は
`api:<name>` である。`secrets` は省略でき、その場合 `submit` トークンは secret を
一切参照できない（`403 secret '...' is not enabled for token '...'`）。

| メソッド | パス | 用途 |
| --- | --- | --- |
| GET | `/healthz` | 死活・バージョン（認証不要） |
| GET | `/metrics` | Prometheus 形式 |
| GET | `/v1/jobs` | `state` / `class` / `owner` / `limit` で絞り込み |
| GET | `/v1/jobs/{id}` | 1 ジョブ |
| POST | `/v1/jobs` | YAML または `{"yaml":"..."}` を投入 |
| GET | `/v1/jobs/{id}/audit` | 監査行 |
| POST | `/v1/jobs/{id}/cancel` | キャンセル |
| POST | `/v1/jobs/{id}/rerun` | 再実行 |
| GET | `/v1/queues` | クラス定義 |
| GET | `/v1/definitions` | カタログ定義 |

投入と照会の例:

```sh
curl -sS -X POST http://127.0.0.1:8765/v1/jobs \
  -H "Authorization: Bearer $JOBQUE_TOKEN" \
  --data-binary @job.yaml

curl -sS -H "Authorization: Bearer $JOBQUE_TOKEN" \
  "http://127.0.0.1:8765/v1/jobs?state=R&class=batch&limit=20"
```

本文は生 YAML のほか、`{"yaml": "<YAML 文字列>"}` の JSON でもよい。YAML の検証は
CLI と同じ `SecurityPolicy`（イメージ許可リストなど）を通る。DSN は実行時にデーモンの
`--allowed-root` 配下へ解決される。

既定ではループバックでしか待ち受けない。`0.0.0.0` など外部アドレスで待ち受けるには
`--allow-public-api` が必要である。API 自身は TLS を終端しないため、外部に出す場合は
リバースプロキシで TLS を終端し、認証を外さない。

Python からは同梱の SDK を使える。

```sh
python3 -m pip install -e sdk/python
```

```python
from jobque_sdk import Client

jq = Client("http://127.0.0.1:8765", token=token)
ids = jq.submit_file("job.yaml")
job = jq.wait(ids[0], timeout=3600)
print(job["state"], job["exit_status"])
```

#### 5.2.2 終端通知（webhook / メール）

ジョブが終端状態になったときに、webhook またはメールで知らせる。TUI やポーリングで
監視しなくても、成功・失敗を外部へ流せる。

| オプション | 意味 |
| --- | --- |
| `--notify-webhook <URL>` | Slack 互換 JSON を POST する。`http` / `https` のみ |
| `--notify-email <addr>` | `sendmail -t` で送る。改行を含む宛先は拒否 |
| `--notify-on <events>` | 通知イベント。既定は `failure`。`success` / `failure` / `dependency` / `stuck` のカンマ区切り |

```sh
jobqd ... --notify-webhook https://hooks.slack.com/services/... \
          --notify-on success,failure
```

- 通知するのは、成功して `A` になったときと、失敗して最終 `A` になったときである。
  再試行中の `E` / `T` では送らない。
- `dependency` イベントは依存理由で 125 になったとき（`onDependencyFailure: fail`、削除された
  `after`、fail-all された循環）に送る。`failure` を有効にしていれば `dependency` も含まれる。
- `stuck` イベントは新しい stuck / 循環をスキャンが検出したときに送る。既定では送らない。
  有効にするには `--notify-on ...,stuck` と明示する。同じ原因で繰り返し送らない。
- `event` は `success` / `failure` / `dependency` / `stuck` のいずれかである。
- webhook の本文は `text` と、`event` / `job_id` / `name` / `owner` / `class` / `state` /
  `exit_status` / `attempt` / `reason` / 時刻 / `duration_seconds` などを含む JSON で、
  Slack の incoming webhook にそのまま送れる。送信には `curl` コマンドを使う。
- webhook の配送は 5 秒で打ち切る。結果は `audit_log` の `action=notify` に、イベントと
  宛先ごとの `ok` / エラーとして残る。通知に失敗してもジョブの状態は変えない。
- 宛先は jobqd の起動フラグだけで決まり、YAML からは指定できない。

#### 5.2.3 owner ごとの実行上限（クォータ）

1 人の owner が実行スロットを占有し続けるのを防ぐ。既定はどちらも 0（無制限）。

| オプション | 検査する時点 | 数える状態 | 超過したとき |
| --- | --- | --- | --- |
| `--max-running-per-owner N` | dequeue 時 | `R` / `S` | その owner の候補を取得しない。他の owner は進む |
| `--max-active-per-owner N` | 提出時 | `Q` / `W` / `T` / `R` / `S` | 提出を拒否する。アレイは全体を拒否 |

```sh
jobqd ... --max-running-per-owner 2 --max-active-per-owner 5
```

- `--max-active-per-owner` の値は DB の `meta.max_active_per_owner` に保存され、
  CLI・TUI・API が同じ値を見る。
- 実行中上限は dequeue 時にだけ効く。既に実行中のジョブが上限に達していても、
  新規の提出自体は通る。

### 5.3 ジョブ定義の書き方

定義の全フィールドは `docs/job設定方法説明書.md` §4〜§7 を参照する。ここでは使用手引書に
必要な DSN、最小構成、`run` の使い分け、`volumes` を説明する。

#### 5.3.1 DSN（論理パス）

DSN（Data Source Name）は「データの置き場所」を表す論理パスで、データベースの接続文字列ではない。`inputs` / `outputs` の `dsn`、ジョブの `output` / `error` に書く。`--allowed-root` からの論理パスで、`/data/out.txt` は `<allowed-root>/data/out.txt` に解決される。例: `--allowed-root ~/srv/jobque` なら、`/out/guide-probe.txt` は `~/srv/jobque/out/guide-probe.txt` である。

DSN では `{index}` / `{date}` / `{datetime}` / `{attempt}` / `{job_id}` / `{seq}` /
`{name}` / `{owner}` を展開できる（0.14.0）。例: `output: /out/{date}/{job_id}.log`。
未知のプレースホルダは投入時に拒否される。

- コンテナ内では、同じ DSN 文字列がマウント先として使われる。上の例ならコンテナ内は `/out/guide-probe.txt` である。
- `/data/x` のように先頭 `/` を付けた値は allowed-root 配下、`data/x` は同じ場所に解決される。コンテナ側のマウント先にも同じ文字列が使われるため、実用上は `/data/x` のような絶対パスで書くのが分かりやすい。
- `.jobque` を含むパスは内部予約なので使えない。`..` で allowed-root の外へ抜けるパスも、検証時と実行時の両方で拒否される。シンボリックリンクも検証時と実行時に検査される。
- `outputs` は `OLD` / `NEW` / `MOD` で書き込み可になる。jobqd は実行時に親ディレクトリと空ファイル（0600）を作成する。`inputs` は読み取り専用で、jobqd は存在を検査しない（存在しないと Docker がディレクトリを作る場合がある）。
- データは DSN で渡すのが基本である。`run -v` と `volumes` 配列は名前付きボリューム専用で、ホストパスの bind mount は拒否される。
- `dsn` は各入力/出力で必要である。`--allowed-root` を指定した検証では、省略すると `path is not allowed`、付けない場合は検証を通過する（実行時に jobqd のルートで失敗する）。常に `--allowed-root` を付ける前提とする。`name` はラベルで、ステップ間の接続は同じ DSN 文字列で行う。
- パスと権限の一覧は §3.3 を参照。

#### 5.3.2 最小構成とフィールド

定義は `apiVersion` / `kind` / `metadata` / `spec` を持つ。完全な最小例は §5.1 を参照。
使用頻度の高いフィールドは次のとおり。

| フィールド | 必須 | 内容 |
| --- | --- | --- |
| `apiVersion` | 必須 | `jobque/v1` |
| `kind` | 必須 | `Job` |
| `metadata.name` | 任意 | 定義名。ジョブ名の元になる。省略時は空文字列。 |
| `spec.class` | 任意 | `batch`（既定）/ `urgent` / `low` / `gpu` |
| `spec.timeoutSeconds` | 任意 | ステップごとの実行時間上限（秒。0 または省略で無期限） |
| `spec.maxRuntimeSeconds` | 任意 | ジョブ全体（全ステップ合計）の実行時間上限（秒。0 または省略で無期限）。試行ごとに計測し、`S` 中断中は止まる（§5.3.8） |
| `spec.retryLimit` | 任意 | 一時失敗時の再試行回数。失敗ステップから再開する（§5.3.8） |
| `spec.dependsOn` | 任意 | 定義 ID の配列。その定義の最新ジョブの成功を待つ（§5.3.7） |
| `spec.after` | 任意 | ジョブ ID の配列。指定ジョブの成功を待つ（§5.3.7） |
| `spec.steps` | 必須 | 1〜64 個。各ステップは `image` / `command`、または `run` で実行内容を指定する。`run` に image が無ければ `image` も必要。 |
| `spec.steps[].image` | `run` に image が無ければ必須 | 許可リスト内のイメージ |
| `spec.steps[].command` | 任意 | イメージ ENTRYPOINT への argv。省略時は ENTRYPOINT / CMD |
| `spec.steps[].outputs` | 任意 | `dsn` で成果物を書き出す |
| `spec.steps[].secrets` | 任意 | 環境変数名 → secret ファイル名。値は実行時に読む（§5.3.9） |
| `spec.service` | 任意 | 常駐ジョブ。`-d` でも自動昇格する |
| `spec.ports` | 任意 | `network: bridge` が必要 |
| `spec.array` | 任意 | 同じ steps を複数ジョブに展開する |
| `spec.schedule` | 任意 | 定期実行。TUI の F10 でも設定できる（§5.6） |

これ以外（`environment` / `resources` / `extends` など）は
`docs/job設定方法説明書.md` §5〜§7 を参照する。
定義とジョブの違いは §1.1 を参照。

#### 5.3.3 run を使う場合と使わない場合の違い（先に読む）

`run:` フィールド（以下 `run`）には、`docker run` の引数行を書く。`run` の有無そのものより、
`run` が image を含むかどうかで、コンテナの実行主体と隔離の責任が変わる。書き方は 3 つに分かれる。

| 書き方 | 例 | 実行主体 |
| --- | --- | --- |
| run なし | `image: alpine:latest` + `command: [...]` | jobque |
| run はオプションのみ | `image: alpine:latest` + `run: "--hostname guide-host"` + `command: [...]` | jobque（`run` のオプションを追加） |
| run に image まで書く | `run: 'alpine:latest sh -c "echo ok"'` | 定義（docker run 行そのもの） |

`run` に image を書かなければ、`run` の有無にかかわらず jobque が実行主体を組み立てる。
反対に、`image` フィールドに同じ値を併記しても、`run` に image が含まれていれば完全な行として扱われる。

**実行主体と隔離**

| 観点 | run なし | run はオプションのみ | run に image まで書く |
| --- | --- | --- | --- |
| image / command | `image` / `command` フィールド | `image` / `command` フィールド + `run` のオプション | `run` 内（`image` / `command` は省略可） |
| 実行主体 | jobque | jobque | 定義（docker run 行） |
| イメージプロファイル | 適用される | 適用される | 適用されない |
| jobque の隔離フラグ | `--user` / `--cap-drop ALL` / `--security-opt no-new-privileges` が付く（プロファイルが明示的に無効化した項目を除く） | 同左 | 付かない。イメージの USER と Docker 既定の capability で動く |
| ENTRYPOINT の差し替え | できない（`command` は ENTRYPOINT の引数） | `--entrypoint` で差し替えられる | `--entrypoint` で差し替えられる |
| コンテナ UID | デーモン UID（`--container-uid` / `--container-gid`）またはプロファイルの user。`run` の数値 `-u` で上書きできる | 同左 | イメージの USER。`run` の数値 `-u` で上書きできる |

**指定できる内容**

| 項目 | run なし | run はオプションのみ | run に image まで書く |
| --- | --- | --- | --- |
| docker オプション | 直接は書けない。YAML フィールドで指定する | `run` に記述する | `run` に記述する |
| 名前付きボリューム | `volumes:` 配列 | `run -v`、または `volumes:` 配列 | `run -v`、または `volumes:` 配列 |
| TTY・対話 | 指定できない | `-i` / `-t` / `-it` を指定できる | `-i` / `-t` / `-it` を指定できる |
| 常駐（service） | `spec.service: true` が必要 | `-d` / `--detach` で自動昇格。`service: true` でもよい | 同左 |
| local runner | 動く（`--allow-local-runner` が必要） | 実行時エラー | 実行時エラー |

完全な行でも jobque の追跡と成果物の仕組みは残る。`--rm`、`--name jq_...`、
`jobque.*` ラベル、dsn / scratch / 出力のマウント、`ports`、`resources` の制限、
`network` / `pullPolicy` の既定値、`-w`、環境変数の `-e` は jobque が付ける。
`run` のオプションは最後に渡るため、同じフラグを書けば docker の後勝ちで `run` 側が優先される
（`--network`、`--pull`、`--cpus`、`-w`、`-u` など）。`--rm`、`--name`、`jobque.*` ラベルだけは
jobque が再指定する。

`run` と `image` / `command` の両方に値を書いて食い違うと検証エラーになる。どちらか一方にまとめる。
`run` のオプションは `jobqtop submit` / `explain --dry-run` と jobqd の実行時再パースの両方で
同じ拒否リスト（§5.3.4）を通るため、`run` を書いて検証を迂回することはできない。
`-it` を付けた非 service ジョブのログは、pty 経由のため改行が `\r\n` になる。

**使い分け**

- 通常のバッチは run なしで書く。jobque の隔離フラグとプロファイルが効き、`inputs` / `outputs` / `environment` / `resources` の YAML フィールドで完結する。
- YAML フィールドにない docker オプションが必要なときだけ `run` を使う。image を `run` に書かなければ、隔離フラグとプロファイルは維持される。
- イメージ自身の ENTRYPOINT / USER で動かす必要があり、jobque の隔離フラグやプロファイルが邪魔になる場合（s6 系の entrypoint が root を要求する、など）は、image を含む完全な行にする。この場合の隔離はイメージと許可リストに委ねられる。image は完全な行でも許可リストで検証される。第三者イメージでは、誰がそのイメージを許可したかが実質的な境界になる。
- 対話操作する常駐ジョブは `-itd` を書けば service へ自動昇格し、`F12` の `a` で attach できる（§5.7.3）。`-d` を書かない常駐ジョブは `service: true` を明示する。
- `run` と `volumes` は Docker ランナー専用である。`JOBQUE_RUNNER=local` の検証環境では、これらを含む定義は実行時に失敗する。

以下は `steps:` の抜粋。完全な定義は §5.1 を参照。

```yaml
# run なし: jobque が隔離フラグとプロファイルを付ける
- name: hello
  image: python:3.12-alpine
  command: ["python3", "-c", "print('hello')"]

# run はオプションのみ: 隔離はそのまま、docker オプションだけ足す
- name: hello
  image: python:3.12-alpine
  run: "--hostname guide-host"
  command: ["python3", "-c", "import socket; print(socket.gethostname())"]

# run に image まで書く: 定義が実行主体。隔離フラグとプロファイルは付かない
- name: hello
  run: 'python:3.12-alpine python3 -c "print(1)"'
```

例のポイント:
- 例 1 は jobque が `--user` と隔離フラグを付ける。
- 例 2 は `--hostname` が YAML フィールドにないため `run` を使う。隔離フラグとプロファイルは維持される。
- 例 3 は image を `run` に書いた完全な行なので、プロファイルと隔離フラグは付かない。イメージの USER で動く。

#### 5.3.4 run の詳細（オプションと実行主体）

以下の YAML は `steps:` の抜粋である。完全な定義は §5.1 を参照。

`run` の基本形は `run: "docker run の引数"`。先頭の `docker run` は省略してもよい。
クォートは shell 風（単一・二重引用符、空白のグループ化）だが、変数展開はせず、シェルも介さない。
`$HOME` や `$(...)` は文字列のまま docker に渡る。

`run` に image とコマンドまで含めれば `image` / `command` は省略できる。
`run` に image だけを書き、`command` も書かなければ、`docker run <image>` と同じく
イメージの ENTRYPOINT / CMD が実行される。`--entrypoint` を指定した場合は引数なしになる。
`run` と `image` / `command` の両方に値を書く場合は、同じ値に揃える。食い違うと検証エラーになる。

**image を含まない run（オプションのみ）**

`image:` フィールドと `command:` を使い、`run` には docker オプションだけを書く。
jobque が実行主体を組み立て、イメージプロファイルと隔離フラグ（`--user`、`--cap-drop ALL`、
`--security-opt no-new-privileges`）を適用する。

```yaml
    - name: hello
      image: python:3.12-alpine
      run: "--hostname guide-host"
      command: ["python3", "-c", "import socket; print(socket.gethostname())"]
```

**image を含む完全な行**

`run` に image とコマンドを書くと、その行がコンテナの実行主体を定義する。
イメージプロファイル（entrypoint / user / env）は適用されず、jobque の隔離フラグも付かない。
docker と同じくイメージの USER、ENTRYPOINT、既定の capability が使われる。
jobque の追跡用フラグ、dsn / scratch マウント、`ports`、`resources` の制限、
`network` / `pullPolicy` の既定値、`-w`、環境変数の `-e` は残る。

```yaml
      run: "docker run -it --rm --entrypoint /usr/bin/bash nousresearch/hermes-agent:latest"
```

この例は image を含む完全な行なので、profile の entrypoint は適用されず、
`/usr/bin/bash` が引数なしで起動する（`-it` の TTY 上で対話シェル）。
貼り付けた `docker run` 行の `--rm` は jobque が常に付けるため no-op として受理される
（`--rm=false` も末尾の `--rm` で上書きされる）。この例のイメージは許可リストに追加済みである前提。

`run` のオプションは jobque の引数の最後、image の直前に渡る。docker は同じフラグの
最後の指定を採用するため、`--network`、`--pull`、`--cpus`、`-w`、`-u`、`--entrypoint` などは
`run` 側が優先される。`--rm`、`--name`、`jobque.*` ラベルだけは jobque が再指定する
（`--name` は無視され、`--rm=false` も末尾の `--rm` で上書きされる）。

**使えるオプション**

- `-i` / `-t` / `-d`、`-e KEY=VALUE`、`-w`、`--env`、`--hostname`、`--pull`、`--cpus` / `--memory`、`--cap-drop`、名前付き `-v`、`--entrypoint`、`--rm`
- `--network` は `bridge` / `none` / custom。`host` / `container:` / `service:` は拒否される。custom ネットワークは docker 側に存在する必要がある。
- 通常の `--label` は使える。`jobque.*` は追跡用に予約されている。

**拒否されるオプション**

- 権限昇格: `--privileged`、`--cap-add`、`--security-opt`、`--group-add`、`--device`、`--device-cgroup-rule`、`--runtime`
- ホストファイル・マウント: `--mount`、`--volume-driver`、`--volumes-from`、`--env-file`、`--label-file`、`--cidfile`、`--use-api-socket`、ホストパスの `-v`
- 名前空間: `--pid host` / `--pid container:`、`--ipc host` / `--ipc shareable` / `--ipc container:`、`--uts host`、`--cgroupns host`、`--userns`
- ネットワーク・ポート: `--network host` / `--network container:` / `--network service:`、`-p` / `-P` / `--publish`
- ライフサイクル・追跡: `--restart`、`--label jobque.*`、`-u 0:0`
- ログ: `--log-driver` / `--log-opt`
- GPU: `--gpus`（`resources.gpu` を使う）

この一覧は代表例である。完全な判定は `src/docker_run.rs` の `validate_options` にある。
`-e` / `--env` は `KEY=VALUE` のみで、キーは `[A-Za-z_][A-Za-z0-9_]*`、`JOBQUE_` 接頭辞は予約である。
通常の `--label` は使えるが、`jobque.*` は追跡用に予約されている。
拒否は `jobqtop submit` / `explain --dry-run` と jobqd の実行時再パースの両方で同じように適用される。

**TTY・service・UID**

`-i` と `-t` は同時に指定できる（`-it`）。`docker run -it` は docker CLI 自身の標準入力が
端末であることを要求するため、jobqd は `-it` の非 service ジョブに疑似端末（pty）を渡す。
ジョブは対話入力を持たないので、標準入力を読むコマンドは入力待ちになる。
`-it` の非 service ジョブのログは pty 経由のため改行が `\r\n` になる。
service ジョブは jobqtop の詳細画面の `a` / `A` または `docker attach <container>` で接続できる（§5.7.3）。

`run` に `-d` / `--detach`（`-itd` など）を書いた定義は、`service: true` を書かなくても
service ジョブとして扱われ、ジョブは `R` のままコンテナ ID が記録されるので attach・停止ができる。
`service: true` を明示してもよい。たとえば
`run: "-itd --rm -v dot_hermes:/opt/data nousresearch/hermes-agent:latest /usr/bin/bash"` は、
image を含む完全な行なので profile は適用されず、bash が起動し、`-d` により service として扱われる
（イメージは許可リストに追加済みである前提）。

service ジョブの例（`spec:` の抜粋）:

```yaml
spec:
  service: true
  steps:
    - name: web
      image: python:3.12-alpine
      network: bridge
      ports: ["127.0.0.1:8080:8080/tcp"]
      run: "-it"
      command: ["python3", "-m", "http.server", "8080", "--bind", "0.0.0.0"]
```

`ports` は必須ではない。ポートを公開しない常駐ワーカーも `service: true` で動く
（`network` の既定は `none`）:

```yaml
spec:
  service: true
  steps:
    - name: worker
      image: alpine:latest
      run: "-it"
      command: ["sleep", "infinity"]
```

`-u` / `--user` は数値の非 root `uid:gid` のみ（uid 0・ユーザー名は不可）。
jobque の既定 `--user` より優先される。コンテナ UID をデーモン UID から変えると、
0600/0700 の dsn / scratch を読み書きできない（§5.3.3 のコンテナ UID を参照）。

**ENTRYPOINT と引数**

`--entrypoint` はコンテナの ENTRYPOINT を差し替え、`command`（または `run` の image 以降の
トークン）はその引数になる。運用側のイメージプロファイルが entrypoint を設定していても
（例: hermes の `/opt/hermes/bin/hermes`）、`run` に image を含む完全な行では profile 自体が
適用されない。`run` に image を含めない場合は、定義の `--entrypoint` が profile の entrypoint
より優先される。profile の user / cap-drop / no-new-privileges / env は、定義が同じフラグを
書かない限り適用される。

データの受け渡しは `inputs` / `outputs` の dsn を使う。`run -v` と `volumes` 配列は
名前付きボリューム専用で、ホストパスの bind mount は拒否される。

#### 5.3.5 volumes（名前付きボリューム）

以下の YAML は `steps:` の抜粋である。

名前付きボリュームは Docker が root 所有で作る。非 root コンテナから書き込む例を試す前に、
所有者を実行 UID に合わせる。

```sh
docker run --rm -v NAME:/v alpine chown $(id -u):$(id -g) /v
```

`run` の `-v` で名前付きボリュームを付ける例:

```yaml
    - name: main
      image: alpine:latest
      run: "-v jobdata:/data"
      command: ["/bin/sh", "-c", "echo ok > /data/f; cat /data/f"]
```

`run` を書かずに名前付きボリュームだけを付けたい場合は、ステップ直下の `volumes` 配列を使う。
値は `run -v` と同じ `NAME:CONTAINER[:ro|rw]` で、`run` の `-v` と併用できる（最大 32 件）。

```yaml
    - name: main
      image: alpine:latest
      volumes:
        - jobdata:/data
        - jobcache:/cache:ro
      command: ["/bin/sh", "-c", "echo ok > /data/f; cat /data/f"]
```

`volumes` もホストパスは拒否され、Docker ランナー専用である（`JOBQUE_RUNNER=local` では
実行時エラー）。jobque の scratch / dsn マウントは `volumes` より後に付くため、
同じコンテナパスを指定すると scratch / dsn 側が優先される。

#### 5.3.6 名前付きボリュームの生成・確認・削除（docker コマンド）

jobque は名前付きボリュームを作成・削除しない。定義の `-v` / `volumes` を `docker run` に
渡すだけで、ボリュームのライフサイクルは Docker 側の操作になる。jobqtop / jobqd には
ボリューム操作のサブコマンドや画面はない。以下はすべて jobqd の外側で実行する docker コマンドである。

生成:

```sh
# 初回の docker run -v NAME:... で Docker が自動作成する。事前作成は必須ではない
docker volume create jobdata
# 後で選別しやすいようラベルを付ける
docker volume create --label app=jobque jobdata
```

確認:

```sh
docker volume ls
docker volume ls --filter name=jobdata
docker volume inspect jobdata --format '{{.Name}} {{.Driver}} {{.Mountpoint}}'
# 使用中のコンテナを特定する
docker ps --filter volume=jobdata --format '{{.Names}}'
```

`inspect` の `Mountpoint` はホスト側の実体パス（既定は
`/var/lib/docker/volumes/<NAME>/_data`）である。

削除:

ボリュームは使用中だと削除できない。サービスジョブは jobqtop の F9 → `7` 終了（KILL）などで
止めてから実行する。使用中に実行すると
`Error response from daemon: remove <NAME>: volume is in use - [<container id>]` で失敗する。

```sh
docker volume rm jobdata

# 未使用の匿名ボリュームを削除する（既定）
docker volume prune
# 名前付きも含め、未使用の全ボリュームを削除する。jobque のジョブのデータも消える
docker volume prune --all
```

注意:

- コンテナは `--rm` で起動されるが、`--rm` が削除するのはコンテナと匿名ボリュームだけである。
  名前付きボリュームはジョブが `A` になっても残り、次の実行で再利用される。
- `docker volume rm` と `prune` はデータを消す。残したい場合は jobqd の外側でコピーする。
  コピー先の tarball は root 所有で作られる。

```sh
docker run --rm -v jobdata:/data -v "$PWD":/backup alpine:latest \
  tar czf /backup/jobdata.tgz -C /data .
```

#### 5.3.7 依存関係（dependsOn / after）と軽量オーケストレーション

前段の成功を待ってから実行する。`dependsOn` は定義 ID、`after` はジョブ ID を指定する。
この節は jobque のオーケストレーション仕様でもある。ジョブ群の実行順は YAML に宣言し、
jobqd が辺の状態を評価して dequeue の可否を決める。条件分岐や動的なグラフ生成は行わない。

| フィールド | 待つ相手 | 実行を許す条件 |
| --- | --- | --- |
| `spec.dependsOn` | 定義 ID の配列（最大 64） | その定義の最新ジョブが `A` かつ `exit_status=0` |
| `spec.after` | ジョブ ID の配列 | 指定ジョブが `A` かつ `exit_status=0` |
| `spec.dependencyTimeoutSeconds` | 0 または 1..2592000 | 待機がこの秒数を超えたら `A`・124 で終局（0=無制限） |
| `spec.onDependencyFailure` | `wait` / `fail` | 失敗辺を待つ（既定）か、猶予後に `A`・125 で終局する |
| `spec.array.barrier` | true / false | true なら `dependsOn` は配列の全要素成功を待つ |

```yaml
apiVersion: jobque/v1
kind: Job
metadata:
  name: report
spec:
  dependsOn: [extract]
  steps:
    - name: report
      image: alpine:3.20
      command: ["/bin/sh", "-c", "echo report"]
```

- 条件を満たすまでジョブは `Q` に留まる。`jobqtop explain <id>` は
  `waiting for definition extract: no prior job` や
  `waiting for definition extract: newest job <id> is S` のように理由を表示する。
  循環に含まれる場合は `dependency cycle among: ...` も表示する。
- `dependsOn` は常に「最新ジョブ」を見る。まだ一度も実行されていない定義は待機し続ける。
  最新ジョブが失敗している場合も、既定では成功するまで待つ。`onDependencyFailure: fail`
  を指定すると、猶予後に子を 125 で終局する。
- 失敗した親は自動再実行されない。親を修正して再実行するか、子をキャンセルする。
  `after` の連鎖は、依存理由で 125 になったジョブを `after` する子が
  `onDependencyFailure: fail` のとき、次のスキャンで同じく 125 になる。
- `after` はジョブ ID を直接指定する。定義を再投入すると ID が変わるため、通常は
  `dependsOn` を使う。
- `service: true` の親は `R` になった時点で辺を満たす（health check はしない）。
  `S` は満たさず、終了して非0なら失敗辺になる。
- `array.barrier: true` の配列を親にすると、最新要素だけでなく全要素の成功を待つ。
  既定 `false` は最新要素のみで、古い要素の失敗は `array_partial` の警告に留める。
- 依存は dequeue 時に評価する。条件待ちのジョブは実行スロットを消費しない。

ワークフローを組むときの指針:

1. 親は `jobqtop submit --def-id <id>` で投入し、`dependsOn` の参照先を固定する。
   `--def-id` を忘れると `definition_id` が空になり、子から親が見えない。
2. 通常の前後関係は `dependsOn`、特定の実行だけに後続を紐づける場合は `after` を使う。
   `after` は ID が変わると追従しないため、再投入をまたぐワークフローには向かない。
3. 失敗をどこまで伝播させるかを先に決める。監視して手で直すなら `wait`、子も止めるなら
   `onDependencyFailure: fail`。待ちっぱなしを避けるなら `dependencyTimeoutSeconds` を置く。
4. 配列の全要素を合流点にするなら `array.barrier: true` を配列定義に付ける。
   既定の最新要素のみでは、古い要素の失敗は警告に留まる。
5. `jobqtop deps` で全体、`jobqtop explain <id>` で個別の待機理由を確認する。
   `Q!` は依存待ち、監査の `dependency_stuck` / `dependency_cycle` は検出の記録である。

投入時の検査（0.16.0）:

- `after` の ID は実在するジョブでなければならない。未来の ID や削除済みの ID は拒否する。
  親が `A` で `exit_status!=0`、または `E` の場合は拒否する。意図的に待つ場合は
  `jobqtop submit --allow-dead-deps` を使う。
- 定義グラフの `dependsOn` が循環する場合は拒否する。自己依存は「前回実行の直列化」として
  許すが、同一定義の先行ジョブがない初回と、`array` の自己依存は拒否する。
- ある定義を `dependsOn` している定義が存在する場合、その親を `--def-id` なしで投入すると
  拒否する。親のジョブが `definition_id=NULL` になり、子から永久に見えなくなるためである。

実行時の診断と自動対処（0.16.0/0.17.0）:

- jobqd は `--dep-scan-interval`（既定 5 秒）ごとに待機グラフを診断する。
  `jobqtop deps` は待機中のジョブを理由・`ACTION`・`TIMEOUT` 付きで一覧し、循環を表示する。
  監査ログには `dependency_stuck` と `dependency_cycle` が一度だけ記録され、
  metrics には `jobque_dependency_waiting` / `jobque_dependency_stuck{reason=...}` /
  `jobque_dependency_cycles` が出る。
- `after` の対象ジョブが削除され、永久に満たせなくなった場合は、
  `--dep-grace-seconds`（既定 30 秒）の猶予後に子を `A`・`exit_status=125` で終局し、
  `dependency_failed` を監査・通知する。診断だけ行う場合は `--no-dep-auto-fail` を付ける。
- 循環は既定で fail-all。猶予後に SCC 内の全 `Q` ジョブを `A`・125 にする。
  `--no-dep-auto-fail` で診断のみにできる。
- `spec.dependencyTimeoutSeconds` を超えた待機は `A`・124。0 は無制限（既定）。
- `spec.onDependencyFailure: fail` は失敗親（`A` 非0・`E`）や barrier の失敗要素を
  猶予後に `A`・125 にする。既定 `wait` は診断のみ。削除された `after` は常に 125。
- `after` の子が 125 になったジョブを `after` し、自身も `onDependencyFailure: fail` なら、
  連鎖して 125 になる。`wait` の子は Q に留まる。
- キャンセルは `A`・`exit_status=130`・監査 action `cancel` で終局する。`E` はクラッシュ
  復旧専用で、jobqd の再起動時に `Q` へ戻るため、キャンセルには使わない。0.15 以前の
  `E` + 監査 action `kill` は起動時に `A`・130 へ移行する。
- `jobqtop` の削除と rerun は、待機中の子が参照している親を保護する。削除は
  `delete blocked: ...`、成功済み親の rerun は `rerun blocked: ...` で拒否される。
- TUI は依存で止まっているジョブの状態を `Q!` のように `!` 付きで表示し、ヘッダに
  `N stuck` を出す。`Q!` は実行待ちだが依存が未充足、という意味である。

#### 5.3.8 再試行とステップ再開

一時的な失敗だけを、完了済みステップを繰り返さずに再試行する。

- 一時エラーは `E` → `T` → `Q` と遷移し、`spec.retryLimit` 回まで再試行する。
  再試行間隔は指数バックオフである。
- ステップが成功するたびに `resume_step` を次の index へ進める。一時エラーで `T` へ
  移るときは、失敗したステップの index を `resume_step` に保存し、scratch を保持する。
  再試行はその index から始めるため、完了済みステップは再実行されない。
- 例: 3 ステップのジョブで 2 番目が timeout し、`retryLimit: 1` なら、再試行は
  2 番目から実行する。1 番目は再実行しない。
- 非ゼロ終了は恒久失敗として扱い、`retryLimit` の対象外である（再試行しない）。
- 完了または恒久失敗で scratch を削除する。計算途中の状態保存（アプリケーション固有の
  チェックポイント）は定義側で実装する。
- lease はワーカの生存確認で、実行中のジョブは service / 非 service を問わず 30 秒ごとに
  更新される。実行時間の上限は `spec.maxRuntimeSeconds`（ジョブ全体、試行ごと）と
  `spec.timeoutSeconds`（ステップごと）で決める。どちらも省略すると無期限である。

#### 5.3.9 secret（steps[].secrets）

パスワードや API キーを YAML や DB に書かず、実行時だけ環境変数として渡す。

1. secret ディレクトリを 0700 で作る。
2. 値ごとにファイルを 0600 で置く。ファイル名が参照名になる。
3. jobqd に `--secrets-dir` を渡す。
4. YAML のステップに `secrets` を書く。

```sh
install -d -m 700 ~/.config/jobque/secrets
printf '%s' "$API_TOKEN" > ~/.config/jobque/secrets/api_token
chmod 600 ~/.config/jobque/secrets/api_token
jobqd ... --secrets-dir ~/.config/jobque/secrets
```

```yaml
spec:
  steps:
    - name: call
      image: alpine:3.20
      secrets:
        API_TOKEN: api_token
      command: ["/bin/sh", "-c", "test -n \"$API_TOKEN\""]
```

- `secrets` は環境変数名 → ファイル名のマップで、最大 32 件。キーは `environment` と
  同じ規則で、`JOBQUE_` 接頭辞は使えない。
- HTTP API 経由で投入する場合、`submit` トークンはトークン JSON の `secrets` 配列に
  列挙された参照名しか使えない。列挙がないトークンは secret を参照できない（403）。
  `admin` は制限されない。
- ファイルは通常ファイルのみ（symlink 不可）、group/world 読み取り不可、64 KiB 以下、
  UTF-8。ディレクトリは 0700 の実ディレクトリ。
- 値は `jobs.steps` / `jobs.environment` / `audit_log` に保存しない。docker ランナーでは
  `docker run -e KEY` の形でキー名だけを argv に置き、値は docker CLI の環境変数で渡す
  （`ps` に値が出ない）。未設定・欠落はステップ開始前の恒久失敗になる。
- Vault / SOPS などは、外部エージェントがこのディレクトリへファイルを書き出す形で
  連携する。

### 5.4 定義を検証して投入する

やりたいこと: YAML を DB に登録せずに検証し、問題なければジョブを投入する。
同じ操作を TUI で行う場合は `c` の制御パネルから `1` explain / `2` dry-run を選ぶ。
サブコマンドの前後に `--db` などの全体オプションを置ける。

```sh
# 1. 検証（INSERT しない）
jobqtop --allowed-root ~/srv/jobque explain --dry-run ~/.config/jobque/defs/nightly.yaml
# 成功例: "valid: yes" / "class: batch" / "queued in class: 0" / "db unchanged: no INSERT was performed"

# 2. 投入
jobqtop --allowed-root ~/srv/jobque submit ~/.config/jobque/defs/nightly.yaml
# 成功例: "submitted: <job-id>"。--def-id で定義 ID を明示できる

# 3. 一覧で確認
jobqtop list
jobqtop list --state Q --class batch

# 4. 理由を確認
jobqtop explain <job-id>
```

`dry-run` サブコマンドは `explain --dry-run` の互換エイリアスである。
`jobqtop` の `--db` / `--socket` / `--allowed-root` は jobqd と同じ値を使う。
jobqd を既定値で起動している場合は省略できる。

結果の見方:
- `explain --dry-run` は `valid: yes` と `db unchanged: no INSERT was performed` を確認する。コンテナが起動するか、イメージが pull できるかまでは保証しない。
- `submit` は `submitted: <job-id>` を返し、投入した時点で実行を開始する。クラスの空きやリソース次第で `Q` に滞留する。
- `list` で状態、`explain` で待ち理由や失敗理由を確認する。
- 定義の書き方は §5.3、完全な最小例は §5.1 を参照。

### 5.5 イメージ許可リストを操作する

やりたいこと: unit ファイルや jobqd の起動引数を編集せず、その場で実行可能イメージを
追加・削除する。これは管理者向けの操作で、許可リストを広げると投入できる定義も増える。

```sh
# 一覧（ユーザー追加分のみ表示）
jobqtop image list

# 追加（docker 参照そのまま。タグなしは :latest に正規化）
jobqtop image add ubuntu:22.04
jobqtop image add alpine:3.21

# 削除
jobqtop image remove ubuntu:22.04
```

| コマンド | 動作 |
| --- | --- |
| `jobqtop image list` | `allowed_images` テーブルの内容を表示。空なら「none」 |
| `jobqtop image add <image>` | 許可リストへ追加。既に登録済みなら「already present」 |
| `jobqtop image remove <image>` | 削除。未登録なら「not present」 |

- 追加・削除は jobqd と同じ DB に書き込まれ、ジョブ実行のたびに再読込されるため、
  デーモンの再起動は不要で、投入直後から有効である。
- 追加内容は `audit_log` に `image_add` / `image_remove` として記録される。
- 追加する値は Docker イメージ参照として検証される（`-` 始まり・空白・シェルメタ文字は
  拒否）。許可リストのワイルドカード `repo:*`（任意タグ）も使えるが、ダイジェストに
  ワイルドカードは付けられない。
- この方法で削除できるのはユーザー追加分だけ。起動時フラグ
  （`--allowed-image` / `--image-allowlist`）で許可したイメージは jobqd の
  再起動設定を変えないと外れない。
- `jobqtop` の `submit` / `explain --dry-run` / TUI からの投入も同じリストで検証する。
  最終判定は jobqd 実行時のポリシー（起動時フラグ + ユーザー追加分）であり、
  `--image-allowlist FILE` や `--allowed-image` を付けた daemon ではそれに追加される形で
  適用される。ユーザー追加分を無効化したい運用は、jobqd と jobqtop の両方に
  `--no-user-images` を渡す。

目的別にどのイメージを許可し、それぞれで何ができるかは `docs/イメージ別ジョブガイド.md`
にまとめてある。科学技術計算、AI/ML、ビルド基盤、Web 開発（TypeScript / Node.js）、
GUI、最適化の 20 イメージについて、できる仕事、batch と service の使い分け、
`resources` / `ports` の指定、非 root 実行や GPU の注意を記載している。

### 5.6 定期ジョブを設定する

やりたいこと: 定義に周期を与え、指定時刻に自動投入する。CLI サブコマンドはなく、
TUI の F10 で設定する。YAML の `spec.schedule` を直接編集してもよい
（`docs/job設定方法説明書.md` §6）。

1. `jobqtop` を起動し `F10` で定義管理画面を開く。
2. 対象定義を選び `s` を押す。プロンプトに次の形式で入力する。
   `daily 22:00 Asia/Tokyo` / `weekly Mon,Fri 09:00 Asia/Tokyo` /
   `monthly 1,15 08:00 Asia/Tokyo`。タイムゾーン省略時はローカル。`s` は既存の
   `spec.schedule` ブロックを置換し、再スキャン後も `p` の停止状態は保持される。
3. `v` で再検証、`p` で pause/resume、`Enter` で手動投入、`d` で削除（`y/N` 確認、
   生成済みジョブは残る）。`Enter` の投入が成功すると定義画面を閉じてメインのジョブ一覧へ
   戻る。`v` / `Enter` / `s` はいずれもカタログの YAML ファイルを
   直接読み直すため、外部編集後に `r` を待たずに現在の内容で動作する。
4. 実行ジョブの環境変数 `JOBQUE_SCHEDULE_RUN` とジョブの状態で発効を確認する。

定義管理画面のキー: 矢印 / PgUp / PgDn / Home / End / マウスホイールで定義を選択、
`a` 追加、`e` 編集、`d` 削除（手順は §5.7.2）、`Enter` 手動 submit（成功時はメイン一覧へ戻る）、
`s` 定期設定、`p` 停止／再開、
`v` 検証、`r` 再スキャン、`Esc` / `q` メインへ戻る。メイン画面のキーは定義画面には
反映されない（例: 定義画面の `p` は描画停止ではなくスケジュールの停止）。

発効ポリシーは `skip`（実行中なら発効しない）/ `queue`（`SCHED_OVERLAP` 保持で投入）/
`allow`（並行投入）。再スキャンは `enabled` / `status` を上書きしないため、
`p` で止めた定期ジョブは再スキャン後も停止したままになる。

`-f PATH` 付きで起動した場合の F10 は、その YAML を直接検証・投入するクイック投入になる。

### 5.7 TUI の画面と操作

#### 5.7.1 画面の見方

`jobqtop` は 4 行のヘッダ、ジョブ一覧、ステータス行、F キー凡例で構成される。
以下は概念図である。列幅と文言は端末幅で変わる。各行は端末幅（最終行は幅-1）に
切り詰めて書くため、行が折り返して隣の行を上書きすることはない。端末が小さい場合は
右端の項目や下の行が省略されるが、上端の 4 行ヘッダは残る。

```
+--------------------------------------------------------------+
| status: connected  daemon: running  updated 12:34:56         | 0 全体状態
| CPU  12%  MEM  34%  SLOTS batch 2/4 urgent 0/2 low 0/2 ...   | 1 資源
| batch [####....] 2/4  urgent [##......] 0/2  low ...         | 2 クラスゲージ
| [batch]  urgent  low  gpu                                    | 3 クラスタブ
+--------------------------------------------------------------+
| ID                CLASS   STATE  PRIO  OWNER   AGE   ...     |
| 42.jobque.local   batch   R       0   alice   1m    ...      |
| 43.jobque.local   batch   Q       0   bob     10s   ...      |
+--------------------------------------------------------------+
| status line: drawing paused / attach: ... / error: ...       |
| F2 Queues  F3 Search  F4 Filter  F6 Sort  F9 Actions         |
| F10 Defs   F12 Detail                                        |
+--------------------------------------------------------------+
```

| 状態 | 意味 | 画面での見え方 |
| --- | --- | --- |
| `Q` | 待ち | 一覧の状態列に `Q`。クラスの空きを待つ |
| `H` | 保持 | 一覧の状態列に `H`。F9 の解除で `Q` へ |
| `W` | 遅延 | 一覧の状態列に `W`。`executionTime` の到来待ち |
| `R` | 実行中 | 一覧の状態列に `R`。service は attach できる |
| `S` | 中断 | 一覧の状態列に `S` |
| `E` | 終了処理中 | 一覧の状態列に `E` |
| `T` | リトライ待ち | 一覧の状態列に `T`。指数バックオフで `Q` へ |
| `C` | 完了 | 一覧の状態列に `C`。完了時に自動で `A` へ遷移する |
| `A` | アーカイブ | 履歴・監査で参照する |

ジョブ ID は `<連番>.jobque.local`。先頭の数字が投入順の目安になる。
状態は一覧の状態列、デーモンの生死はヘッダ 0 行目、操作の結果はステータス行で確認する。
`F12` / `l` で詳細画面を開くと、ログ末尾 20 行、状態遷移、エンドポイント、HTTP プローブを確認できる。

#### 5.7.2 操作キー

```sh
jobqtop   # --db / --socket / --catalog-dir / --allowed-root は既定値で動く
# --allowed-root の既定は ~/srv/jobque。jobqd が別ルートなら同じ値を明示する
# 参照専用: --readonly / -d 10 (描画間隔) / -C (カラー無効)
```

| やりたいこと | 操作 | 結果の見方 |
| --- | --- | --- |
| 一覧を見る | 起動直後 | ヘッダとクラス別のジョブ行。`Q` / `R` / `S` / `E` / `T` / `C` / `A` を確認 |
| クラスを切り替える | `Tab` / `Shift-Tab` / `1`〜`9` | ヘッダのクラス名が変わる |
| 検索する | `F3` または `f` → 文字列 → `Enter`。次候補は `F3` / `f` で進み、`F`（大文字）で前候補へ戻る | 該当行へカーソルが移動 |
| 絞り込む | `F4` → `state=Q,R owner=alice class=batch` | 条件に一致する行だけ表示 |
| ソートする | `F6`、優先度は `P`、メモリは `M`、時刻は `T`、反転は `I` | 列見出しのソート表示が変わる |
| 優先度を変える | `F7` / `]` で +1、`F8` / `[` で -1 | 優先度列が更新される |
| ジョブを操作する | `F9` → 数字キー 1〜8 または `j`/`k` + `Enter` | 状態が `H` / `Q` / `S` などへ変わる。削除は一覧から消える |
| 詳細を見る | `F12` / `l` | ログ末尾 20 行・状態遷移・エンドポイント・HTTP プローブ。実行中ジョブは `a`/`A` で全画面 attach（§5.7.3） |
| コンテナに attach | `F12` / `l` で詳細画面を開き、`a` / `A` | ターミナルを docker attach に譲る。詳細は §5.7.3 |
| 旧 jobqctl の操作 | `c` → 数字 1〜7 | 制御パネルで explain / dry-run / backup / restore / history / queues を実行 |
| クラス設定 | `F2` / `S` → `a` 追加、`c`/`Enter` 編集、`w` 重み編集、`d` 削除 | `jobqtop queues` と同じ値が表示される。値はプロンプト確定時に保存 |
| 描画を止める／再描画 | `p` / `r` | ステータス行に `drawing paused` / 更新時刻 |
| 定義を追加・編集・削除する | `F10` → `a` / `e` / `d` | 追加・編集はエディタが開く。削除は `y/N` 確認（手順は下記） |
| 終了 | `q` / `Q`（メイン画面のみ） | プロセスが終了 |

F10 の定義管理画面では、カタログの YAML を追加・編集・削除できる。

- 追加: `a` を押し、新規の定義 ID を入力する。`<catalog-dir>/<id>.yaml` に alpine の
  テンプレートが作られ、`$EDITOR`（未設定なら `vi`）が開く。既存 ID は拒否される。
- 編集: 一覧で定義を選び `e` を押す。jobqtop は画面を一時的にエディタへ譲り、
  `$EDITOR`（未設定なら `vi`）で YAML を開く。エディタを終了すると TUI に戻り、
  カタログの再スキャンと検証が自動で走る。結果は `Definition valid (<id>)` または
  `Validation error: ...` としてステータス行に出る。
- 削除: 定義を選び `d` を押し、`y/N` で確認する。カタログの YAML と定義行が消える。
  生成済みのジョブは残る。
- `--readonly` では追加・編集・削除は拒否される。
- 保存後の再スキャンは自動なので、編集の反映に `r` は不要である。`r` は外部で
  ファイルを編集したときの手動再スキャン、`v` は再スキャンせず検証だけを行う。

F9 メニュー: `1` 保持 / `2` 解除 / `3` 再実行 / `4` 削除 / `5` 中断 /
`6` 再開 / `7` 終了 / `8` アレイ失敗 index 再実行。削除と終了は `y/N` 確認あり。
詳細画面では `l` ログ、`t` 状態遷移、`Tab` 切替、`j`/`k` スクロール、`End` 末尾追従。

制御パネルは `j`/`k` で項目を選び `Enter`、または数字キー 1〜7 で直接実行する。
1 explain（選択中ジョブ ID を事前入力）/ 2 dry-run（選択中定義の YAML パス）/
3 backup（空なら既定パス）/ 4 restore（パス入力後 `y/N`、daemon 停止が必要）/
5 ジョブ履歴 / 6 定義履歴 / 7 キュー一覧。結果は output 欄に表示され、
`--readonly` では backup / restore に加えて、submit と image add / remove も拒否する。復元後は表示を再読込する。

#### 5.7.3 docker attach（コンテナへの対話的操作）

実行中（`R`）のジョブのコンテナに、ターミナルを切り替えて対話操作できる。`F12` / `l` で
詳細画面を開き、`a` / `A` を押すと jobqtop が画面を譲り、`docker attach` がそのターミナルの
標準入力・標準出力を直接使う。コンテナ内のシェル・REPL・TUI をそのまま表示・操作でき、
`Ctrl-P Ctrl-Q`（docker の detach シーケンス）で元の jobqtop 画面に戻る。ジョブは停止せず
継続する。コンテナが終了した場合も自動で jobqtop に戻る。

attach できるのは状態 `R` かつ container_id を持つジョブ（service ジョブ）だけである。

操作キー:

| キー | 動作 |
| --- | --- |
| `a` / `A` | 選択中の実行中ジョブに全画面 attach（コンテナ未設定・非実行中はエラー表示） |
| `Ctrl-P` `Ctrl-Q` | attach を detach して jobqtop に戻る（docker の detach キー。ジョブは継続） |
| `Tab` / `Shift-Tab` | パネル切替（ログ末尾 0 ⇄ 状態遷移 1） |
| `j` / `k` | パネルのスクロール（1 行ずつ） |
| `End` | 出力末尾への追従（follow） |
| `l` | 詳細パネルをログ末尾（パネル 0）に戻す |
| `t` | 詳細パネルを状態遷移（パネル 1）に戻す |
| `Esc` | 詳細画面からメイン画面へ戻る（attach 中は docker 側が入力を受け取る） |

仕組み: jobqtop は代替画面・マウスキャプチャを解除して端末を `docker attach` に渡し、
子プロセスが終了するまで待つ。戻ると raw モード・代替画面・マウスを復元し、ジョブ一覧を
再取得して再描画する。attach 中の出力は jobqtop のメモリには保存しない
（残したい出力はジョブの `output` / dsn を使う）。`JOBQUE_DOCKER` で docker CLI のパスを
差し替えられる。

セキュリティ:
- `docker` が PATH に無い、起動権限が無い場合は attach に失敗し、ステータス行に理由を表示する。
- イメージ許可リスト・root 起動拒否・ローカルランナー明示オプトインは `docs/security_review.md` の方針に準拠する。

### 5.8 履歴・バックアップ・復元

```sh
jobqtop history <job-id>             # ジョブの状態遷移
jobqtop history --def nightly-report # 定義単位の履歴
jobqtop queues                       # クラスと上限
jobqtop backup                       # <path>.sha256 サイドカを同時に生成
jobqtop restore /path/to/backup.db   # jobqd 停止後に実行
```

restore は次の検査をすべて通過しないと拒否する。バックアップと `.sha256` は必ずペアで移動・コピーする。

| 検査 | 内容 |
| --- | --- |
| jobqd が停止している | UDS の `STATUS` が `OK running` なら、DB を開く前に拒否する。 |
| バックアップが通常ファイル | シンボリックリンクは開かない（`O_NOFOLLOW`）。 |
| サイドカが存在する | `<path>.sha256` が無ければ拒否する。サイドカもシンボリックリンク不可。 |
| SHA-256 が一致する | サイドカの 16 進 64 文字と、バックアップを読み直したダイジェストを比較する。 |
| jobque の DB である | `jobs` / `queues` / `job_definitions` の 3 テーブルを読めることを確認する。 |
| 復元後の行数が一致する | 検証したファイルと同じ fd からコピーし、コピー後の 3 テーブルの件数を比較する。 |

**バックアップの仕組み**

- `jobqtop backup [path]` はコピー前に `PRAGMA wal_checkpoint(TRUNCATE)` を実行し、WAL の内容を DB 本体へ書き戻す。WAL に残った更新を取りこぼさない。
- コピーは同じディレクトリの一時ファイルへ行い、fsync、0600 への chmod、元 DB と同じ所有者への chown の後に rename する。書きかけのファイルがバックアップ名で見えることはない。
- 保存先を省略すると `<DB のディレクトリ>/backups/jobque-<UTC 時刻>.db`（例: `jobque-2026-12-10T06-52-58Z.db`）。
- コピー後に SHA-256 を計算し、`<path>.sha256`（0600、16 進 64 文字 1 行）をアトミックに作る。

復元の手順:

1. jobqd を停止する。

```sh
systemctl --user stop jobqd
systemctl --user show -p ActiveState jobqd.service     # inactive を確認
```

systemd を使わず直接起動している場合は、jobqd プロセスを停止してから実行する。

2. バックアップと `.sha256` がペアで存在することを確認する。

3. 復元する。

```sh
jobqtop restore /path/to/backup.db
```

4. 起動して状態を確認する。

```sh
systemctl --user start jobqd
systemctl --user show -p ActiveState -p StatusText jobqd.service
jobqtop list
```

同じ操作は TUI の制御パネル（3 backup / 4 restore / 5 ジョブ履歴 / 6 定義履歴 /
7 キュー一覧）からも実行でき、CLI と共通の `src/control.rs` を使う。

**監査ログの保持**

- jobqd は起動時と、その後 24 時間ごとに `audit_log` を整理する。
- `--audit-days`（既定 90）より古い行を削除する。判定は `at` の時刻（UTC）で行う。
- 日数に関係なく、新しい 100 万行だけを残す。
- `--audit-days 0` を指定すると日数による削除を止める（100 万行の上限は有効）。
- `jobqtop history` の表示は最大 1000 行。

### 5.9 トラブルシューティング

| 症状 | 確認 | 原因・対処 |
| --- | --- | --- |
| ジョブが `Q` のまま動かない | `jobqtop explain <id>` | 保持、`max_concurrent`、リソース、上位優先度、WRR カーソル、依存待ち（§5.3.7）、owner クォータ（§5.2.3）の理由を表示 |
| 定義が拒否される | `explain --dry-run` | キーパス付きエラー。`executionTime` と `schedule` の併用不可など |
| 出力ファイルが無い | F12 の解決済み実パス | DSN（§5.3.1）は allowed-root 配下の論理名。`.jobque` は予約 |
| F12 に `open /out/...: No such file` と出る | jobqtop の起動引数 | `--allowed-root` の既定は `~/srv/jobque`。jobqd が別のルートなら同じ値を明示する。論理パスは root 配下に解決される |
| 常駐サービスに接続できない | 定義の `ports` と `network` | `ports` 指定時は `network: bridge` 必須。`0.0.0.0` は `--allow-public-ports` 必要 |
| `run` に image を書いたら UID や隔離が変わった | §5.3.3 と §5.3.4 | 完全な行は profile と隔離フラグを外す。イメージの USER で動くのが意図した動作か確認する |
| コンテナが `Permission denied` / `operation not permitted` で落ちる | `docker run` の実引数、UID、profile | `--cap-drop ALL` や `--user`、名前付きボリュームの所有者が原因。profile / 完全な行 / §5.3.5 を確認する |
| ジョブが `max runtime exceeded` / `timeout exceeded` で止まる | `audit_log` の detail、F12 の `limits:` 行 | 定義した上限に達した。`maxRuntimeSeconds`（ジョブ全体）か `timeoutSeconds`（ステップ）を増やすか、処理を `array` で分割する |
| デーモン再起動後に R/S ジョブが残る／再実行される | `audit_log` の detail、`jobqtop explain <id>` | docker ランナー: 起動時にコンテナを停止し、attempt を進めて Q に戻す（再実行）。ローカルランナー: 旧子プロセスを安全に停止できないため、二重実行を避けて A/-1 でアーカイブする。setup エラーは fail として記録される |
| `run` の `-it` でログの改行が `\r\n` になる | ジョブのログ | pty 経由のため。`grep` で確認する（§5.3.4） |
| デーモン状態が古い | TUI ヘッダ | `daemon_heartbeat` が 15 秒超で `stale` 表示 |
| jobqd が起動しない | 実行 UID と DB 所有者 | UID 不一致、root 起動（`--allow-root` 必要）、local runner ゲート |
| TUI のキーが効かない | 端末エミュレータのキー割当 | 機能キーが端末側で消費される場合は ASCII キーを使う。制御パネルは `c` |
| F11 でウィンドウが全画面になる | Windows Terminal の既定バインド | F11 は `toggleFullscreen` なので jobqtop では割り当てない。使いたい場合は `settings.json` の `actions` に `{ "keys": "f11", "command": null }` を追加して既定を解除する（旧形式は `keybindings` の `{ "id": null, "keys": "f11" }`）。編集前に `.bak` を取り、新しいタブで確認 |

## 6. 構成（付録 A: 開発者向け）

実装の詳細は `docs/実装仕様.md` を参照する。

### 6.1 成果物

| 成果物 | 役割 |
| --- | --- |
| `jobque_core` (`src/lib.rs`) | model / docker_run / util / db / yaml / schedule / submit / sched / deps / exec / catalog / uds / http / notify / metrics / inspect / config / control / policy |
| `jqinit` | DB スキーマと既定 4 クラスの初期化 |
| `jobqd` | ポーリング、WRR ディスパッチ、ワーカ、定期発効、UDS/HTTP サーバ、通知、メトリクス |
| `jobqtop` | crossterm 製 TUI と旧 `jobqctl` の全サブコマンド。`c` の制御パネルから同じ操作を実行 |

依存クレート: `rusqlite` (bundled) / `serde` / `serde_yaml` / `serde_json` /
`chrono` + `chrono-tz` / `clap` / `crossterm` / `sha2` / `signal-hook` / `libc` / `parking_lot`。

### 6.2 データと制御

| 項目 | 内容 |
| --- | --- |
| `jobs` | 46 列。基本列に `output_path` / `error_path` / `join_mode` / `service` / `resume_step` / `deps` / `max_runtime_seconds` / `dependency_timeout_seconds` / `on_dependency_failure` / `array_count` / `array_barrier` を追加 |
| ビュー | `v_class_utilization` / `v_wait_time` / `v_job_timeline` |
| 監査 | `audit_log` は既定 90 日、最大 100 万行、参照は `LIMIT 1000` |
| UDS コマンド | `PING` / `STATUS` / `WAKE` / `KILL` / `PAUSE` / `RESUME` / `PRIO` |
| 優先度 | `PRIO` は正の引き上げのみ DB 所有者または `--admin-uid` を要求。負の引き下げは認可済みピアなら可。-1000..1000 |
| 実効優先度 | `priority + min(5, max(0, wait_seconds / 60))` |
| WRR | `queues.weight` 回連続で同じクラスから取得してからカーソルを進める |

### 6.3 既知の制約

- 標準入力の対話を前提とするバッチジョブ、大容量共有メモリ、外部 GUI は対象外（service の attach は §5.7.3）。
- リソース容量はノード固定の推定値（CPU≤64 / GPU≤16、メモリは追跡のみ）。
  設定可能なワーカープールは持たない。
- 再試行は失敗ステップから再開する（§5.3.8）が、アプリケーション固有のチェックポイント
  （計算途中の状態保存）は定義側で実装する。長時間ジョブは `spec.array` で分割する。
- 実行時間の上限は既定で無制限（`spec.maxRuntimeSeconds` / `spec.timeoutSeconds` を省略した場合）。
  暴走したジョブはクラスの同時実行枠を占有し続けるため、長時間ジョブには上限を設定する。
  lease（120 秒）はワーカ生存の確認であり、実行中のジョブは 30 秒ごとに更新される。
- 仕様側で未実装と決定済みの P9（drain 中の手動投入拒否）と P11（Shift-F11）は存在しない。

## 7. 構造図（付録 B: 開発者向け）

### 7.1 全体の流れ

```
  [定義 YAML: ~/.config/jobque/defs/*.yaml]
              |
              | rescan (jobqd 起動時 / F10 の r)
              v
      +--------------------+
      | catalog.rs         | --> job_definitions / schedules
      +--------------------+
              | 定期発効 / jobqtop submit / F10 Enter
              v
      +--------------------+       +--------------------+
      | jobqtop (CLI)      |------>| jobs / audit_log   |<---- jqinit (初期化)
      +--------------------+       | SQLite (0600)      |
      | http.rs (API)      |------>|                    |
      +--------------------+       +--------------------+
              | UDS 制御 / HTTP API         ^
              v                            | dequeue_one (BEGIN IMMEDIATE)
      +--------------------+                v
      | jobqtop (TUI)      |       +--------------------+
      | crossterm          |       | jobqd              |
      +--------------------+       | sched.rs: WRR/エージング|
              |                    | schedule.rs: 発効   |
              | SO_PEERCRED        +---------+----------+
              +------------------------------+
                      uds.rs                  | run_job
                                              v
                                   +--------------------+
                                   | exec.rs            |
                                   | Docker / local     |
                                   +---------+----------+
                                             |
                        +--------------------+--------------------+
                        v                    v                    v
                  scratch (0700)      logs / dsn (0600)     metrics.prom
                  <allowed-root>/.jobque/                  metrics.rs
```

### 7.2 モジュール構成

```
jobque/                          Cargo.toml (package: jobque, lib: jobque_core)
|
+-- src/
|   +-- lib.rs                   pub mod: model, docker_run, util, db, yaml, schedule,
|   |                                    submit, sched, deps, exec, catalog, uds,
|   |                                    metrics, notify, http, inspect, config,
|   |                                    control, policy
|   +-- model.rs                 共有型・状態コード・既定パス・バージョン
|   +-- util.rs                  パス正規化・検証・原子書き込み
|   +-- docker_run.rs            docker run 行のトークン化・危険フラグ検査
|   +-- db.rs                    SQLite / トランザクション / 監査 / スキーマ
|   +-- yaml.rs                  スキーマ検証 / extends ディープマージ
|   +-- schedule.rs              周期系列 / DST 規則 / 発効
|   +-- submit.rs                投入・アレイ展開
|   +-- sched.rs                 WRR / エージング / fill / dequeue / explain
|   +-- deps.rs                  依存辺の評価 / 待機グラフ診断 / 自動終局
|   +-- exec.rs                  Docker/local 実行 / lease / retry / 復帰
|   +-- catalog.rs               定義カタログ同期 / 定期サブミット
|   +-- uds.rs                   SO_PEERCRED 認証 / 制御コマンド
|   +-- http.rs                  HTTP API / Bearer トークン / ロール
|   +-- notify.rs                webhook / sendmail 通知
|   +-- metrics.rs               Prometheus 形式メトリクス
|   +-- inspect.rs               explain / 履歴の共通判定
|   +-- config.rs                3 バイナリ共通の CLI パーサ（jobqtop は制御サブコマンドも保持）
|   +-- control.rs               旧 jobqctl の制御操作（CLI と TUI の共有）
|   +-- policy.rs                実行時・投入時のセキュリティポリシー
|   +-- bin/
|       +-- jqinit.rs            初期化
|       +-- jobqd.rs             デーモン
|       +-- jobqtop.rs           TUI（`c` 制御パネル）＋制御 CLI サブコマンド
+-- systemd/jobqd.service        make install がプレースホルダを置換
+-- tests/                       e2e*.sh, security_e2e.sh, tui_*_pty.py
+-- docs/
|   +-- 実装仕様.md              現行動作の唯一の仕様
|   +-- security_review.md       脅威モデルと対応
|   +-- jobque使用手引書.md      この文書
+-- Makefile                     build / install / uninstall / upgrade / test
```

### 7.3 起動から完了まで

```
  jqinit --> jobqd 起動 --> カタログ rescan
                              |
                              v
                    W / T --> Q (ポーリングで発効)
                              |
                              v
                    dequeue_one --> R (lease 設定)
                              |
               +----------------+----------------+
               v                v                v
            正常終了        一時エラー       恒久エラー
               |          E --> T --> Q         |
               v          (指数バックオフ)       v
               C --> A       再試行              A
                              |
                              +--> 経路を問わず audit_log に記録
```

---

検証: この文書の CLI オプションは `target/debug/<binary> --help` の実出力と、
初期化・キュー一覧・`explain --dry-run`・backup はステージング DB での実実行と一致を確認済み。
TUI キーは `src/bin/jobqtop.rs` の `handle_key()` と `tests/tui_pty.py` /
`tests/tui_control_pty.py` / `tests/tui_defs_pty.py` / `tests/tui_header_pty.py` を根拠に記載した。制御サブコマンドの出力は実 DB で
`submit` / `list` / `explain` / `history` / `queues` / `deps` / `dry-run` / `backup` /
`restore` を実行して確認済み。§5.3.3 の run の 3 例は `explain --dry-run` と
捨てデーモンでの実行（コンテナ UID と出力）で確認済み。
