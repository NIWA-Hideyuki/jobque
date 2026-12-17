# セキュリティレビューと対応（Rust版 jobque）

対象: `/home/ユーザ/hermes-project/jobque/jobque`
実施日: 2026-11-29
最終更新: 2026-12-17（0.17.1: レビュー修正。rerun/hold 二重実行、secret argv、メールヘッダ注入、再起動 R/S、自己依存、API secret 許可リスト、restore WAL、資源フラグ、HTTP 上限、sendmail タイムアウト、executionTime オフセット）

## 脅威モデル

- 同一ホストの他ユーザーによる UDS/DB/ファイルへの介入
- 悪意ある YAML 定義（job 作者）による Docker フラグ注入・ホストファイルアクセス・リソース枯渇
- コンテナ内部からの脱出、bind mount の濫用、ホスト UID での読み書き
- ネットワーク経由の露出（サービスジョブの公開ポート）
- 巨大入力・大量ジョブ・無限再帰による DoS

SQL/シェルインジェクションは監査の結果、検出されなかった（全クエリが `params!` パラメータ化、
実行は `Command::new` + argv でシェルを通さない）。

## DSN（Data Source Name）の位置づけ

DSN は「データの置き場所」を表す論理パスで、データベースの接続文字列ではない。`inputs` / `outputs` の `dsn`、ジョブの `output` / `error` に使い、`--allowed-root` 配下のホストパスをコンテナへ渡すための正規の手段。`run` は通常の docker オプションを受け付けるが、ホストパスの bind mount・`--privileged`・`--network host` などは検証で拒否する（0.13.5 で注入対策を再導入し、0.13.6 で `--use-api-socket` などの漏れを追加拒否）。DSN がホストパスを渡す唯一の正規経路である点は変わらない。それでも定義の信頼境界（カタログを書ける人）は重要。

- DSN は allowed-root の外に出られないことを、検証時（`parse_ds` / `path_allowed`）と実行時（`prepare_dsn` / `resolve_logical`）の両方で確認する。`.jobque` の予約、`..` の正規化、全コンポーネントの symlink 検査、最終パスの `O_NOFOLLOW` 付き 0600 作成、ディレクトリ 0700 が対応。
- 脅威: `..` によるルート外脱出、symlink 経由の外向きのマウント／書き込み、存在しない入力のディレクトリ作成、allowed-root 内への意図しない書き込み。DSN の宣言は定義ファイル側にあるため、YAML を書ける人（定義の信頼境界）と allowed-root のスコープが重要。
- DSN はそれ自体がサンドボックスではない。allowed-root 内に機密データがあると、定義がそれを inputs / outputs に宣言した場合にコンテナへ渡る。allowed-root は専用ディレクトリに絞り、0600 / 0700 の権限を維持する。

## 修正した問題

### 制御面（外部からの侵入）

| 問題 | 対応 |
| --- | --- |
| UDS が 1 接続の無応答で全体停止（実証済み） | 接続ごとにスレッドを起動、read/write timeout 2 秒、要求行を 4096 バイトに制限 |
| `SO_PEERCRED` 失敗時に uid=MAX で継続（fail-open） | 失敗時は返信せず切断（fail-closed） |
| 古いソケットの無条件削除・親ディレクトリ権限 | `symlink_metadata` でソケットかつ自己所有のみ削除、親を 0700、bind 後ただちに 0600、bind 失敗でサーバを落とさない |
| DB パスがシンボリックリンクを追従し chmod していた（実証済み） | `symlink_metadata` でシンボリックリンク拒否、O_NOFOLLOW、作成時 0600、親 0700 |
| restore が行数一致だけで不正バックアップを許容／検証とコピーが別オープン（TOCTOU） | バックアップ時に SHA-256 サイドカを作成、restore は O_NOFOLLOW で一度だけ open してダイジェスト検証、同じ fd からコピー |
| restore の稼働判定が `Ok(String)` のみ | 応答が厳密に `OK running` であることを要求 |
| 監査ログが無制限／LIKE ワイルドカード注入／参照に LIMIT なし | 100 万行で古い行を削除、`LIMIT 1000`、def_id の `%`/`_` をエスケープ |
| `--allow-local-runner` が無くても環境変数だけでホスト直接実行可能 | jobqd の明示フラグを必須化（既定拒否）、`RunnerConfig.allow_local` を追加 |

### コンテナ境界（コンテナ内からの攻撃）

| 問題 | 対応 |
| --- | --- |
| `step.image: "--privileged"` による Docker オプション注入（致命的） | イメージ名を厳密検証（先頭 `-`・空白・メタ文字を拒否、`name[:tag]` / `name@sha256:` / registry:port 形式のみ） |
| DSN/output/error のシンボリックリンクで allowed-root 外をマウント／書き込み（実証済み） | 検証時・実行時の両方で canonicalize と全コンポーネントの symlink 検査、O_NOFOLLOW / O_CREAT 0600、ディレクトリ 0700 |
| リソース制限が未適用で CPU/メモリ/PID/ディスクを枯渇可能 | `--cpus`, `--memory`, `--memory-swap`, `--pids-limit 256`, `--storage-opt size=512m` を付与。定義の `run` 行が同じフラグ（`--cpus` / `--memory` / `--memory-swap` / `--pids-limit` / `--storage-opt`）や `--oom-kill-disable` を再指定した場合は検証で拒否する（docker は最後の値を採用するため、定義側の値で上限を無効化できてしまう） |
| `--label` が無く孤立コンテナを回収できない／失敗時にコンテナが残る | `jobque.job_id` / `jobque.attempt` ラベルと決定的なコンテナ名を付与、全失敗経路で stop + rm -f |
| ログが 0664・scratch が 0775（実証済み） | ログ 0600、scratch ディレクトリ 0700（起動時の作成経路も修正） |
| 環境変数キー未検証・ステップ間で secret が漏れる懸念 | キーを `[A-Za-z_][A-Za-z0-9_]*` に制限、予約 `JOBQUE_*` を拒否、サイズ上限 |
| `run` / `steps[].volumes` 経由の docker フラグ注入（`--privileged`、`--mount`、`--network host`、ホスト bind mount など） | 0.13.0 で `run` の許可リストを廃止し、docker run のオプションを無検証でそのまま渡す（運用判断）。jobque が強制するのは、コンテナ追跡のための `--rm` / `--name` / `jobque.*` ラベルの再指定、image の許可リスト検証、そして危険フラグの拒否（`--privileged`、`--cap-add`、`--security-opt`、`--device`、`--network host`、`--mount`、ホストパス `-v`、`--env-file`、`-p`、`-u 0:0`、`--restart`、`--gpus`、`--use-api-socket`、`--pid container:`、`--ipc container:` / `--ipc shareable`、`--log-driver` / `--log-opt`、`--label jobque.*` など。0.13.6）。定義の `--network bridge|none` / `--entrypoint` / `--hostname` などは jobque の既定より優先される。資源系（`--cpus` / `--memory` / `--memory-swap` / `--pids-limit` / `--storage-opt`）と `--oom-kill-disable` は定義から再指定できない。`-d` はそのまま渡り、detach する定義は service として追跡される。`steps[].volumes` は従来どおり `NAME:CONTAINER[:ro|rw]` の名前付きボリューム限定で、実行時にも再検証。`-i`/`-t` は全ジョブで許可し（非 service は jobqd が docker CLI に pty を渡す）。`--allow-local-runner` 時は `run` / `volumes` を拒否。image まで含む完全な docker run 行では `--user`・イメージプロファイル（entrypoint/user/env）・jobque の隔離フラグ（`--cap-drop ALL`、`--security-opt no-new-privileges`）を適用せず、イメージの USER / entrypoint / 既定 capability
 がそのまま使われる（0.13.4）。定義の信頼境界（カタログ 0600/0700 を書ける利用者）が実質的な防御であり、`run` を書ける定義は jobqd 実行ユーザーで `docker run` できるのと同じ権限を持つ |
| `run` の拒否リスト漏れ（0.13.6 で追加確認、すべて実証済み）: `--use-api-socket` がホストの Docker API ソケットをコンテナへ bind mount し、ジョブから `/version` を取得できた（`Server: Docker/29.1.3`）。`--pid container:` で他コンテナの PID 名前空間に参加し、同一 UID の `/proc/1/environ` と `/proc/1/root/...` を読めた。`--label jobque.job_id=` で追跡ラベルを詐称できた。`--log-driver` / `--log-opt` でホスト側のログ送信先を選べた | `--use-api-socket`、`--pid container:`、`--ipc container:` / `--ipc shareable`、`--log-driver` / `--log-opt`、`--label jobque.*` を追加拒否。`--rm` / `--name` に加えて `jobque.job_id` / `jobque.attempt` を定義オプションの後ろで再指定する（二重防御）。回帰は `src/docker_run.rs` の単体テスト、`tests/security_e2e.sh`、`tests/e2e_docker.sh`（0.13.6） |

### ネットワーク

- サービスジョブの `bind: 0.0.0.0` は仕様 7-22 で明示時の設計選択として残した。全インターフェース公開になるため、必要なら 127.0.0.1 のみに制限する運用を推奨。
- UDS のみで制御面を提供し、TCP リスナーは持たない。F12 の HTTP プローブは 1 回だけ実行し、接続先は定義内のポート（127.0.0.1/localhost/0.0.0.0 に制限）に限られる。

### リソース枯渇／パストラバーサル

| 問題 | 対応 |
| --- | --- |
| `spec.extends: ../../...` でカタログ外の YAML を読取（実証済み） | ID 検証＋canonicalize による包含チェック、深さ上限、シンボリックリンク拒否 |
| def id をファイル名に連結して任意の `.yaml` を作成／削除 | `util::validate_id` による厳密検証とカタログ配下チェック |
| `write_file_atomic` の予測可能な一時名と symlink 追従 | ランダムサフィックスの O_EXCL / O_NOFOLLOW 0600 一時ファイル＋fsync＋rename |
| 定義ファイルが数 GB でも読込む | 1 MiB 上限（rescan / save / quick submit / extends） |
| `array.count: i64::MAX` で Vec 確保時に OOM | 上限 10000 と checked 演算 |
| `timeoutSeconds` / `retryLimit` / `maxRuns` / `interval` が無制限 | 上限 2592000 / 100 / 100000 / 31536000（0 は無期限として維持） |
| steps / env / command / dsn / ports の数とサイズが無制限 | steps 64、env 100 エントリ、command 1024 引数、各配列 64、サイズ上限 |
| `log_tail` が 100 MiB を全読込 | 末尾 1 MiB だけ seek して読み、表示 20 行に制限 |
| metrics がシンボリックリンクを追従して上書き | O_EXCL / O_NOFOLLOW 0600 の一時ファイル＋rename |
| audit_log と definition_revisions が無制限 | 監査は行数キャップ、参照は LIMIT、リビジョンは定義ごとに最新 20 世代 |

## 0.17.1 レビュー修正（2026-12）

実測で再現した不具合と、コード確認で確定した防御不足を修正した。回帰は `tests/` の各スイートに追加している。

| 問題 | 対応 |
| --- | --- |
| 実行中ジョブの rerun が同じ行を Q に戻し、ワーカーが二重 dispatch される（実証済み） | `rerun_job` は R/S を拒否し、UPDATE にも `state NOT IN ('R','S')` を付ける。hold は Q/W/T/H のみ許可し、terminal を復活させない。 |
| secret 値が `docker run -e KEY=VALUE` で argv に載り、同一ホストの他ユーザーが `ps` で読める（実証済み） | argv には `-e KEY` だけを置き、値は docker CLI の環境変数（`Command::envs`）で渡す。回帰は `tests/integration.rs` の `secret_values_are_in_the_docker_environment_not_argv`。 |
| ジョブ名の改行でメール `Subject:` ヘッダを注入できる（実証済み） | `metadata.name` は制御文字・U+2028/U+2029 を検証で拒否（256 文字上限）。通知側でも `header_safe` で防御的に空白化する。 |
| API の submit トークンが `--secrets-dir` の任意 secret を参照できる | トークン JSON の任意フィールド `secrets` を許可リストにし、`admin` 以外は列挙された参照名しか使えない。`tests/e2e_api.sh` で 403 を確認。 |
| restore が旧 `-wal` / `-shm` を残し、バックアップ後の行が復活する（実証済み） | 置換前に sidecar を削除し、行数確認の read-only open が作る空 sidecar も削除する。`tests/e2e_conformance.sh` で復活しないことを確認。 |
| 再起動後、lease が生きている R/S 行がワーカーなしで残る（実証済み） | 起動時に docker の R/S をコンテナ停止＋attempt 更新で再キューする。ローカルランナーは旧子プロセスを安全に特定できないため、二重実行を避けて A/-1 でアーカイブする。`run_job` の setup エラーも fail() で終端化する。 |
| 自己依存（`dependsOn: 自分の定義`）を2本同時投入すると相互待ちになり、循環として両方 125 になる（実証済み） | 自己依存の辺は `seq < 現在` の直前の実行を親にする。`concurrent_self_dependency_waits_for_the_previous_run_not_the_newest` で直列化を確認。 |
| HTTP API が認証前に最大 1 MiB を読み、接続ごとに無制限スレッドを起動する | 同時接続 128 上限と、リクエスト全体 10 秒の deadline を追加。超過は 503 / 400 で閉じる。 |
| sendmail がハングすると `deps::scan`（メインループ）が止まる | sendmail の wait を 10 秒で打ち切り、kill する。 |
| service の `docker run -d` 待ちが lease 更新ループ外で、pull が長いと起動直後に lease expired になる | 起動フェーズだけ lease を最低 600 秒に延長し、container id 取得後に通常値へ戻す。 |
| complete と archive が別トランザクションで、間でクラッシュすると C が残り依存子が永久待ちになる | 成功時は A への UPDATE と audit を1トランザクションにまとめ、起動時は残った C を A に完了させる。 |
| 定期実行の submit 失敗が for ループ全体を止め、他の due スケジュールも発効しない／同一 schedule を連打する | submit 失敗はログして次の occurrence へ進め、他の schedule の処理を続ける。 |
| `executionTime` の `+09:00` が UTC 文字列との辞書順比較で遅延する（実証済み） | `tick_transitions` は RFC3339 を epoch に変換して比較する。`e2e_deps.sh` にオフセット付きの期限テストを追加。 |
| 定義の `metadata.name` が長大・制御文字を含める | 256 文字上限と制御文字拒否。jobqtop の表示崩れも防ぐ。 |

## 検証結果

`tests/security_e2e.sh` と `tests/e2e_service.sh` で以下を実測（すべて PASS）:

0.13.6 のレビューでは、修正前に `--use-api-socket`（ホスト Docker ソケットの `/version` 取得）、`--pid container:`（他コンテナの `/proc/1/environ` と `/proc/1/root` の読取）、`--label jobque.job_id=`（追跡ラベルの詐称）を実コンテナで再現し、修正後に拒否されることを確認した。

- `image: --privileged` の拒否
- `run` の危険フラグの拒否（`--use-api-socket`、`--pid container:`、`--ipc container:` / `--ipc shareable`、`--log-driver` / `--log-opt`、`--label jobque.*`）と、通常の `--label`・名前付き `-v` の受理
- DSN のシンボリックリンク脱出の拒否（検証時）
- 予約環境変数 `JOBQUE_JOB_ID` の拒否
- `array.count: 999999` の拒否
- `extends: ../../../etc/passwd` の拒否
- `--allow-local-runner` 無しのローカルランナー起動拒否
- 無応答クライアントがいても UDS が応答する
- ソケット 0600／親ディレクトリ 0700／ログ 0600／scratch 0700
- HTTP API のトークン漏洩・ロール逸脱・トークンファイルの権限・非ループバック公開
- webhook/メール通知のヘッダ注入・内部 URL への SSRF（宛先は運用者設定のみ）
- backup サイドカの生成と、サイドカ欠失時の restore 拒否
- 許可リスト外イメージの拒否と `--allowed-image` による許可
- ユーザー実行時追加（`jobqtop image add/remove`）の反映と削除後の拒否、`--no-user-images` による無効化
- 0.0.0.0 公開の既定拒否と `--allow-public-ports` による許可
- 実サービスコンテナへの HTTP 200 到達と UDS KILL 後のクリーンアップ

その他の検証: `cargo test` 116 件（lib 75 + jobqtop 4 + integration 37）、`tests/e2e.sh`, `e2e_control.sh`, `e2e_deps.sh`, `e2e_docker.sh`,
`e2e_user_images.sh`, `e2e_conformance.sh`, `security_e2e.sh`, `e2e_service.sh`, `e2e_api.sh`, `tui_pty.py`, `tui_header_pty.py`, `tui_conformance_pty.py`,
`tui_defs_pty.py` すべて通過。
ステージング install で実 DB は不変。

## HTTP API（0.14.0）

- 認証: `Authorization: Bearer <token>`。トークンは JSON ファイル（0600 の通常ファイル、
  symlink 不可）からリクエストごとに再読込し、比較は定数時間。ロールは `view` / `submit` /
  `admin`。`submit` は自分の job の cancel/rerun のみ、`admin` は全 job。
- 公開範囲: `--http-listen` 指定時、既定ではループバックのみ。`0.0.0.0` 等は `--allow-public-api` が必須。
  TLS は終端しない（リバースプロキシ前提）。
- 入力: YAML は CLI と同じ `parse_with_extends` と `SecurityPolicy::validate_spec` を通る。
  DSN テンプレートの未知プレースホルダ、`.jobque` 予約（`.jobque.local` を除く）は拒否。
- secret: `--secrets-dir` は 0700 の実ディレクトリ、ファイルは symlink 不可・通常ファイル・
  group/world 読み取り不可（0600 など）・64 KiB 以下。値は DB/監査ログに保存しない。キーは `JOBQUE_` を拒否。
- 通知: webhook は http/https のみ、5 秒タイムアウト。メールは改行を含む宛先を拒否。
  宛先は jobqd の起動フラグのみで、YAML から任意 URL を指定できない。
- 回帰: `tests/e2e_api.sh`（401/403/201、SDK、ロール、DSN テンプレート、依存、再開、secret、cancel、通知）。

## 追加対応（残リスクの解消）

- 任意イメージ実行: `src/policy.rs` にイメージ許可リストを導入。既定は
  `alpine` / `alpine:latest` / `alpine:3.20` / `python:3.12-alpine` のみ。
  `--allowed-image REF`（繰り返し）または `--image-allowlist PATH` で上書き。
  jobqtop のサブコマンド・TUI 手動 submit / dry-run と jobqd の実行時で二重に検証。
  実行時のユーザー追加（`jobqtop image add`）は DB の `allowed_images` テーブルに
  正規化・検証済みの値だけを保存し、jobqd がジョブ実行ごとに再読込する。監査は
  `image_add` / `image_remove`。jobque のスレットモデル（DB・ソケット 0600 の
  単一 UID 運用、コンテナは `--cap-drop ALL` + no-new-privileges + 非 root）では
  デーモン所有者 UID と同等の主体に限られるが、厳格運用は jobqd と jobqtop の双方に
  `--no-user-images` を渡して起動時リストのみに限定できる。
- 0.0.0.0 公開: 既定で拒否。`--allow-public-ports` を指定した場合のみ許可。
  127.0.0.1 / localhost の公開は従来どおり許可。
- デーモン UID の継承: jobqd は root での起動を既定で拒否（`--allow-root` で明示許可）。
  `--container-uid` / `--container-gid` は任意指定で、未指定時はデーモン UID を使用
  （非 root プロセスから別 UID への chown は Linux で許可されないため、
  実用的な境界として「デーモン自体を非特権化」を採用）。定義の `run -u` / `--user` は
  この既定を上書きできる（docker と同じ書式。0.13.0 以降は uid 0 も書けるため、root を
  許すかどうかは定義の信頼境界に委ねる）。UID を変えたジョブは 0600/0700 の
  dsn / scratch を書けない（機能上の制約であり、境界の緩和ではない）。
- 実 HTTP 到達 E2E: `tests/e2e_service.sh` を追加し、実コンテナ（python:3.12-alpine）の
  公開ポートへ HTTP 200 を確認、UDS KILL 後の停止・コンテナ削除まで検証。

## 残る設計上のリスク

- 許可リスト内のイメージは任意タグ／任意コマンドを実行できる（`alpine:*` のような
  パターン指定も可能）。完全な固定には `@sha256:` ダイジェスト指定を運用で徹底する。
- `--allow-public-ports` / `--allow-root` / `--allow-local-runner` は明示的な昇格手段として残す。
- 定義の `run` は危険フラグを検証で拒否するが、image まで含む完全な行はイメージの
  USER（root のこともある）と entrypoint・既定 capability で動く（0.13.4）。定義を書ける
  利用者は実質的に jobqd と同じ docker 権限の一部を持つため、カタログの 0600/0700 を守る。カタログへの書き込み権限が事実上の root 相当になるため、
  信頼できる定義だけを置き、カタログの 0600/0700 を維持する。
- bridge ネットワーク自体は機能として残る（`network: none` が既定）。
