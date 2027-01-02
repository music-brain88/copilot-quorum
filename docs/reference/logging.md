# Logging / ログシステム

> Structured conversation logging with JSONL and tracing-based operation logs
>
> JSONL 構造化会話ログと tracing ベース操作ログの分離設計

---

## Overview / 概要

copilot-quorum のログシステムは **3 種類のログ** を分離して管理します。
それぞれが異なる目的・フォーマット・消費者を持ちます。

| ログ種別 | 目的 | フォーマット | 実装 |
|---------|------|-----------|------|
| **操作ログ** | 診断・デバッグ | 人間可読テキスト | `tracing` + `tracing-subscriber` |
| **会話トランスクリプト** | 会話記録・分析 | JSONL | `ConversationLogger` port |
| **Transport dump** | 通信デバッグ | Raw JSON-RPC | `tracing::debug!` in transport layer |

---

## 操作ログ（tracing ベース）

標準的な Rust の `tracing` エコシステムを使用した操作ログです。
人間が読むための診断メッセージで、`RUST_LOG` 環境変数または `-v` フラグで制御されます。
有効化の手順は [How to Debug with Logs](../how-to/debug-with-logs.md) を参照してください。

### 依存関係

```toml
# Cargo.toml (workspace)
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter"] }
tracing-appender = "0.2"
```

### 使い分けの指針

シナリオ別にどのログを見るべきかは [How to Debug with Logs](../how-to/debug-with-logs.md) を参照してください。

---

## 会話トランスクリプト（ConversationLogger）

### Port 定義

`ConversationLogger` は application 層の port として定義されています。
会話イベント（LLM プロンプト/レスポンス、ツール呼び出し、計画投票など）を
機械可読な構造化ログに記録します。

```rust
// application/src/ports/conversation_logger.rs

struct ConversationEvent {
    event_type: &'static str,  // "llm_response", "tool_call", "plan_generated" など
    payload: serde_json::Value, // イベント固有のデータ
}

trait ConversationLogger: Send + Sync {
    fn log(&self, event: ConversationEvent);
}
```

**設計判断**:
- `log()` は **同期的かつ non-fallible** — ロギング失敗がメイン処理を中断しない
- `Send + Sync` — 複数スレッドからの同時書き込みに対応

### NoConversationLogger（NOP 実装）

テスト用やロギング無効時の no-op 実装です。

```rust
// application/src/ports/conversation_logger.rs
struct NoConversationLogger;

impl ConversationLogger for NoConversationLogger {
    fn log(&self, _event: ConversationEvent) {}
}
```

---

## JsonlConversationLogger — JSONL 実装

`ConversationLogger` の本番実装で、1 イベントを 1 行の JSON として書き出します。

```rust
// infrastructure/src/logging/jsonl_logger.rs
struct JsonlConversationLogger {
    writer: Mutex<BufWriter<File>>,
    path: PathBuf,
}
```

### スレッド安全性

- `Mutex<BufWriter<File>>` でスレッド安全な書き込み
- **Poisoned mutex recovery**: `unwrap_or_else(|e| e.into_inner())` で、
  別スレッドの panic 後もロギングを継続（best-effort 設計）
- `Drop` で最終 flush を実行

### JSONL スキーマ

各行は以下の構造を持つ JSON オブジェクトです：

```json
{"type":"llm_response","timestamp":"2026-02-19T10:30:00.123Z","model":"claude-sonnet-4.5","bytes":42,"text":"Hello world"}
{"type":"tool_call","timestamp":"2026-02-19T10:30:01.456Z","tool":"read_file","args":{"path":"foo.rs"}}
```

| フィールド | 型 | 説明 |
|-----------|------|------|
| `type` | string | イベント種別（`event_type` から自動付与） |
| `timestamp` | string | RFC 3339 UTC タイムスタンプ（ミリ秒精度） |
| *(その他)* | any | `payload` のフィールドがフラットに展開される |

#### Payload の展開ルール

- `payload` が **JSON Object** の場合: `type` と `timestamp` がマージされ、フラットに展開
- `payload` が **非 Object** の場合: `data` フィールドに格納

```json
// Object payload → フラット展開
{"type":"llm_response","timestamp":"...","model":"test","bytes":42}

// 非 Object payload → data フィールド
{"type":"simple_event","timestamp":"...","data":"just a string"}
```

### ファイル生成

```rust
let logger = JsonlConversationLogger::new("path/to/conversation.jsonl");
// → 無い親ディレクトリを 0700 で作成（既に在る親の権限は変えない）
// → ファイルを新規に 0600 で作成。同じ名前のファイルかシンボリックリンクが在れば開かずに None
// → ファイル作成失敗時は None を返す（panic しない）
```

### ログのファイルとディレクトリの権限

ログのファイルには、プロンプトの全文が書かれます。会話ログ（`.conversation.jsonl`）に加えて、通常のログ（`.log`）にも、既定の水準（`debug`）でプロンプトの全文が書かれます。このため copilot-quorum は、ログを持ち主だけが読める権限で作ります（#373）。

| 対象 | 権限 | 扱い |
|------|------|------|
| 会話ログ・通常のログのファイル | `0600` | 作るときに権限を指定します（作った後に `chmod` しません）。同じ名前のファイルかシンボリックリンクが既に在るときは、それを開かず、警告を出してそのファイルのログなしで続けます |
| 既定の置き場（`~/.local/share/copilot-quorum/logs` など）が無いとき | `0700` | 無い親のディレクトリも `0700` で作ります |
| 既定の置き場が既に在り、権限が広いとき | `0700` に直す | 古いバージョンが `0755` で作った置き場を、起動時に `0700` に直します。置き場の中の既存のファイルの権限は 1 つずつ変えません（ディレクトリの権限で守ります） |
| 既定の置き場がシンボリックリンクのとき | 変えない | リンク先の権限は変えません。リンク先の権限が広ければ、stderr に警告を出します |
| `--log-dir` で指定したディレクトリが無いとき | `0700` | 新しく作ります |
| `--log-dir` で指定したディレクトリが既に在るとき | 変えない | 権限は変えません。権限が広ければ、stderr に警告を 1 回出します |

- 「権限が広い」とは、group か other の権限のビットが 1 つでも立っていることです（`mode & 0o077 != 0`）。数の大小では決めないので、`0555` も、書き込みのビットだけが立っている `0720` も、広いと読みます。
- 既定の置き場の権限は、最後の成分のリンクを辿らない形（`O_NOFOLLOW | O_DIRECTORY`）で開いた同じ記述子に対して読み、直します。`prepare_log_dir` は、受け取ったパスの末尾の区切りと `.` の成分を先に落とします（`logs/` と `logs/.` は `logs` として扱います）。落とさないと、`logs` がシンボリックリンクのときに、カーネルがリンクを辿ってから最後の成分に進むため、`O_NOFOLLOW` が効きません。
- 持ち主が読めない既定の置き場（`0300` など）は開けないので、ディレクトリの用意の失敗として扱います。権限は変えません。
- ディレクトリの用意（既定の置き場の権限を直す操作を含む）に失敗したときは、警告を出して、ファイルのログなしで続けます（panic しません）。
- copilot-quorum が確かめて直すのは、権限のビット（mode）だけです。ACL（macOS の ACL など）は確かめず、変えません。ログのディレクトリに付いた ACL も、新しいログのファイルが親のディレクトリから継ぐ ACL も、確かめない範囲に入ります。ACL がほかの利用者に許可を与えているディレクトリでは、ログをその利用者が読める可能性があります。
- 実装は `infrastructure/src/logging/permissions.rs` の `prepare_log_dir` と `create_private_log_file` です。

---

## `quorum_result` イベント（v1 契約）

合議レビュー（plan / action / final / pr review）の完了時に記録される構造化イベント。
JSONL・headless `review` サブコマンド stdout（#300）・Remote Control API（#302）で
**同一のレコード形状**を共有する（RFC Discussion #304）。

- **payload** = `quorum_domain::quorum::QuorumResultPayload`（`type` / `timestamp` 以外の全フィールド）
- **完全なレコード** = payload + `type` + `timestamp`。JSONL sink はこの 2 フィールドを注入する。
  それ以外の sink（stdout / RPC）は **`QuorumResultPayload::to_record(timestamp)`** で
  同一形状を生成すること — 3 面のスキーマが構造的にズレない

```json
{"type":"quorum_result","timestamp":"2026-07-04T10:30:00.123Z",
 "api_version":1,"topic":"action_review",
 "target":{"task_id":"task-1","tool":"run_command"},
 "approved":true,"rule":"majority",
 "votes":[
   {"model":"claude-opus-4.5","verdict":"approve","reasoning":"...","confidence":null},
   {"model":"gpt-5.3-codex","verdict":"reject","reasoning":"...","confidence":null},
   {"model":"gemini-3.1-pro-preview","verdict":"model_error","reasoning":"gateway timeout","confidence":null}
 ],
 "feedback":"gpt-5.3-codex: ..."}
```

`pr_review`（`copilot-quorum review`、#300）は `target` に `pr` / `title` を持ち、
moderator が投票を統合した `synthesis` と、定足数を満たしたかを表す `quorum_met`（#339）と、
投票するモデルに道具を渡したかを表す `review_tools`（`"none"` か `"read"`、#388）と、
実際に渡した道具の名前を渡した順に並べた `review_tool_names`（道具なしでは `[]`、#402）を
追加で含む（いずれも additive — 既存の plan/action/final review と debate では省略される）:

```json
{"type":"quorum_result","timestamp":"2026-07-04T10:30:00.123Z",
 "api_version":1,"topic":"pr_review",
 "target":{"pr":123,"title":"Fix the bug in login.rs"},
 "approved":true,"rule":"majority",
 "votes":[{"model":"claude-opus-4.5","verdict":"approve","reasoning":"...","confidence":null}],
 "synthesis":{"moderator":"claude-opus-4.5","conclusion":"...",
   "key_points":[],"consensus":[],"disagreements":[]},
 "quorum_met":true,"review_tools":"none","review_tool_names":[]}
```

定足数（`review.quorum`、既定は `models.review` の過半数）に満たない `pr_review` は、
`quorum_met` が `false`、`approved` が `false` になり、moderator に問い合わせないので
`synthesis` を持たない。`votes` には、応答を得られなかったモデルの `model_error` 票と、
判定行（`VERDICT: APPROVE` / `VERDICT: REJECT`）の無い応答の `no_verdict` 票（#340）も残る:

```json
{"type":"quorum_result","timestamp":"2026-12-27T10:30:00.123Z",
 "api_version":1,"topic":"pr_review",
 "target":{"pr":123},
 "approved":false,"rule":"majority",
 "votes":[
   {"model":"claude-sonnet-4.5","verdict":"approve","reasoning":"...","confidence":null},
   {"model":"unavailable-model","verdict":"model_error","reasoning":"...","confidence":null},
   {"model":"claude-sonnet-5.5","verdict":"no_verdict","reasoning":"Let me quickly check ...","confidence":null}
 ],
 "quorum_met":false,"review_tools":"none","review_tool_names":[]}
```

`debate`（`agent.strategy = "debate"`、敵対的パネル v2 #316）は `target` を
持たず、`pr_review` と同様に `synthesis` を含む。`votes` は反論台帳
（`ObjectionLedger`）の各エントリ1件につき1票（`reasoning` は
`[REBUTTAL_ID][refuted|conceded|unresolved] claim: reason` 形式）に加え、
討議全体の最終裁定を表す closing vote が末尾に1件付く:

```json
{"type":"quorum_result","timestamp":"2026-07-04T10:30:00.123Z",
 "api_version":1,"topic":"debate",
 "approved":true,"rule":"majority",
 "votes":[
   {"model":"claude-opus-4.5","verdict":"approve","reasoning":"[R1-1][refuted] cache never expires: TTL config is finite","confidence":null},
   {"model":"claude-opus-4.5","verdict":"approve","reasoning":"Write-through wins.","confidence":null}
 ],
 "synthesis":{"moderator":"claude-opus-4.5","conclusion":"Write-through wins.",
   "key_points":[],"consensus":[],"disagreements":[]}}
```

| フィールド | 型 | 説明 |
|-----------|------|------|
| `api_version` | int | エンベロープのスキーマバージョン（現在 1） |
| `topic` | string | `plan_review` / `action_review` / `final_review` / `pr_review` / `debate` |
| `target` | object? | topic 依存の対象識別（action_review: `task_id`, `tool`。pr_review: `pr`, `title`。debate では省略）。なければ省略 |
| `approved` | bool | 投票の集計結果。`quorum_met` が `false` のときは常に `false` |
| `rule` | string | 集計ルール（現在は `majority` 固定） |
| `votes[].verdict` | string | `approve` / `reject` / `abstain` / `model_error` / `no_verdict`（pr_review のみ、additive、#340） / `timed_out`（pr_review のみ、additive、#405） |
| `feedback` | string? | 否決時の rejection feedback 集約。承認時は省略 |
| `synthesis` | object? | moderator による統合レビュー（pr_review / debate のみ。`moderator`, `conclusion`, `key_points`, `consensus`, `disagreements`）。`quorum_met` が `false` の pr_review と、`quorum_met` が `true` でも統合役が上限の時間の内に返さなかった・統合役のセッションの作成や応答がエラーになった pr_review（#405）では省略 |
| `quorum_met` | bool? | 設定した `models.review` から定足数（`review.quorum`）以上の cast 票が投じられたか（pr_review のみ、#339）。他の topic では省略 |
| `review_tools` | string? | 投票するモデルに渡した道具。`"none"`（道具なし）か `"read"`（`read_file`・`glob_search`・`grep_search`）で、審査に使った `review.tools` の値（pr_review のみ、#388。headless `review` は道具なしでも `"none"` を出す）。他の topic と、#388 より前の記録では省略 |
| `review_tool_names` | string[]? | 投票するモデルに実際に渡した道具の名前を、渡した順に並べた配列（#402）。道具ありの既定は `["read_file","glob_search","grep_search"]`（定義に審査の票に渡してよい印が付いた道具）、道具なしでは `[]`。`review_tools` と必ず一緒に出る。他の topic と、#402 より前の記録では省略 |
| `votes[].tool_report` | object? | 道具ありの票の、道具の呼び出しの記録（pr_review のみ、additive、#396）。形は下の「`votes[].tool_report` の形」を参照。道具なしの票、タスクが panic した票、締切の後の安全網で止めた `timed_out` の票（#405）、他の topic と、#396 より前の記録では省略 |

**注**: `pr_review` を JSONL に発行する `RunReviewUseCase` は `target` を持たずに publish する
（review 対象の PR 番号/タイトルは呼び出し元の CLI 層のみが知っている一時情報のため）。
`copilot-quorum review --output json` の stdout はここに `target` を合成してから出力する —
JSONL の監査ログと stdout の最終契約とで `target` の有無が異なるのは意図的な実装判断。

**verdict のセマンティクス**: 分母に入るのは cast された票（`approve` + `reject`）のみ。
`abstain` / `model_error` / `no_verdict` / `timed_out` は可視化のために記録されるが集計には影響しない
（モデル不達や判定行の無い応答や時間切れが否決に化けない）。`no_verdict` と `timed_out` は pr_review だけが出す。
`timed_out` は、票を待つ時間の上限（`review.vote_timeout_secs`、既定 300 秒）までに応答を返さなかった票で、
`reasoning` には決まった文（`[copilot-quorum] This vote timed out: ...`）だけが入り、モデルが途中で書いた文は
残らない（#405）。提供元が返す時間切れ（Copilot のセッションの作成の 30 秒など）は、今までどおり
`model_error` になる。pr_review の定足数（`quorum_met`）も、`timed_out` の票を投じられた票に数えない。
pr_review の票は応答の判定行（`VERDICT: APPROVE` / `VERDICT: REJECT`）だけから読み、
判定行が無い応答と判定行が食い違う応答は `no_verdict` になり、`reasoning` に応答の全文が残る。
plan / action review の票も、応答の判定行（`VERDICT: APPROVE` / `VERDICT: REJECT`）だけから読む（#358）。
ただし plan / action review は high-risk の道具の前の関門なので、判定行が無い応答と判定行が食い違う応答を
`no_verdict` でなく `reject` にし、`reasoning` に応答の全文を残す。final review の票は判定行を使わず、
応答に `SUCCESS` の語が在り、`PARTIAL` と `FAILURE` の語が無いときだけ `approve` にする（読み方は変えていない）。
cast 票を数える利用者は `approve` と `reject` だけを数える（除外する値を並べて数えると、
値が足されたときに非 cast の票を数えてしまう）。plan / action / final review では、全票が非 cast の場合は
レビュー自体がエラー（`QuorumFailed`）になる。pr_review では、cast 票の数を設定した
`models.review` のモデル数に対する定足数と比べ、満たさなければ `quorum_met: false` の
レコードを出す（全票が非 cast の場合も同じ。#339）。

**`votes[].tool_report` の形**（#396）: headless `review` を道具あり（`review.tools = read`）で流すと、
道具ありの経路を通った票は、呼び出しが 0 件でも `tool_report` を持つ。copilot-quorum は、この記録を
票のループが持つ値だけから作り、モデルの文は読まない。`api_version` は 1 のままで、道具なしの票には欄が無い。

```jsonc
"tool_report": {
  "ending": "final",
  "executed": 3,
  "after_limit": 0,
  "not_available": 1,
  "calls": [
    {"tool": "grep_search", "pattern": "fn collect_files", "path": "infrastructure", "file_pattern": "*.rs", "status": "ok"},
    {"tool": "read_file", "path": "infrastructure/src/tools/search.rs", "offset": 360, "limit": 50, "status": "ok"},
    {"tool": "read_file", "path": "no/such/file.rs", "status": "error"},
    {"tool": "run_command", "status": "not_available"}
  ]
}
```

| フィールド | 型 | 説明 |
|-----------|------|------|
| `ending` | string | 票のループの終わり方。`final`（道具を呼ばない応答で終わり、その応答から判定行を読んだ）/ `cut_off`（上限の後も道具を呼び続けたので打ち切った。票は `no_verdict`）/ `no_final_answer`（道具を呼んだ後の最後の応答に文が無い。票は `no_verdict`）/ `error`（ゲートウェイのエラーでループが止まった。票は `model_error`）/ `timed_out`（票を待つ時間の上限までにループが終わらなかった。票は `timed_out`、#405） |
| `executed` | int | 道具を実行した呼び出しの数（`status` が `ok` か `error`） |
| `after_limit` | int | 道具のターンの上限の後なので、実行せずに答えた呼び出しの数（`status` が `after_limit`） |
| `not_available` | int | 渡していない名前なので、実行せずに答えた呼び出しの数（`status` が `not_available`） |
| `calls` | array | 呼び出しの一覧。モデルが呼んだ順に並ぶ。長さは `executed`・`after_limit`・`not_available` の和 |
| `calls[].tool` | string | モデルが呼んだ道具の名前 |
| `calls[].status` | string | `ok`（実行して成功）/ `error`（実行して失敗）/ `not_available`（渡していない名前なので実行しなかった）/ `after_limit`（上限の後なので実行しなかった。渡していない名前の呼び出しも、上限の後ならこちらになる） |
| `calls[].path` ほか | string? / int? | 呼び出しの引数のうち、下の表が名指すもの |

記録する引数は、道具の名前だけで決まる（`status` には依らない）。どの引数を記録するかは、票に渡した道具の
定義に付いた印（`ReviewReadMark`）が持ち、票に渡していない名前の呼び出しは引数を記録しない（#402）。
既定の 3 つの道具が記録する引数は次のとおり:

| 道具 | 記録する引数 |
|------|-------------|
| `read_file` | `path`（string）、`offset`（int）、`limit`（int） |
| `glob_search` | `pattern`（string）、`base_dir`（string） |
| `grep_search` | `pattern`（string）、`path`（string）、`file_pattern`（string） |
| ほかの名前 | なし（`tool` と `status` だけ） |

引数の欄は、モデルが渡した値をそのまま出す。モデルが渡さなかった引数と、型が表と違う引数は、欄ごと省く。
`read_file` の `offset` と `limit` も、`read_file` の引数の値をそのまま出す。現在の `read_file` は `offset` を
1 始まりの行番号（最初に出す行の番号）として読む（`infrastructure/src/tools/file.rs` の `read_file_definition`）。`read_file` は、0 以下の `offset` を 1 に、範囲の外の `limit` を 1〜2,000 に読み替えるが、記録するのは読み替える前の、モデルが渡した値である。
`path` と `pattern` はモデルが書いた文字列なので、ホームの下の絶対パスや差分に在った値が入ることがある。
copilot-quorum は、`reasoning` と同じく、これらを変換せずに出す。

打ち切り（`ending: "cut_off"`）を起こした最後の応答の呼び出しは、`calls` に載らない。copilot-quorum は、
その呼び出しを実行も返答もしないからである。タスクが panic した `model_error` の票は、記録がタスクの中で
失われるので、`tool_report` を持たない。ゲートウェイのエラーで止まった票（`ending: "error"`）は、
エラーより前の呼び出しを `calls` に持つ。上限の時間を超えた票（`ending: "timed_out"`、#405）は、票が止まるまでに
道具が返った呼び出しを `calls` に持つ。組み込みの読み取りの道具は同期的に走るので、票は道具が走っているあいだは
止まらない。呼び出しは道具が返った直後に記録し、票はその後の最初の待ちで止まるので、上限の時刻に道具が実行中だった
呼び出しも、道具が返れば `calls` に載る。締切から 5 秒たっても終わらないので安全網で止めた票は、panic の票と同じく、
記録がタスクの中で失われるので `tool_report` を持たない。

25 件の呼び出しを持つ票の記録は、stdout の JSON（`--output json` の pretty な出力）を約 5.1KB、
JSONL の 1 行を約 2.8KB 増やす（引数の長さによる。`cli/src/review.rs` の
`json_record_size_of_a_vote_with_25_tool_calls` で測った値）。

このイベントは `EventPublisher` 継ぎ目（`application/ports/event_publisher.rs`）経由で
発行され、JSONL（`ConversationLogEventPublisher`）と Lua の `QuorumResult` イベント
（`ScriptEventPublisher`）へファンアウトされる。

---

## Architecture / アーキテクチャ

### レイヤーマッピング

```
┌──────────────────────────────────────────────────┐
│  application (port)                               │
│                                                   │
│  ConversationLogger trait                         │
│  ConversationEvent struct                         │
│  NoConversationLogger (NOP)                       │
│                                                   │
├──────────────────────────────────────────────────┤
│  infrastructure (adapter)                         │
│                                                   │
│  JsonlConversationLogger                          │
│    └── Mutex<BufWriter<File>>                     │
│         └── .conversation.jsonl                   │
│                                                   │
├──────────────────────────────────────────────────┤
│  tracing (orthogonal)                             │
│                                                   │
│  tracing::info!/warn!/debug!                      │
│    └── tracing-subscriber (env-filter)            │
│         └── stderr / file                         │
│                                                   │
└──────────────────────────────────────────────────┘
```

### 2 つのログの位置づけ

```
                    ConversationLogger          tracing
                    ──────────────────         ────────
目的:               会話の完全な記録            診断・デバッグ
フォーマット:       JSONL (機械可読)            テキスト (人間可読)
消費者:             分析ツール、再生            開発者
制御:               コード内の log() 呼び出し   RUST_LOG 環境変数
失敗時:             サイレント無視              サイレント無視
レイヤー:           application port            横断的関心事
```

---

## Source Files / ソースファイル

| File | Description |
|------|-------------|
| `application/src/ports/conversation_logger.rs` | ConversationLogger trait, ConversationEvent, NoConversationLogger |
| `infrastructure/src/logging/mod.rs` | Module re-exports |
| `infrastructure/src/logging/jsonl_logger.rs` | JsonlConversationLogger (JSONL 実装) |
| `infrastructure/src/logging/permissions.rs` | ログのディレクトリ（0700）とファイル（0600）を用意する `prepare_log_dir` / `create_private_log_file` |


## Related / 関連

- [How to Debug with Logs](../how-to/debug-with-logs.md) - ログの有効化と使い分け
- [Transport Reference](./transport.md) - transport dump の発生源

<!-- LLM Context: ログシステムは 3 分割設計: (1) tracing ベース操作ログ (RUST_LOG 制御), (2) ConversationLogger port による JSONL 会話トランスクリプト, (3) transport dump。ConversationLogger は application 層の port で、log() は同期・non-fallible（best-effort）。JsonlConversationLogger が infrastructure 層の実装で、Mutex<BufWriter<File>> によるスレッド安全な JSONL 書き出し。各行は type + timestamp + フラット展開された payload。NoConversationLogger はテスト用 NOP。主要ファイルは application/src/ports/conversation_logger.rs と infrastructure/src/logging/jsonl_logger.rs。 -->
