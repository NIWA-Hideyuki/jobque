# jobque ジョブ定義 YAML 設定方法

| 項目 | 内容 |
| --- | --- |
| 文書名 | jobque ジョブ定義 YAML 設定方法 |
| バージョン | 0.17.1（`src/model.rs` の `VERSION` と一致） |
| 作成日 / 改訂 | 2026-12-05 / 2026-12-17（0.17.1 改訂、レビュー修正を反映） |
| ステータス | 現行（実装済み動作に基づく） |
| 対象 | 単一ホストで動く jobque 0.17.1（`jobqd` / `jobqtop`） |
| 関連資料 | `docs/実装仕様.md` §3、`docs/jobque使用手引書.md` §5.3、`docs/イメージ別ジョブガイド.md`、`examples/defs/` |

この文書は、ジョブ定義 YAML の書き方を、実務で迷いやすい点（パスの意味、検証と投入の違い、データの受け渡し、例の意図）を軸にまとめたものです。検証の厳密な順序や内部実装は `docs/実装仕様.md` §3 を参照してください。動作確認済みの定義は `examples/defs/` にあります。

> 重要: この文書は jobque 0.17.1 の現行実装に合わせています。バージョンが変わったら、制限値とエラーメッセージを実装で確認してください。

## 1. DSN（Data Source Name）と論理パス（最初に読む）

**DSN（Data Source Name）** は jobque では「データの置き場所」を表す論理パスで、データベースの接続文字列ではありません。`inputs` / `outputs` の `dsn`、ジョブの `output` / `error` に書きます。`dsn`、`output`、`error` は「ホストの絶対パス」ではなく、`--allowed-root` からの**論理パス**です。先頭の `/` はホストの `/` ではなく、許容ルートの配下を意味します。

例: `--allowed-root /home/ユーザ/srv/jobque` のとき:

| YAML に書く値 | 実際に使われるパス |
| --- | --- |
| `/data/hello/out.txt` | `/home/ユーザ/srv/jobque/data/hello/out.txt` |
| `data/hello/out.txt` | 同じ |
| `/data/../data/hello/out.txt` | 正規化して同じ |
| `/etc/passwd` | `/home/ユーザ/srv/jobque/etc/passwd`（ホストの `/etc/passwd` ではない） |
| `/data/../../etc/passwd` | 検証エラー（ルート外へ抜ける） |

- コンテナ内では、同じ DSN 文字列がマウント先として使われます。例: `--allowed-root ~/srv/jobque` で `dsn: /data/out.txt` なら、ホストは `~/srv/jobque/data/out.txt`、コンテナ内は `/data/out.txt` です。
- `dsn` は各入力/出力で必要です。`--allowed-root` を指定した検証では、省略すると `path is not allowed` になります。`--allowed-root` を付けない場合は検証を通過します（実行時に jobqd のルートで失敗）。
- `.jobque` を含むパスは内部予約のため、検証時も実行時も拒否します。
- `--allowed-root` を付けないと、`submit` / `dry-run` ではルート内チェックを行いません。実行は jobqd のルートで検査されるため、常に付けるのが安全です。
- `--allowed-root` には絶対パス（または `~` 展開済み）を渡してください。相対パスだと jobqd の実行時解決が `/<relative>/...` 扱いになり、検証と実行でルートがずれます。dsn を使うジョブは実行時にエラーで A になります（R のまま残りません）。
- `output` / `error` も同じ論理パスです。`join: oe` の場合は `error` は無視され、`output` に集約されます。

これ以降の例の `/data/...` は、すべてこの論理パスです。`--allowed-root` を `~/srv/jobque` にすれば、`/data/...` は `~/srv/jobque/data/...` に対応します。

## 2. 最小構成

1 ファイル = 1 ジョブ定義です。最小の定義は次のとおりです。

```yaml
apiVersion: jobque/v1
kind: Job
metadata:
  name: hello
spec:
  steps:
    - name: main
      image: alpine:latest
      command: ["/bin/sh", "-c", "echo hello > /data/hello/out.txt"]
      outputs:
        - name: out
          dsn: /data/hello/out.txt
          disp: NEW
```

各要素の意味:

- `apiVersion` は `jobque/v1`、`kind` は `Job` に完全一致させます。
- `spec.steps` は 1 つ以上必須です。各ステップは `run` を使わない場合、`image` が必須です。`command` は任意で、省略するとイメージの ENTRYPOINT / CMD がそのまま実行されます（`docker run <image>` と同じ）。
- `command` は文字列の配列です。シェルは介さないため、パイプやリダイレクトは `/bin/sh -c` で囲みます。
- `dsn` は §1 の論理パスです。この例では `--allowed-root ~/srv/jobque` の `~/srv/jobque/data/hello/out.txt` に対応します。
- `outputs` の `disp` は書き込み可にする指定です（`OLD` / `NEW` / `MOD`）。省略すると読み取り専用マウントになり、書けません。
- `class` を省略すると `batch`、`priority` は 0、`retryLimit` は 0、`timeoutSeconds` / `maxRuntimeSeconds` を省略すると実行時間の上限なしです（§13.1）。

検証して投入するまでの流れです。

```sh
export DB=~/.local/state/jobque/jobque.db
export ROOT=~/srv/jobque
export CAT=~/.config/jobque/defs

# 1. 検証（DB に INSERT しない）
jobqtop --db "$DB" --allowed-root "$ROOT" --catalog-dir "$CAT" \
  dry-run /path/to/hello.yaml
# valid: yes
# class: batch
# queued in class: 0
# db unchanged: no INSERT was performed

# 2. 投入
jobqtop --db "$DB" --allowed-root "$ROOT" \
  submit --def-id hello /path/to/hello.yaml
# submitted: 1.jobque.local

# 3. 確認
jobqtop --db "$DB" list
jobqtop --db "$DB" explain 1.jobque.local
jobqtop --db "$DB" history 1.jobque.local
```

`dry-run` は `explain --dry-run` の互換エイリアスです。どちらも検証だけで、ジョブは作りません。`submit` は投入した時点で実行を開始します（クラスの空きやリソース次第で `Q` に滞留することがあります）。

### 2.1 定義とジョブの違い

| 用語 | 内容 |
| --- | --- |
| 定義（YAML） | テンプレート。カタログに置くファイルそのもの。ジョブではありません。 |
| ジョブ | 投入ごとに作られる実体。ID は `<連番>.jobque.local`。`array` を指定すると 1 回の投入で複数ジョブになります。 |
| スケジュール | 定義に紐づく定期発火の設定。ジョブではありません。発火のたびにジョブが作られます。 |

定義をカタログに置いただけでは、`schedule` がないジョブは実行されません。`submit` か TUI の F10 から `Enter`（手動投入）が必要です。`schedule` がある定義は、再スキャンで定期実行の対象になりますが、初回は指定時刻まで動きません。

## 3. ファイルの置き場所と ID

| 項目 | 規則 |
| --- | --- |
| 置き場所 | `--catalog-dir`（既定 `~/.config/jobque/defs/`）の直下。`*.yaml` / `*.yml` のみ。サブディレクトリは対象外。 |
| 定義 ID | 拡張子を除いたファイル名（例: `nightly-report.yaml` → `nightly-report`）。`jobqtop submit --def-id` で投入時の ID を上書きできます。 |
| ID の書式 | 1〜128 文字。先頭は英数字。以降は `[A-Za-z0-9_.-]`。`..` を含めない。`.hidden` や `-dash` は不可。 |
| `metadata.name` | ジョブ名。定義 ID とは別物です。`array` を使うと `name[1]` のように展開されます。256 文字以内で、制御文字・改行・行区切り（U+2028/U+2029）は使えません（メール Subject と TUI 表示のため）。 |

定義 ID はファイル名（または `--def-id`）で、`metadata.name` はジョブ名です。両方を同じにする必要はありませんが、混乱を避けるため揃える運用が分かりやすいです。`submit` で `--def-id` を省略すると、ジョブの定義 ID は空（DB では NULL）になり、`history --def` などで定義に紐づきません。

カタログに置く場合:

```sh
install -d -m 700 "$CAT"
cp hello.yaml "$CAT/hello.yaml"
```

- カタログの再スキャンは `jobqtop` / `jobqd` 起動時と TUI の F10 `r` です。定期的な全件再スキャンはありません。ファイルを編集したら再スキャンが必要です。
- 再スキャン時に定義ファイルを削除すると、定義とスケジュールは DB から消えます。すでに投入されたジョブは残ります。必要なら先に `jobqtop backup` してください。
- カタログは 0700、定義ファイルは 0600 を推奨します（`make install` はカタログを 0700 で作成します）。

## 4. ファイル全体の構造

```yaml
apiVersion: jobque/v1
kind: Job
metadata:
  name: my-job
spec:
  class: batch
  priority: 0
  retryLimit: 0
  timeoutSeconds: 0
  rerunable: true
  hold: false
  output: /data/my-job/job.log
  error: /data/my-job/job.err
  join: oe
  service: false
  steps:
    - name: main
      image: alpine:latest
      command: ["/bin/true"]
  schedule:                # 任意。executionTime とは排他
    freq: daily
    time: "22:00"
  # array: 任意（§7 参照）
```

`spec` のトップレベルキーは次のとおりです。`dependsOn` / `after` はジョブ群の
実行順を宣言する軽量オーケストレーションの辺で、条件分岐や動的グラフは扱いません。
全辺が成功するまで子は `Q` に留まり、失敗時の終局は `dependencyTimeoutSeconds` と
`onDependencyFailure` で決まります。詳細は `docs/jobque使用手引書.md` §1.3 / §5.3.7、
仕様は `docs/実装仕様.md` §4.1 を参照してください。

| キー | 型 | 既定 | 必須 | 説明 |
| --- | --- | --- | --- | --- |
| `class` | string | `batch` | | `queues` に登録済みのクラス名。未登録は検証エラー。 |
| `priority` | integer | 0 | | 基本優先度。実効優先度は `priority + min(5, 待機秒/60)`。 |
| `retryLimit` | integer 0..100 | 0 | | 初回を除く最大再試行回数（一時的失敗のみ。非ゼロ終了は再試行しない）。再試行は失敗ステップから再開する（0.14.0）。0 は再試行しない。 |
| `dependsOn` | array | | 空 | 定義 ID の配列。その定義の最新ジョブが成功するまで待つ（0.14.0）。自分自身の定義への依存は直前の実行を待つ（同時投入しても相互待ちにしない）。`array` との自己依存は不可（0.16.0）。`array.barrier: true` なら最新だけでなく全要素を待つ。 |
| `after` | array | | 空 | ジョブ ID の配列。指定ジョブが成功するまで待つ（0.14.0）。ID は投入時に実在し、失敗・キャンセル済みでないことを検査する。`--allow-dead-deps` で失敗親を許容できる（0.16.0）。 |
| `dependencyTimeoutSeconds` | integer | 0（無制限） | 待機時間の上限（0 または 1〜2592000）。超えると `A`・124 で終局する（0.17.0）。 |
| `onDependencyFailure` | enum | wait | `wait` / `fail`。`fail` は失敗辺・barrier 失敗を猶予後に `A`・125 にする。削除された `after` 対象は常に 125（0.17.0）。 |
| `timeoutSeconds` | integer 0..2592000 | 0（無制限） | | 各ステップの実行時間の上限。0 は無制限（§13.1 参照）。 |
| `maxRuntimeSeconds` | integer 0..2592000 | 0（無制限） | | ジョブ全体（全ステップ合計）の実行時間の上限。試行ごとに計測し、`S` 中断中は止まる（§13.1）。 |
| `executionTime` | RFC3339 文字列 | なし | | 未来なら `W`（遅延待ち）。RFC3339 のオフセット（`+09:00` など）を解釈して現在時刻と比較する。`schedule` と併用不可。 |
| `rerunable` | boolean | true | | ジョブに記録される再実行可否フラグ。現行では再実行の制限には使われない（§13 参照）。 |
| `hold` | boolean | false | | true なら投入時 `H`（USER 保持）。F9 の 2 で解除。 |
| `output` | dsn | なし | | 標準出力の保存先。未指定なら scratch 内の `stdout.log`（完了時に削除）。 |
| `error` | dsn | なし | | 標準エラー。`join: oe` なら無視され、`output` と同じになる。 |
| `join` | 文字列（`oe` のみ有効） | なし | | `oe` で stdout/stderr を同じファイルへ。省略や他の値は別ファイル。 |
| `service` | boolean | false | | true なら常駐デタッチ。`ports` は任意（ポートを公開しないワーカーも可）。 |
| `extends` | string | なし | | カタログ内の親定義 ID。ディープマージする（§8 参照）。 |
| `steps` | array | なし | 必須 | 1〜64 個。 |
| `schedule` | map | なし | | 定期実行。`executionTime` と排他（§6 参照）。 |
| `array` | map | なし | | 同じ `steps` を指定個数のジョブに展開（§7 参照）。 |

組み合わせの制約:

- `executionTime` と `schedule` は併用できません（`spec` に対するエラー）。
- `service: true` に `ports` は必須ではありません（ポートを公開しない常駐ワーカーも作れます）。`ports` があるステップは `network: bridge` が必須です。
- `output` / `error` はコンテナ内のパスではなく、§1 の論理パス（dsn）です。`.jobque` を含むパスは拒否されます（ジョブ ID 接尾辞 `.jobque.local` は除く）。
- `output` / `error` / `inputs[].dsn` / `outputs[].dsn` では `{index}` `{date}` `{datetime}`
  `{attempt}` `{job_id}` `{seq}` `{name}` `{owner}` を展開できます（0.14.0）。未知の
  プレースホルダは投入時に拒否されます。
- データは `inputs` / `outputs` の dsn で渡すのが基本です。`run -v` と `volumes` は名前付きボリューム専用で、ホストパスの bind mount は拒否されます。

### 4.1 標準出力・標準エラーの行き先

- `output` / `error` はジョブ全体で 1 本ずつで、すべてのステップが同じファイルに追記します。ステップごとに分けたい場合は、ステップの `outputs` に dsn を宣言し、コマンド側で書き分けます。
- どちらも未指定なら、`<allowed-root>/.jobque/scratch/<job_id>/work/stdout.log`（stderr は `stderr.log`）に入り、完了時に削除されます。残したい場合は必ず `output` / `error` を指定します。
- `join: oe` を指定すると、stderr は `output` と同じファイルに書かれます（`error` は無視）。`oe` 以外の値や省略時は別ファイルです。
- ファイルは実行時に jobqd が親ディレクトリごと作成し、0600 で開きます。投入時には作られません。読み取り専用の `outputs`（`disp` 省略または `SHR`）は既存ファイルをマウントするだけで、新しいファイルは作りません。

## 5. steps のフィールド

| キー | 型 | 必須 | 既定 | 説明 |
| --- | --- | --- | --- | --- |
| `name` | string | 推奨 | `""` | ステップ名。ラベルであり、データの接続には使いません。 |
| `image` | string | `run` が無ければ必須 | なし | 許可リスト内のイメージ。`--allowed-image` / `--image-allowlist` で拡張。 |
| `run` | string | なし | なし | `docker run` 風の引数行。`image` / `command` を代替できる（§5.6 参照）。 |
| `volumes` | string[] | なし | 空 | 名前付きボリューム。`NAME:CONTAINER[:ro|rw]`。最大 32 個（§5.6.1 参照）。 |
| `command` | string[] | なし | なし | 0〜1024 引数。1 引数 4096、合計 1 MiB まで。省略時はイメージの ENTRYPOINT / CMD。シェルなし。 |
| `pullPolicy` | enum | | `ifNotPresent` | `ifNotPresent` / `always` / `never`。 |
| `network` | enum | | `none` | `none` / `bridge`。`ports` があれば `bridge` 必須。 |
| `workingDir` | string | | `/work` | コンテナの作業ディレクトリ。scratch がマウントされる。 |
| `resources` | map | | 空 | `cpu` / `memory` / `gpu`。 |
| `environment` | map | | 空 | 環境変数。最大 100 項目。 |
| `inputs` | array | | 空 | 読み取り専用のデータ。最大 64 個。 |
| `outputs` | array | | 空 | データ出力。`disp` で書き込み可を指定。最大 64 個。 |
| `secrets` | map | | 空 | 環境変数名 → `--secrets-dir` 配下のファイル名。値は実行時に読み、DB には参照だけを保存。ファイルは 0600（group/world 不可）、ディレクトリは 0700。最大 32 個。 |
| `ports` | array | | 空 | ポート公開。最大 64 個。`service` では任意。 |
| `condition` | string | | なし | 受け付けるが、現行実装では実行時に評価しない。 |

### 5.1 image と command

`image` は既定で次の 4 つだけ許可されます。

- `alpine`（`alpine:latest` として正規化）
- `alpine:latest`
- `alpine:3.20`
- `python:3.12-alpine`

`jobqd` の `--allowed-image` または `--image-allowlist` で追加します。`alpine:*` のようなワイルドカードも使えますが、完全固定するにはダイジェスト（`@sha256:...`）を使います。`submit` / `dry-run` も同じ許可リストで検証するため、jobqd と同じ `--allowed-image` を渡してください（渡さないと既定の 4 件だけが許可されます）。

デーモンの起動引数を触らずに追加・削除するには `jobqtop image` サブコマンドを使います。
書き込みは jobqd と同じ DB（`allowed_images` テーブル）に行われ、実行時に毎回再読込されるので反映にデーモン再起動は不要です。

```sh
jobqtop image list              # ユーザー追加分の一覧
jobqtop image add ubuntu:22.04  # 許可（:latest 正規化、audit に image_add）
jobqtop image remove ubuntu:22.04  # 解除（audit に image_remove）
```

`image add` の値は Docker 参照として検証され、許可リスト用の `repo:*` 形式だけが追加で
使えます。削除できるのはユーザー追加分のみで、jobqd 起動時フラグ由来の許可は変わりません。
ユーザー追加分を無効化したい運用は jobqd と jobqtop の両方に `--no-user-images` を渡します。

目的別のイメージ選定（科学技術計算、AI/ML、ビルド基盤、Web 開発、GUI、最適化）と、
それぞれで何ができるか、batch / service のどちらで使うかは `docs/イメージ別ジョブガイド.md` を
参照してください。

`image` は Docker のオプション注入を防ぐため、`-` で始まる値、空白、シェルメタ文字を拒否します。`--privileged` のような値は書けません。`run` にイメージを含めても同じ検証です。

`command` は文字列の配列で、シェルを介しません。`$VAR` は展開されません。展開やパイプが必要なら `/bin/sh -c '...'` を使います。配列の要素に数値や真偽値を直接書くとエラーになるので、`["1"]` のように文字列にします。

例:

```yaml
    - name: main
      image: python:3.12-alpine
      command: ["/bin/sh", "-c", "for f in /data/in/*.txt; do echo \"== $f\"; cat \"$f\"; done"]
```

この例のポイント:

- `python:3.12-alpine` は既定の許可リストに含まれます。
- `command` は 3 引数（`/bin/sh`、`-c`、スクリプト本体）で、シェルに渡す文字列の中に `$f` があります。jobque はこの文字列を展開せず、`/bin/sh` に渡すので、`/bin/sh` がループを展開します。
- イメージ側にコマンドを書かず、`command` フィールドで渡す形です。`run` を使う場合は §5.6 の制約に注意します。

### 5.2 resources

```yaml
      resources:
        cpu: 2
        memory: 2Gi
        gpu: 1
```

- `cpu`: 0 以上のコア数。0 は Docker 実行時に 1 コアとして扱われます。
- `memory`: `256Mi`、`1Gi`、`2G`、`512MB` のような単位付き。`b` / `k` / `m` / `g` / `t`（Ki/Mi/Gi/Ti 相当）が使えます。空なら Docker 実行時に 512m です。
- `gpu`: 0 以上の個数。集約値と空き判定に使われます。`class: gpu` は運用上のクラス分けで、GPU の割当や `--gpus` の付与を意味しません。現行の jobque の docker 実行引数には `--gpus` が含まれないため、GPU を使いたい場合は、ホスト側の NVIDIA Container Toolkit など、別途コンテナに GPU を渡す設定が必要です。
- ジョブ全体のリソースは、ステップの `cpu` / `gpu` の最大値、メモリの最大バイト数で集約されます。Docker の `--memory` はステップごとに適用されます。

例のポイント:

- `cpu: 2` はこのステップに 2 コア上限、`memory: 2Gi` は 2 GiB 上限です。
- `gpu: 1` は「このステップが GPU 1 個分を必要とする」という集約値です。実際に GPU が見えるかはホスト構成と Docker の設定次第で、jobque が自動で `--gpus` を付けるわけではありません。
- `resources` はステップごとです。ジョブ全体の CPU/GPU は最大値、メモリは最大バイト数でスケジューリングに使われます。

### 5.3 environment

```yaml
      environment:
        MY_VAR: "value"
        COUNT: "3"
```

- キーは `[A-Za-z_][A-Za-z0-9_]*`、256 文字以内。値は 4096 文字以内、全体で 64 KiB まで、最大 100 項目です。
- `JOBQUE_` で始まるキーは予約で拒否されます。`JOBQUE_JOB_ID` などは jobque が注入し、YAML の同名キーより優先されます。
- 値はスカラーなら文字列化されます（数値は `1`、真偽値は `true`）。意図を明確にするため、文字列としてクォートするのが無難です。

標準で注入される環境変数: `JOBQUE_JOB_ID`, `JOBQUE_DEF_ID`, `JOBQUE_CLASS`, `JOBQUE_SCHEDULE_RUN`, `JOBQUE_ATTEMPT`, `JOBQUE_WORKDIR`。アレイでは `JOBQUE_ARRAY_INDEX`, `JOBQUE_ARRAY_SIZE` も入ります。`JOBQUE_SCHEDULE_RUN` はスケジュール以外のジョブでは空文字です。

例のポイント:

- `COUNT: "3"` は文字列 `"3"` として渡ります。数値の `3` でも `"3"` になりますが、クォートすると意図が明確です。
- `MY_VAR` はコンテナ内で `$MY_VAR` として参照できます（コマンド側のシェルが展開）。
- `JOBQUE_*` を YAML で定義すると検証エラーになります。jobque の値に上書きされないよう、予約 prefix は避けます。

### 5.4 ports

```yaml
      network: bridge
      ports:
        - "127.0.0.1:8080:80/tcp"
        - host: 9090
          container: 9000
          bind: localhost
          protocol: udp
```

スカラーは次の 3 形式です。

- `PORT`（ホストとコンテナを同じ番号に。既定のバインドは 127.0.0.1）
- `HOST:CONTAINER[/tcp|udp]`
- `BIND:HOST:CONTAINER[/tcp|udp]`（`BIND` は `127.0.0.1` / `localhost` / `0.0.0.0`）

マップ形式は `host` / `container` が必須（1〜65535）、`bind` は省略時 `127.0.0.1`、`protocol` は省略時 `tcp` です。`0.0.0.0` で公開するには `jobqd` の `--allow-public-ports` が必要です。`ports` があるステップは `network: bridge` でないと検証エラーになります。`service: true` でも `ports` は任意です（公開ポートなしの常駐ワーカーは `network: none` のままで動きます）。

例のポイント:

- 1 番目のスカラーは、ホストの 127.0.0.1:8080 をコンテナの 80/tcp に公開します。
- 2 番目のマップは、ホストの 127.0.0.1:9090 をコンテナの 9000/udp に公開します（`bind: localhost` は 127.0.0.1 扱い）。
- どちらも `network: bridge` が前提です。`none` のままだと検証エラーになります。

### 5.5 inputs / outputs（データの受け渡し）

```yaml
      inputs:
        - name: in.csv
          dsn: /data/in/in.csv
          disp: SHR
      outputs:
        - name: out.json
          dsn: /data/out/out.json
          disp: NEW
```

- `dsn` は §1 の論理パスです。`outputs` は書き込み可のとき、実行時に親ディレクトリと空ファイルが作成されます。`inputs` は存在するファイルを読み取り専用でマウントしますが、jobqd は入力の存在を検査しません。存在しないパスを指定すると、Docker がソースをディレクトリとして作るため、コマンド側で `Is a directory` などになることがあります（存在を前提にするなら事前に用意するか、出力を先に作る設計にしてください）。
- シンボリックリンクやルート外への脱出は、検証時と実行時の両方で拒否されます。`.jobque` を含むパスは使えません。
- `inputs` は既定で読み取り専用です。`disp` を省略するか `SHR` にします。
- `outputs` は `OLD` / `NEW` / `MOD` で書き込み可能になります。`SHR` または省略は読み取り専用なので、出力には使いません。
- この実装では `OLD` / `NEW` / `MOD` はすべて rw マウントで、実行時の挙動に違いはありません。書き込み可否の判定にしか使っていません。意図を明確にするため、新規出力は `NEW`、更新・追記は `MOD`、既存の入力を読むだけなら `SHR` と書くのが分かりやすいです。
- `name` はラベルです。ステップ間のデータは、`name` ではなく**同じ dsn を両方のステップに書く**ことでつなぎます。実装は `name` で自動的に解決しません。
- ステップの作業ディレクトリ `/work` はジョブ試行ごとの専用ディレクトリで、ステップ間で共有されますが、完了時に削除されます。残したいデータは dsn の `outputs` に宣言します。

完全な 2 ステップの例は §12.1 にあります。要点は、1 つ目のステップが `/data/work/in.txt` を出力として宣言し、2 つ目が同じ dsn を入力として読むことです。`/data/work` の親ディレクトリは jobqd が作成します。

### 5.6 run（docker run 風の指定）

`run` は `docker run` の引数行（`docker run` 自身を除く）を直接書けるフィールドです。`image` と `command` を含めれば、それらのフィールドは省略できます。`command` は省略可能で、`run` の image 以降のトークンも無ければイメージの ENTRYPOINT / CMD が実行されます（`docker run <image>` と同じ）。オプションだけなら `image` / `command` と併用します。

例（オプションのみ + `command`）:

```yaml
    - name: main
      image: alpine:latest
      run: "-t -v jobdata:/data"
      command: ["/bin/sh", "-c", "echo ok > /data/f; cat /data/f"]
```

この例のポイント:

- `-t` は TTY、`-v jobdata:/data` は名前付きボリューム `jobdata` をコンテナの `/data` にマウントします。
- `image` と `command` はフィールド側にあるので、`run` にはオプションだけを書いています。
- 名前付きボリュームは Docker が管理し、jobque は削除しません。root 所有で作られるため、非 root のコンテナから書くには所有者を合わせるか、dsn の `outputs` を使います。

例（image と command まで含む）:

```yaml
    - name: main
      run: "alpine:latest /bin/sh -c 'echo ok'"
```

この例のポイント:

- `run` の先頭がイメージ、以降がコマンドです。`image` / `command` フィールドは不要です。
- クォートはシェル風ですが、変数展開やコマンド置換は行われず、シェルも介しません。`$HOME` はそのままの文字列になります。

例（image だけ。コマンドなしでイメージの ENTRYPOINT / CMD を実行）:

```yaml
    - name: hermes-bash
      run: "docker run -it --rm --entrypoint /usr/bin/bash nousresearch/hermes-agent:latest"
```

この例のポイント:

- `run` の image 以降にトークンがなく、`command` も無いので、`docker run -it --rm --entrypoint /usr/bin/bash <image>` と同じく `/usr/bin/bash` が引数なしで起動します。`-it` の TTY 上なので対話シェルになります。
- `--rm` は jobque が常に付けるため no-op です（`--rm=false` も jobque の `--rm` が上書きします）。

`run` に image まで含めた完全な行を書くと、その行がコンテナの実行主体を定義します。
イメージプロファイルの entrypoint / user / env は適用されず、jobque の隔離フラグ
（`--user`、`--cap-drop ALL`、`--security-opt no-new-privileges`）も付きません。docker と
同じくイメージの `USER`、ENTRYPOINT、既定の capability がそのまま使われます。`image` フィールドとオプションだけの `run` の組み合わせでは、
従来どおり jobque が `--user` を付け、プロファイルも適用します。

オプションは原則そのまま docker CLI へ渡りますが、ホストや隔離を乗っ取るフラグは検証時に
拒否します（インジェクション対策）。使えるのは `-i`/`-t`/`-d`、`-e KEY=VALUE`、`-w`、
`--env`、`--hostname`、`--network bridge|none`、`--pull`、`--cpus`/`--memory`、`--cap-drop`、
名前付きボリュームの `-v`、`--entrypoint`、`--rm` など通常の docker オプションです。

次のフラグは拒否されます。

- 特権・capability 昇格: `--privileged`、`--cap-add`、`--security-opt`、`--device`、
  `--device-cgroup-rule`、`--group-add`、`--runtime`
- ホスト名前空間: `--network host` / `container:` / `service:`、`--pid|--ipc|--uts|--cgroupns
  host`、`--pid container:` / `--ipc container:` / `--ipc shareable`、`--userns`
- ホストのマウント・ファイル: `-v`/`--volume` のホストパス、`--mount`、`--volume-driver`、
  `--volumes-from`、`--env-file`、`--label-file`、`--cidfile`、`--use-api-socket`
  （ホストの Docker API ソケットを渡す）
- ホスト側のログ送信先: `--log-driver`、`--log-opt`
- jobque の追跡ラベル: `--label jobque.*`（`jobque.job_id` / `jobque.attempt` は予約）
- ポート公開: `-p`、`-P`、`--publish`（`ports` フィールドを使う）
- root コンテナ `-u 0:0`（`--user` は数値の非 root `uid:gid` のみ）、`--restart`、
  `--gpus`（`resources.gpu` を使う）
- `-e` は `KEY=VALUE` 形式のみ。キーは `[A-Za-z_][A-Za-z0-9_]*`、`JOBQUE_` で始まるキーは不可

クォートは shell 風ですが変数展開はせずシェルも介さないため、`$(...)` や `$HOME` は文字列の
まま docker に渡ります（シェルインジェクションは成立しません）。上記は docker のフラグ注入
に対する検証です。カタログには信頼できる定義だけを置いてください。

jobque が特別に扱うのは次のとおりです。

| 指定 | 挙動 |
| --- | --- |
| `-i` / `--interactive`、`-t` / `--tty` | `-it` のとき jobqd が docker CLI に pty を渡す（TTY 検査を通すため）。`-itd` などの組み合わせも可 |
| `-d` / `--detach` | docker にそのまま渡り、その定義は service ジョブとして扱われる（コンテナ ID を記録し attach・停止できる） |
| `--rm` | jobque が常に付けるので no-op。`--rm=false` も jobque の `--rm` が上書きする |
| `--name` | jobque が `jq_<seq>_<attempt>_<step>` を定義の後ろで再指定するため、定義の値は無視される（停止・削除・attach の追跡に使うため） |
| `--label jobque.*` | 追跡ラベルの予約。`jobque.job_id` / `jobque.attempt` を定義で指定すると拒否される |
| `--entrypoint` | イメージプロファイルの entrypoint より優先。重複指定は docker の後勝ち |
| `-u` / `--user` | 数値の非 root `uid:gid` のみ（uid 0 とユーザー名は不可）。jobque の既定 `--user` より優先 |
| image（最初の非オプション語） | 許可リストで検証される |

オプションの並びは jobque が組み立てる引数の後ろ、image の直前に置かれます。docker は同じ
フラグの最後の指定を採用するため、`--network`、`--pull`、`--cpus`、`-w`、`--env` などは
定義に書いた値が優先されます（`--rm`、`--name`、`jobque.*` ラベルだけは例外）。

`-v` は名前付きボリュームのみ（`NAME:CONTAINER[:ro|rw]`）で、ホストパスの bind mount は
拒否されます。ホスト側のデータは `inputs` / `outputs` の dsn で渡してください。

- `-i` と `-t` は同時に指定できます（`-it`）。jobqd は通常のジョブでも docker CLI に疑似端末（pty）を渡すため、`docker run -it` の TTY 検査を通り、コンテナは TTY 付き・標準入力は開いたまま起動します。ジョブは対話入力を持たないので、標準入力を読むコマンドは入力待ちになる点に注意してください。
- `-d` もそのまま docker に渡ります。`-d`（`-itd` を含む）を書いた定義は service ジョブとして扱われ、`R` のままコンテナ ID が記録されるため attach・停止できます。jobqd は service ジョブに自動でも `-d` を付けるため、`run` の `-d` は冗長です。
- `run` は Docker ランナー専用です。`JOBQUE_RUNNER=local` では実行時にエラーになります。
- 名前付きボリュームは Docker が管理し、jobque は削除しません。Docker が root 所有で作るため、非 root のコンテナから書くには事前に所有者を合わせるか、dsn の出力を使ってください。
- `run` と `image` / `command` の両方に書く場合は、値を一致させてください。食い違っていると検証エラーになります（片方だけにするのが簡単です）。
- `--entrypoint` はイメージの ENTRYPOINT を差し替えます。`command`（または `run` の image 以降のトークン）は新しい entrypoint への引数になります。運用側がイメージプロファイルで entrypoint を設定している場合（例: `nousresearch/hermes-agent:latest` は `/opt/hermes/bin/hermes`）、定義の `--entrypoint` が優先されます。プロファイルの user / cap-drop / no-new-privileges / env は、`run` に image を含めないステップでは、定義が同じフラグを書かない限りそのまま適用されます。
- `-u` / `--user` は docker と同じ形式で書けます（例: `-u 10000:10000`）。jobque の既定 `--user` より後に渡るため定義の指定が優先されます。uid 0（root）も書けますが、必要なときだけ使ってください。コンテナ UID をデーモン UID から変えると、デーモンが 0600/0700 で作る dsn / scratch を読み書きできません。job レベルの `output` は jobqd が開くため影響しません。名前付きボリュームは Docker が root 所有で作る点も同じです。

```yaml
spec:
  steps:
    - name: as-10000
      image: alpine:latest
      run: "-u 10000:10000"
      command: ["/bin/sh", "-c", "id; echo ok"]
```

entrypoint 差し替えの例（イメージプロファイルより優先）:

```yaml
spec:
  steps:
    - name: hermes-bash
      run: "-it --entrypoint /usr/bin/bash nousresearch/hermes-agent:latest"
      command: ["-c", "echo hello; id"]
```

### 5.6.1 `volumes` フィールド（run を書かずに名前付きボリュームを付ける）

`run` の `-v` を使わずに、ステップ直下の `volumes` 配列でも名前付きボリュームをマウントできます。値の形式と検証は `run -v` と同じです。

```yaml
spec:
  steps:
    - name: main
      image: alpine:latest
      volumes:
        - jobdata:/data
        - jobcache:/cache:ro
      command: ["/bin/sh", "-c", "echo ok > /data/f; cat /data/f"]
```

- 形式は `NAME:CONTAINER[:ro|rw]`。CONTAINER は絶対パス、モードは `ro` / `rw` です。
- ホストパス（`/host`、`./rel`、`../rel`、`~`、Windows パス）は拒否されます。ホスト側のデータは `inputs` / `outputs` の dsn を使うか、`run -v` に直接書いてください。
- 最大 32 件。`run` の `-v` と併用できます。
- Docker ランナー専用です。`JOBQUE_RUNNER=local` では実行時にエラーになります。
- jobque の scratch / dsn マウントは `volumes` より後に付くため、同じコンテナパスを指定すると scratch / dsn 側が優先されます。
- 名前付きボリュームは Docker が root 所有で作るため、非 root のコンテナから書くには事前に所有者を合わせてください（`docker run --rm -v NAME:/v alpine chown $(id -u):$(id -g) /v`）。

## 6. schedule（定期実行）

```yaml
  schedule:
    enabled: true
    timezone: Asia/Tokyo
    freq: daily
    interval: 1
    time: "22:00"
    overlap: skip
    catchUp: false
    maxRuns: 30
```

以下は `spec` 内の抜粋で、`steps` は省略しています。

例のポイント:

- 毎日 22:00（Asia/Tokyo）に発火します。`maxRuns: 30` は 30 回発火したら完了です。`overlap: skip` は、同じ定義に有効なジョブがある回の発火を飛ばします。`catchUp: false` は、遅れた分を後追いしません。
- `enabled` は新しいスケジュール行の初期値です。既存行の有効/停止状態は DB が優先し、再スキャンでは上書きされません（§13 参照）。

| キー | 型 | 既定 | 制約・説明 |
| --- | --- | --- | --- |
| `enabled` | boolean | true | 新しいスケジュール行の初期値。再スキャンは既存の有効/停止状態を上書きしません。 |
| `timezone` | string | ホストローカル | IANA 名（`Asia/Tokyo` など）。省略時はローカル。 |
| `freq` | enum | 必須 | `daily` / `weekly` / `monthly`。 |
| `interval` | integer | 1 | 1〜31536000。`daily` は日、`weekly` は週、`monthly` は月単位。 |
| `time` | `"HH:MM"` | 必須 | 00:00〜23:59。スケジュールタイムゾーン内の時刻。 |
| `byweekday` | [mon, ...] | 空 | `weekly` で使用。空ならアンカー日（作成日または `startOn`）の曜日。 |
| `bymonthday` | [1..31] | 空 | `monthly` で使用。空ならアンカー日。月末にない日は月末に丸める。 |
| `startOn` | `YYYY-MM-DD` | 作成日 | アンカー日。その日付をスケジュールタイムゾーンの日付として扱います。 |
| `endOn` | `YYYY-MM-DD` | なし | 終了日。`startOn` より前にはできない（`startOn <= endOn`）。 |
| `maxRuns` | integer | なし | 1〜100000。発効回数（fired_count）で判定。0 は不可。 |
| `overlap` | enum | skip | `skip` / `queue` / `allow`。 |
| `catchUp` | boolean | false | 遅延した発効を後追いするか。 |

`freq` と `time` は `schedule` がある場合に必須です。`interval` の意味は周期で、`daily` + 2 は 2 日ごと、`weekly` + 2 は 2 週間ごと、`monthly` + 2 は 2 か月ごとです。

`weekly` で `byweekday` を省略すると、その定義の作成日（または `startOn`）の曜日に発火します。`monthly` で `bymonthday` を省略すると、アンカー日の同じ日付（月末がない月は月末）に発火します。`weekly` で `bymonthday` を、`monthly` で `byweekday` を書いても、使われない側は無視されます。

`overlap` の動作:

- `skip`（既定）: 同じ定義に有効なジョブ（`Q` / `W` / `R` / `S` / `H`）があると、その回の発効はスキップされます。スキップも `fired_count` に数えられます。
- `queue`: 後続を `H`（`SCHED_OVERLAP` 保持）で投入し、次に定期処理が走ったときに先行がいなければ自動で `Q` に戻します。
- `allow`: 並行して投入します。

`catchUp: true` にすると、遅れた分を後追いします（ポーリングごとに 1 件）。`false`（既定）では、溜まった分をスキップして次の将来時刻へ進みます。`maxRuns` に達するか `endOn` を過ぎるとスケジュールは `completed` になり、`p` で再開できません。

定期実行の登録は、`jobqtop submit` では行われません。カタログに置いて再スキャンするか、TUI の F10 `s` で `schedule` ブロックを書き込んでください（F10 の `s` は YAML を書き換えてスケジュールを同期します）。

例です（`spec` 内の抜粋）。

```yaml
# 週の Mon/Wed、2 週間おき
  schedule:
    freq: weekly
    interval: 2
    byweekday: [mon, wed]
    time: "09:00"
    timezone: Asia/Tokyo
```

```yaml
# 毎月 1 日と 15 日
  schedule:
    freq: monthly
    interval: 1
    bymonthday: [1, 15]
    time: "08:00"
```

例のポイント:

- 1 つ目は、作成日（または `startOn`）の週を基準に、2 週間ごとに月曜と水曜の 09:00 に発火します。`byweekday` は 1 回の周期内で複数指定できます。
- 2 つ目は、毎月 1 日と 15 日の 08:00 に発火します。`bymonthday` は 1 回の周期内で複数指定できます。

DST（夏時間）のあるタイムゾーンでは、存在しない時刻はスキップされ、曖昧な時刻は最初の解釈が使われます。

## 7. array（同じステップを複数ジョブに展開）

```yaml
apiVersion: jobque/v1
kind: Job
metadata:
  name: mc-estimate
spec:
  steps:
    - name: estimate
      image: python:3.12-alpine
      command: ["/bin/sh", "-c", "mkdir -p /data/mc; echo \"$JOBQUE_ARRAY_INDEX/$JOBQUE_ARRAY_SIZE\" >> /data/mc/results.txt"]
      resources: {cpu: 1, memory: 256Mi}
      outputs:
        - name: results
          dsn: /data/mc/results.txt
          disp: MOD
  array:
    count: 20
    start: 1
    step: 1
    maxConcurrent: 8
    onFailure: continue
```

例のポイント:

- `count: 20`、`start: 1`、`step: 1` なので、インデックスは 1〜20 の 20 個です。ジョブ名は `mc-estimate[1]`〜`mc-estimate[20]` になります。
- 各タスクは `JOBQUE_ARRAY_INDEX`（自分のインデックス）と `JOBQUE_ARRAY_SIZE`（20）を読み、共有ファイルに 1 行追記します。`MOD` は「書き込み可」の指定で、実行時は他の値と同じ rw マウントです。
- `maxConcurrent: 8` は、同時に 8 タスクまで進めます。クラス全体の同時実行数や CPU/GPU の空きは別途制限されます。
- `onFailure: continue` は、1 タスクが失敗しても他のタスクを継続します。
- `dsn` にテンプレートは使えないため、全タスクが同じファイルに追記します。短い行の追記なら実用的ですが、一般の「インデックスごとのファイル」にはなりません。`/work` はタスクごとに別ですが、完了時に削除されます。

| キー | 型 | 既定 | 制約・説明 |
| --- | --- | --- | --- |
| `count` | integer | 必須 | 1〜10000。展開するタスク数。 |
| `start` | integer | 1 | 0 以上。最初のインデックス。 |
| `step` | integer | 1 | 1 以上。インデックスの刻み。 |
| `maxConcurrent` | integer | なし（0 は無制限） | 負数は不可。0 または省略は並行制限なし。 |
| `onFailure` | enum | continue | `continue` / `fail-fast`。 |
| `barrier` | bool | false | true なら、この配列を `dependsOn` する子は全要素の成功を待つ（0.17.0）。 |

インデックスは `start + k * step`（`k = 0 .. count-1`）です。投入すると `count` 個のジョブになり、ジョブ名は `<metadata.name>[<index>]` になります。各ジョブは独立した ID・試行・リースを持ち、`JOBQUE_ARRAY_INDEX` / `JOBQUE_ARRAY_SIZE` を受け取ります。`class` / `priority` / `timeoutSeconds` / `retryLimit` は全タスク共通です。

- `onFailure: continue`（既定）は、他のタスクを継続します。
- `onFailure: fail-fast` は、失敗時にまだ実行されていない兄弟（`Q` / `W` / `T`）を USER 保持（`H`）にします。F9 の 2 で解除できます。
- 失敗したインデックスだけを再実行できます（F9 の 8）。
- `dsn` にテンプレートは使えません。全タスクが同じ dsn を使う場合は、1 行 1 インデックスの追記（`MOD`）のように、書き込み単位を小さくして衝突を避けます。インデックスごとの永続ファイルが欲しい場合は、共有ファイルへの追記か、別途の仕組み（名前付きボリュームなど）を検討してください。
- `/work` はタスクごとに別ですが、完了時に削除されます。永続出力は dsn の `outputs` に書きます。

## 8. extends（親定義の継承）

`spec.extends` に親の定義 ID を書くと、カタログ内の親を読み、子の内容でディープマージしてから検証します。

```yaml
# base.yaml
apiVersion: jobque/v1
kind: Job
metadata: {name: base}
spec:
  class: batch
  priority: 3
  retryLimit: 2
  timeoutSeconds: 60
  schedule:
    freq: daily
    interval: 1
    time: "22:00"
    timezone: Asia/Tokyo
  steps:
    - name: step
      image: alpine:latest
      command: ["/bin/sh", "-c", "echo base"]
```

```yaml
# child.yaml
apiVersion: jobque/v1
kind: Job
metadata: {name: child}
spec:
  extends: base
  priority: 9
  steps:
    - name: step
      image: alpine:latest
      command: ["/bin/sh", "-c", "echo child"]
```

例のポイント:

- 親は `<catalog-dir>/base.yaml`（無ければ `base.yml`）として読みます。`child.yaml` と同じカタログディレクトリに置きます。
- マップは再帰的にマージ、スカラーと配列は子で丸ごと置換します。`steps` は配列なので、子の 1 ステップだけが残り、親のステップは置換されます。
- `priority` は子の 9、`retryLimit` / `timeoutSeconds` / `schedule` は親の値（2 / 60 / 毎日 22:00 Asia/Tokyo）が残ります。
- `schedule` のようなマップは、子で一部キーだけ変えられます（例: `schedule: {time: "06:00"}` で時刻だけ変更）。
- 親が見つからないと検証エラーです。循環は `cyclic extends: ...` エラーになります。親がさらに別の親を継承するチェーンは可能ですが、深さは 32 までです。親ファイルは 1 MiB 以下で、シンボリックリンクやカタログ外を指すパスは拒否されます。
- `extends` は検証前に解決されるため、統合後の定義がすべての検証（クラス、イメージ、dsn など）を通る必要があります。
- 親も子も `apiVersion` / `kind` を持つファイルにするのが分かりやすいです（統合後の値は子側のものが使われます）。

## 9. 検証・投入・更新

### 9.1 検証（DB に書き込まない）

```sh
jobqtop --db "$DB" --allowed-root "$ROOT" --catalog-dir "$CAT" \
  dry-run /path/to/def.yaml
```

成功時:

```text
valid: yes
class: batch
queued in class: 0
db unchanged: no INSERT was performed
```

失敗時:

```text
valid: no
error: spec.steps[0].image: image 'busybox' is not in the allowlist
```

終了コードは成功 0、検証失敗 1 です。エラーはキーパス（`spec.steps[0].resources.cpu` など）付きで、最初のエラーだけが報告されます。

- `--allowed-root` を付けると、dsn / `output` / `error` が §1 の論理パスとしてルート配下かを検証します。付けないとこのチェックは行われず、実行時に jobqd のルートで失敗する可能性があります。常に付けるのが安全です。
- イメージ許可リストは `jobqtop` 側の設定（`--allowed-image` / `--image-allowlist`）で検証されます。jobqd と同じ値に揃えてください。実行時の最終判定は jobqd の起動時ポリシーです。
- `executionTime` の書式は検証しません。どんな文字列でも `valid: yes` になりますが、解釈できない値は `Q` のままで実行されません（即時実行ではありません）。`2026-12-01T00:00:00` のようなオフセットなしの過去時刻も、`2026-12-06T10:00:00+09:00` のように過去へ解決されるオフセット付き時刻も、`A` で即時実行されます。遅延は未来の `Z` 付き時刻、即時は過去の時刻で書いてください（§13 参照）。

### 9.2 投入

```sh
jobqtop --db "$DB" --allowed-root "$ROOT" \
  submit --def-id hello /path/to/hello.yaml
# submitted: 1.jobque.local
```

- `--def-id` は定義 ID です。省略するとジョブの `definition_id` は空（DB では NULL）になり、`history --def` などで定義に紐づきません。カタログ管理するなら付けてください。
- `submit` は定義をカタログに登録しません。ファイルをカタログに置く必要はありませんが、`extends` の親探索はカタログのファイルを読みます。F10 の定義一覧は DB の `job_definitions` で、カタログの再スキャンで更新されます。
- 配列なら複数の ID が表示されます（例: `2.jobque.local, 3.jobque.local, 4.jobque.local`）。
- 投入後、`jobqtop list` で状態（`Q` / `R` / `C` / `A` など）、`explain <id>` で待ち理由、`history <id>` で監査ログ（投入・ディスパッチ・失敗・再試行・完了など）を確認できます。定義単位なら `history --def <def_id>` です。

### 9.3 更新と再スキャン

1. YAML を編集する。
2. カタログ管理なら `jobqtop ... dry-run` で検証する。
3. `jobqtop` / `jobqd` の起動時再スキャン、または TUI の F10 `r` でカタログの定義を更新する。
4. 必要なら F10 `v` で再検証し、`Enter` で手動投入する。

`jobqtop submit` はその場のファイルを検証・投入しますが、定義本文のキャッシュ（`job_definitions`）は更新しません（`--def-id` の既存定義行があれば `last_submitted_at` だけ更新されます）。定義一覧や再スキャンに反映させたい場合は手順 3 が必要です。

ファイルを削除すると（再スキャン後に）定義とスケジュールは消えますが、投入済みジョブは残ります。`metadata.name` を変えても定義 ID は変わりません（ファイル名が定義 ID）。

### 9.4 スケジュールの登録

`jobqtop submit` は `schedule` を登録しません。`submit` は定義どおりのジョブ（`array` なら count 個）を 1 回分作るだけです。定期実行にするには:

1. 定義をカタログに置く（`$CAT/<def_id>.yaml`）。
2. 再スキャンする（F10 `r`、または `jobqd` 再起動）。
3. `jobqtop history --def <def_id>` で発火履歴を確認する。

または TUI の F10 で対象定義を選び `s` を押して、`daily 22:00 Asia/Tokyo` のような形式で schedule を設定します（YAML の `schedule` ブロックが置き換わり、保存・同期されます）。YAML を直接編集した場合は、再スキャン後に反映されます。

## 10. 制限値

| 項目 | 制限 |
| --- | --- |
| 定義ファイル（カタログ） | 1 MiB 以下（`submit` の直接ファイルにはこのサイズ検査がない） |
| `spec.steps` | 1〜64 個 |
| `inputs` / `outputs` | 各 0〜64 個 |
| `ports` | 0〜64 個 |
| `volumes` | 0〜32 個 |
| `environment` | 最大 100 項目、キー 256 文字、値 4096 文字、合計 64 KiB |
| `command` | 1〜1024 引数、1 引数 4096、合計 1 MiB |
| `image` | 512 文字以下。ダイジェストは `sha256:` + 64 桁の 16 進 |
| `retryLimit` | 0〜100 |
| `timeoutSeconds` | 0〜2592000（0 は無制限。§13.1 参照） |
| `maxRuntimeSeconds` | 0〜2592000（0 は無制限。§13.1 参照） |
| `array.count` | 1〜10000 |
| `array.start` | 0 以上 |
| `array.step` | 1 以上 |
| `array.maxConcurrent` | 0 以上（0 は無制限） |
| `schedule.interval` | 1〜31536000 |
| `schedule.maxRuns` | 1〜100000（0 は不可） |
| 定義 ID | 1〜128 文字、先頭英数字、`..` なし |
| ポート | ホスト/コンテナとも 1〜65535 |
| `bymonthday` | 1〜31 |
| `byweekday` | `mon` / `tue` / `wed` / `thu` / `fri` / `sat` / `sun` |
| `schedule.time` | `HH:MM`（00:00〜23:59） |
| dsn / output / error | `.jobque` を含まない。`--allowed-root` 配下（チェック時） |

`retryLimit: 0` は「再試行しない」で無限ではありません。`timeoutSeconds: 0` / `maxRuntimeSeconds: 0` は無制限、`array.maxConcurrent: 0` は並行無制限、`resources.memory` の空は Docker 実行時 512m です。意味が違うので注意してください。

## 11. よくあるエラー

| エラー / 症状 | 原因 | 対処 |
| --- | --- | --- |
| `spec.class: unknown class: nope` | クラスが `queues` にない | `jobqtop queues` で確認。F2 で追加するか `class: batch` にする。 |
| `spec.steps[0].image: image 'busybox' is not in the allowlist` | 許可リスト外 | `jobqtop image add busybox` で追加するか、`jobqd` と `jobqtop` の両方に `--allowed-image busybox` を渡すか、既定のイメージを使う。 |
| `spec.steps[0].volumes[0]: volume '/host:/ctr' uses a host path; ...` | `volumes` にホストパスの bind mount | `run -v` に書くか、`inputs` / `outputs` の dsn に書き換える。 |
| `spec.steps[0].volumes[0]: volume '/host:/ctr' uses a host path; bind mounts are not allowed (use inputs/outputs dsn)` | `volumes` にホストパス | `inputs` / `outputs` の dsn に書き換える。 |
| `spec.service: requires at least one step with ports` | （0.8.2 で廃止。`service: true` に `ports` は不要） | — |
| `spec.steps[0].network: must be bridge when ports are specified` | `ports` があるのに `network: none` | `network: bridge` にする。 |
| `spec: executionTime and schedule are mutually exclusive` | 両方書いた | どちらか一方にする。 |
| `spec.steps[0].environment: environment key may not use the reserved JOBQUE_ prefix` | 予約キーの使用 | 別の名前にする（`JOBQUE_` は jobque 専用）。 |
| `spec.steps[0].outputs[0].dsn: path is not allowed` | ルート外へ抜ける（`..` など）、または `.jobque` を含む | ルート配下の論理パスにする。`.jobque` は内部予約。 |
| `spec.steps: must be a non-empty array` | `steps` が空/未指定 | 1 ステップ以上書く。 |
| `invalid YAML: ...` | インデント、クォート、タブ | スペース 2 個のインデント、値のクォートを見直す。タブは使わない。 |
| `spec.steps[0].image: must be a non-empty string` | `image` がなく、`run` にもない | `image` を指定するか、`run` にイメージを含める。 |
| `spec.steps[0].image: must be a non-empty string (or give it in run)` | `run` にもイメージが無い | `run` にイメージを含めるか、`image` を指定する。 |
| `spec.schedule.time: must be HH:MM` | `time` の書式 | `"22:00"` のように引用し、00:00〜23:59 にする。 |
| `spec.array.count: is required and must be an integer` / `must be 1..10000` | `count` の欠落、範囲外 | 1〜10000 の整数を指定する。 |

## 12. 完全な例と解説

### 12.1 2 ステップ（データ受け渡し）

```yaml
apiVersion: jobque/v1
kind: Job
metadata:
  name: two-step
spec:
  class: batch
  priority: 0
  retryLimit: 1
  timeoutSeconds: 300
  output: /data/two-step/job.log
  error: /data/two-step/job.err
  steps:
    - name: prepare
      image: python:3.12-alpine
      command: ["/bin/sh", "-c", "mkdir -p /data/work; echo hello > /data/work/in.txt"]
      resources: {cpu: 1, memory: 256Mi}
      outputs:
        - name: in
          dsn: /data/work/in.txt
          disp: NEW
    - name: consume
      image: python:3.12-alpine
      command: ["/bin/sh", "-c", "cat /data/work/in.txt"]
      resources: {cpu: 1, memory: 256Mi}
      inputs:
        - name: in
          dsn: /data/work/in.txt
          disp: SHR
```

この例のポイント:

- `output` / `error` はジョブ全体で 1 本ずつです。`join` を指定していないので、標準出力と標準エラーは別ファイルになります。すべてのステップの stdout は `job.log`、stderr は `job.err` に追記されます。
- `prepare` は `/data/work/in.txt` に `hello` を書き、同じ dsn を `outputs`（`NEW`）で宣言します。jobqd は実行時に親ディレクトリと空ファイルを作り、コンテナがそのファイルに書き込みます。
- `consume` は同じ `/data/work/in.txt` を `inputs`（`SHR`）で読み取り専用マウントします。`name: in` はラベルで、接続は dsn の一致で決まります。`name` が同じでも dsn が違えば別物です。
- `/work` は scratch の作業ディレクトリで、`/data/work` とは別です。`/work` の内容は完了時に消えるため、永続化するデータは dsn の `outputs` に書きます。
- `resources` はステップごとです。ジョブ全体の CPU は最大値（1）、メモリは最大値（256Mi）でスケジューリングに使われます。
- `timeoutSeconds: 300` は各ステップの上限です（合計 600 秒ではありません）。`retryLimit: 1` は、タイムアウト・リース期限切れ・サービス異常終了などの一時的失敗について、初回を除く 1 回の再試行です。コマンドが非ゼロ終了した場合は恒久失敗として再試行されません。
- 実行の流れ: `prepare` が成功すると `consume` が走り、`consume` が成功するとジョブは `C`（その後 `A`）になります。どちらかがタイムアウト・リース期限切れ・サービス異常終了などの一時的失敗で止まると、`retryLimit` の範囲で再試行し、最終的に `A` です。コマンドが非ゼロ終了した場合はそのステップで恒久失敗となり、再試行せず `A` になります。
- `/data/two-step/job.log` と `job.err` は実行時に作られます。投入時には作られません。

### 12.2 常駐サービス（1 ステップ）

```yaml
apiVersion: jobque/v1
kind: Job
metadata:
  name: web-demo
spec:
  class: batch
  service: true
  retryLimit: 2
  steps:
    - name: web
      image: python:3.12-alpine
      network: bridge
      ports: ["127.0.0.1:18080:8080/tcp"]
      run: "-itd"
      command: ["python3", "-m", "http.server", "8080", "--bind", "0.0.0.0"]
```

この例のポイント:

- `ports` は任意です。ここでは 127.0.0.1:18080 をコンテナの 8080/tcp に公開する例にしています。ループバックのみなので `--allow-public-ports` は不要です（0.0.0.0 にする場合は必要）。
- `run: "-itd"` の `-i` / `-t` は attach 用の TTY/標準入力です。`-d` は jobqd が service 時に付けるため冗長ですが、`-d` がある定義は service として扱われます。
- この実装は最初のステップのコンテナを監視し、終了すると再試行します。後続ステップへは進みません。複数ステップを書いても、実質最初のステップがサービスとして動きます。
- `http.server` はコンテナの作業ディレクトリ（`/work`）を配信します。`/work` は試行ごとに作られ、サービスが動いている間は保持されますが、完了時には消えます。永続化するなら、dsn の `outputs` か名前付きボリュームを使ってください。
- 停止は F9 の「終了」または jobqd の停止です。F12 でエンドポイントと HTTP プローブを確認できます。
- `retryLimit: 2` はサービスコンテナが異常終了した際の再試行回数です。lease は service / 非 service とも実行中に 30 秒ごとに更新されるため、ここで打ち切られることはありません。実行時間を制限したい場合は `maxRuntimeSeconds` を設定します（§13.1）。

`ports` を公開しない常駐ワーカーも `service: true` で動きます（`network` の既定は `none`）:

```yaml
spec:
  service: true
  steps:
    - name: worker
      image: alpine:latest
      run: "-it"
      command: ["sleep", "infinity"]
```

### 12.3 extends

§8 の `base.yaml` と `child.yaml` を同じカタログディレクトリに置きます。`child.yaml` を再スキャンし、検証は `dry-run`、投入は `jobqtop submit --def-id child child.yaml` で行います。

この例のポイント:

- `extends: base` は `<catalog-dir>/base.yaml` を読み、子の内容でディープマージします。
- 結果は `priority: 9`、`retryLimit: 2`（継承）、`timeoutSeconds: 60`（継承）、`schedule` は親の毎日 22:00 Asia/Tokyo（マージ）、`steps` は子の 1 ステップだけ（親のステップは置換）です。
- `submit --def-id child` は 1 回分のジョブを作ります。`schedule` は登録されません。定期実行にするには、定義をカタログに置いて再スキャンし、スケジュールを同期します（§9.4）。
- `metadata.name` は `child`、定義 ID は `--def-id child` です。両方を揃えると分かりやすいです。

## 13. 実装上の注意

- `spec.rerunable` はジョブに記録され詳細画面に表示されますが、現行実装では F9 の再実行を制限する処理には使われていません。
- `steps[].condition` は文字列として受け付けますが、実行時に評価されません。条件分岐はコンテナ内のスクリプトで行ってください。
- `join` は `oe` だけが効果を持ちます。それ以外の値や省略は stdout/stderr 別ファイルです。
- `disp` の `OLD` / `NEW` / `MOD` は、いずれも「書き込み可」の判定にしか使われません。実行時のコピーや旧版保持などの違いはありません。
- `executionTime` は書式を検証しません。`2099-13-45T00:00:00Z` のような不正値でも `valid: yes` になりますが、解釈できないと `Q` のままで実行されません（即時実行ではありません）。`2026-12-01T00:00:00` のようにオフセットなしの過去時刻も、`2026-12-06T10:00:00+09:00` のように過去へ解決されるオフセット付き時刻も、検証では弾かれず投入直後に `A`（即時実行）になります。遅延を意図するなら未来の `Z` 付き時刻、即時は過去の時刻で書いてください。
- `outputs` に `disp` を省略すると読み取り専用マウントになり、書き込めません。出力には `OLD` / `NEW` / `MOD` を付けます。
- `jobqtop submit` はスケジュールを登録せず、定義本文のキャッシュも更新しません（`--def-id` の既存定義行があれば `last_submitted_at` だけ更新）。定期実行と定義一覧には再スキャンが必要です。
- カタログの再スキャンは `jobqtop` / `jobqd` 起動時と F10 `r` です。定期的な全件再スキャンはありません。
- スケジュールの `enabled` / 停止状態と実行カウンタは DB のランタイム状態が優先で、YAML の `enabled` を書き換えても既存行は変わりません。停止/再開は F10 の `p` を使います。
- イメージ許可リストと公開ポートの可否は、jobqd 起動時のポリシーが最終的に決めます。`submit` / `dry-run` の許可リストは CLI 側の設定なので、jobqd と揃えてください。
- `--allowed-root` を省略すると、`submit` / `dry-run` では dsn のルート内チェックを行いません。実行は jobqd のルートで検査されます。
- `--allowed-root` は複数指定できますが、jobqd は先頭の値だけを使います。複数ルートに依存しない構成にしてください。
- `timeoutSeconds` はジョブ全体の合計ではなく、各ステップの実行時間の上限です（ステップごとに計測）。ジョブ全体を縛りたいときは `maxRuntimeSeconds` を使います。長いジョブはステップ数を増やしすぎないか、`array` で分割する設計と併用します。
- `run` は Docker ランナー専用です。`JOBQUE_RUNNER=local` では実行時にエラーになります。ローカル実行で試すなら `run` を使わず `command` で書いてください。
- `metadata.name` はジョブ名、定義 ID はファイル名（または `--def-id`）です。`array` のジョブ名は `name[index]` になります。

### 13.1 実行時間の上限（maxRuntimeSeconds / timeoutSeconds）

lease（実行権リース、120 秒）はワーカが生きていることの証明です。実行中のジョブは
service / 非 service を問わず 30 秒ごとに期限を now+120 秒へ更新するため、処理時間が
120 秒を超えたという理由で止まることはありません（0.15.0 以降）。期限切れが効くのは、
ワーカが更新を止めた場合（デーモンの強制終了など）の回収です。

実行時間を制限したいときは、次の 2 つを使い分けます。どちらも省略または 0 で無期限です。

- `maxRuntimeSeconds`: ジョブ全体（全ステップ合計）の上限。試行ごとに計測が始まり、
  `S` 中断中は止まります。上限に達すると `max runtime exceeded`（一時失敗）になり、
  `retryLimit` があれば失敗ステップから再試行します。
- `timeoutSeconds`: 各ステップの上限。ステップごとに計測します。上限に達すると
  `timeout exceeded`（一時失敗）になります。

上限を省略したジョブは、暴走するとクラスの同時実行枠（`max_concurrent`）を占有し続けます。
長時間のバッチは `maxRuntimeSeconds` を設定するか、`array` で分割してください。

### 13.2 この版で確認したこと

この改訂では、0.9.0 の `target/debug/jobqtop` / `jobqd` と Docker を使って次を確認しました。

- この文書の完全な定義（最小構成、§4 全体、§12.1、§12.2、base を同じカタログに置いた §12.3 の child）は `dry-run` で `valid: yes`。extends は base を同じカタログに置くと `priority: 9`、`retryLimit` 継承で投入できる。
- `array: {count: 3}` の投入で 3 ジョブに展開される（テストのジョブ名は `arr3` で、`arr3[1]`〜`arr3[3]`。`array.start` の既定は 1）。
- `run: "-it"` の通常（非 service）ジョブは検証を通り、実 Docker で `[ -t 0 ]` と `[ -t 1 ]` が真（TTY 付き）で完了する（jobqd が docker CLI に pty を渡す）。
- `steps[].volumes` のジョブは実 Docker で名前付きボリュームへ書き込み、終了後に別コンテナから同じ内容を読める（`tests/e2e_docker.sh`）。ホストパスの `volumes` は検証エラーになる。
- `service: true` に `ports` は必須ではなく、公開ポートを持たない常駐ワーカーも同じ仕組みで起動・停止できる（`e2e_service.sh` で `R` → KILL → 回収を確認）。
- ネガティブ確認: 未知クラス、許可外イメージ、`volumes` のホストパス、非 service の `-itd`（`-d`）、ports ありで network none、`executionTime` と `schedule` の同時指定、`JOBQUE_` 環境変数、`..` でルート外に出る dsn、空 `steps`、image 欠落、`time` の書式不正は、いずれも検証エラーになる。
- `executionTime` は書式を検証しません。`2026-12-01T00:00:00`（オフセットなし・過去）も `2026-12-06T10:00:00+09:00` のように過去へ解決されるオフセット付き時刻も、`valid: yes` で投入直後に `A`（即時実行）になります。`2099-13-45T00:00:00Z` のような不正値は `valid: yes` でも `Q` のまま実行されません。遅延は未来の `Z` 付き時刻、即時は過去の時刻で指定してください。
- 入力 dsn が存在しない場合、jobqd は存在を検査せず、Docker がソースをディレクトリとして作る。コマンドがディレクトリを扱えるとジョブは完了し得る。
- `resources.gpu: 1` を指定しても、docker の実行引数に `--gpus` は含まれない（GPU の割当は jobque の機能ではない）。
- `submit` は 1 MiB を超える定義ファイルも受け付ける（カタログ再スキャンは 1 MiB 制限）。
- `--allowed-root` に相対パスを渡すと、jobqd の実行時解決が `/<relative>/...` 扱いになり、検証と実行でルートがずれます。実行時に dsn の解決/マウントでエラーになり、ジョブは失敗（A）します（R のまま残りません）。絶対パスか `~` 展開済みを渡してください。

---

改訂履歴: 2026-12-16、0.17.0 の依存ポリシー（`dependencyTimeoutSeconds`、`onDependencyFailure`、循環 fail-all、after 連鎖）、`array.barrier`、service 親の扱い、軽量オーケストレーションとしての位置づけを追記。／2026-12-16、0.16.0 の依存辺検査（`after` の実在・失敗親の拒否、自己依存/array の拒否、定義循環の拒否）と実行時診断（`jobqtop deps`、`dependency_stuck`/`dependency_cycle`）をフィールド表に追記。／2026-12-05、レビューに基づき構成を整理し、論理パス、executionTime、入力の存在、GPU、制限値の適用範囲、例の解説を修正。／2026-12-06、レビュー結果に基づき、配列インデックスの記述、executionTime の「Q=即時」の説明、非ゼロ終了の再試行の説明を修正。／同日、実装修正後の挙動（有効な過去時刻は実行、不正値は Q のまま、非ゼロ終了は再試行しない、相対 --allowed-root はクリーンに失敗）を反映。／2026-12-08、`steps[].volumes` フィールド（名前付きボリューム）を追加し、0.9.0 の実装に合わせて改訂。／同日、`run --entrypoint` を追加（定義側がイメージプロファイルの entrypoint より優先、0.10.0）。／同日、`run -u`/`--user UID:GID` を追加（数値のみ、uid 0 は不可、定義側がプロファイルの user より優先、0.11.0）。／同日、jobqtop 終了時に改行を出力するよう修正（0.11.1）。／2026-12-09、`run --rm`（no-op）と `command` 省略（イメージの ENTRYPOINT / CMD を実行）を追加（0.12.0）。／同日、`run` のオプション許可リストを廃止し、docker run のオプションを検証せずそのまま渡すようにした（0.13.0）。`--rm` と `--name` だけは jobque が後ろで再指定する。／同日、image まで含む完全な `run` 行ではイメージプロファイルと `--user` を適用しないようにした（0.13.1）。／同日、`-d`/`--detach` の service 限定検証を廃止し、docker と同じくそのまま渡すようにした（0.13.2）。／同日、`-d`/`-itd` を書いた定義を service ジョブとして扱うようにした（0.13.3）。／同日、image まで含む完全な `run` 行では jobque の隔離フラグ（`--user`/`--cap-drop`/`--security-opt`）を付けないようにした（0.13.4）。／同日、`run` のフラグ注入対策として危険な docker オプション（`--privileged`、`--network host`、ホストパス `-v`、`-p`、`-u 0:0` など）を検証時に拒否するようにした（0.13.5）。／2026-12-10、`run` の拒否リスト漏れを修正（`--use-api-socket`、`--pid container:`、`--ipc container:` / `--ipc shareable`、`--log-driver` / `--log-opt`、`--label jobque.*`）。`--rm` / `--name` に加えて `jobque.*` ラベルも定義の後ろで再指定する（0.13.6）。／2026-12-12、DSN テンプレート（`{index}` / `{date}` / `{attempt}` など）、`dependsOn` / `after`、失敗ステップからの再開、`steps[].secrets`（`--secrets-dir`、定義には参照のみ保存）、per-owner クォータ（`--max-running-per-owner` / `--max-active-per-owner`）を追加（0.14.0）。／2026-12-15、目的別のイメージ選定と jobque での実行形を `docs/イメージ別ジョブガイド.md` に追加し、§5.1 から参照。／同日、0.15.0 で lease が全ジョブ更新（30 秒ごと）になり 120 秒制約が無くなったため、§13.1 を実行時間の上限（`maxRuntimeSeconds` / `timeoutSeconds`）の説明に置き換え、フィールド表・制限値表・§12.2 の注記を更新。
