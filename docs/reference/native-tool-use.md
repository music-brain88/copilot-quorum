# Native Tool Use API / ネイティブツール呼び出し API

> Structured tool calling via LLM provider APIs — the sole tool execution path
>
> LLM プロバイダー API による構造化ツール呼び出し — 唯一のツール実行パス

---

## Overview / 概要

Native Tool Use API は、LLM にツール定義を **API パラメータとして構造化データで渡し**、
ツール呼び出しを **構造化レスポンスから直接抽出する** 仕組みです。
copilot-quorum の**唯一のツール実行パス**として機能します。

| 特徴 | 説明 |
|------|------|
| ツール名の正確性 | API がツール名を強制 → ハルシネーション**不発生** |
| 構造化データ | テキストパース不要 → `ContentBlock::ToolUse` から直接抽出 |
| トークン効率 | ツール定義は API パラメータ → プロンプト埋め込み不要 |
| マルチターン対話 | ループで継続的にツール実行（`send_with_tools` → 実行 → `send_tool_results` → ...） |

Native Tool Use API は、Anthropic の `tool_use`、OpenAI の `function_calling` に対応した
業界標準のツール呼び出しプロトコルです。copilot-quorum はこの両方を同一の `LlmSession` trait で
抽象化し、プロバイダーに依存しないツール呼び出しを実現します。

---

## Implementation Overview / 実装概要

### Architecture / アーキテクチャ

copilot-quorum は **Native Tool Use API** を唯一のツール呼び出しパスとして使用します。

```
LlmSession
    │
    └── Native Tool Use API (唯一のパス)
        │
        ├── ToolSchemaPort  → ツール定義を JSON Schema に変換
        ├── send_with_tools → API パラメータとして JSON Schema で送信
        ├── ContentBlock::ToolUse → レスポンスから直接抽出
        ├── execute tools   → Low-risk 並列 / High-risk 順次+Review
        └── send_tool_results → ToolResultMessage で結果返送
```

### CopilotSession 実装

Copilot CLI プロバイダーでの Native Tool Use 実装は、内部的に**別セッション**を作成する仕組みです：

```
CopilotSession
├── session_id: "main-session"       ← テキスト Q&A 用
├── channel: SessionChannel          ← メインセッションの受信チャネル
└── tool_session: Option<ToolSessionState>
    ├── session_id: "tool-session"   ← ツール対話専用（tools パラメータ付き）
    ├── channel: SessionChannel      ← ツールセッションの専用チャネル
    └── pending_tool_call: Option<PendingToolCall>
        └── request_id: u64         ← JSON-RPC リクエスト ID（結果返送時に使用）
```

**ライフサイクル**：

1. `send_with_tools()` → `create_tool_session_and_send()` が呼ばれる
2. `router.create_session(params_with_tools)` で tools 付きの新セッションを作成
3. `router.request(session.send)` でプロンプトを送信
4. `tool_channel.read_streaming_for_tools()` でレスポンスを読み取り
   - `StreamingOutcome::Idle` → テキストレスポンス（`StopReason::EndTurn`）
   - `StreamingOutcome::ToolCall` → ToolSessionState を保存、`StopReason::ToolUse` を返却
5. `send_tool_results()` → 保存された `pending_tool_call` の `request_id` で JSON-RPC レスポンスを返送
6. 次の `read_streaming_for_tools()` で再びツール呼び出しまたは終了を待機

**system message の渡し方**：組み込みの道具をすべて無効にするテキスト専用セッション(`new_text_only`。審査役(`review.tools` が `"none"` のときの `review` の票を含む)、`review` の統合役、Agent の実行の要約、`/init` の分析と統合が使う)は、`session.create` の `systemMessage` を `mode: "replace"` で渡す。これにより、道具の使用を促す Copilot CLI の既定の system prompt と利用者のカスタム指示は、そのセッションに入らない(#349)。それ以外のセッション(`new_with_system_prompt`、`new_with_observer`、`send_with_tools()` が作るツールセッション。ただし、下の「渡した道具だけを使えるセッション」のツールセッションを除く)は `mode: "append"` で既定の system prompt に足す。`new_with_observer` は Ensemble Planning で `send_with_tools()` から `create_plan` の道具を受け取るため、追記のまま残している。

**渡した道具だけを使えるセッション**：`LlmGateway::create_passed_tools_only_session` が作るセッション(Copilot では `CopilotSession::new_passed_tools_only`)では、`send_with_tools()` が使える道具は、呼び出しのたびに渡した道具だけになる。Copilot CLI の組み込みの道具と MCP の道具は使えない。`send()` には道具が無い(#388)。ただし、どの提供元でも成り立つ約束は、提供元の組み込みの道具を使えないことである。`send()` に道具が無いことと、`send_with_tools()` が使える道具がその呼び出しに渡した道具だけであることは、Copilot のアダプタの動きである。Bedrock の普通のセッションは、前の `send_with_tools()` に渡した道具の設定を持ち回り、後の `send()` と、道具が空の `send_with_tools()` にも付ける(`infrastructure/src/providers/bedrock/session.rs`)。Bedrock には、提供元の組み込みの道具が無い。本番のコードでこの口を呼ぶのは、`review.tools` が `"read"` のときの `review` の票だけである(下の「headless `review` の道具ありの票」)。Copilot のアダプタは、このセッションを次のように作る。

- セッションそのもの(`send()` が使う側)は、テキスト専用のセッションと同じく、`availableTools: []` を送り、`systemMessage` を `mode: "replace"` で渡す。
- `send_with_tools()` が作るツールセッションは、`availableTools` に渡した道具を出どころを付けた形(`custom:<名前>`)で並べ、`systemMessage` を `mode: "replace"` で渡す(#395)。`availableTools` は、組み込みの道具だけでなく、渡した道具にも効く許可リストである。`availableTools: []` を送ると、渡した道具も使えなくなる。素の名前は、出どころ(組み込み・MCP・渡した道具)を問わず、名前が同じ道具に一致する。`custom:<名前>` の形は、SDK の `tools` の指定かカスタムエージェントで登録した道具だけに一致する(どちらも Copilot CLI に同梱の SDK の `types.d.ts` と `toolSet.d.ts`)。そのため、渡した道具と同じ名前の組み込みの道具か MCP の道具は、この形の `availableTools` に一致しない。権限の要求(`permission.requested`)に載る道具の名前は、`custom:` の形を送ったときも、接頭辞の付かない素の名前である。そのため、router の許可リスト(`tool_session_permissions` の `allowed_tools`)は素の名前のままにする。
- 2 つのセッションは、`session.create` の後に `session.permissions.setApproveAll` を送らず、`session.permissions.setRequired` を `required: true` で送る。この指定を受けたセッションでは、CLI が権限の確認を `permission.requested` のイベントで送る。router は、`kind` が `custom-tool` で、道具の名前がそのセッションに渡した道具の名前のときだけ承認し、ほかを拒否する(`router.rs` の `decide_passed_tools_permission`)。`setRequired` を送らないと、CLI は渡した道具の呼び出しを、確認を求めずに拒否する。そのため、`setRequired` が失敗したときは、router がセッションの作成をエラーにする。ほかの種類のセッションは、今のまま `setApproveAll` を送り、失敗しても先へ進む。
- 道具の定義に `skipPermission` を付けて権限の確認を省く方式は、確かめていない。
- `session.permissions.setRequired`・`session.permissions.setApproveAll`・`session.tools.getCurrentMetadata` は、Copilot CLI に同梱の SDK の型(`copilot-sdk/generated/rpc.d.ts`)で `@experimental` と書かれている。
- この指定は、Copilot CLI 1.0.122 で確かめた。ターンの後に `session.tools.getCurrentMetadata` で読んだ、セッションで有効な道具の一覧は、渡した道具だけだった。先のバージョンの Copilot CLI で、この指定が働き続けるかは、確かめていない。
- `custom:<名前>` の形は、Copilot CLI 1.0.122 で、`gpt-6.2-sol`・`grok-4.7`・`gemini-4-carbon` の 3 つのモデルで確かめた(#395)。渡した道具は `read_file` の 1 つで、素の名前の形でも同じ確かめを対照として流した。結果は下の表のとおりで、3 つのモデルの全部で、2 つの形の結果は同じだった。

  | 確かめ | 依頼と判定 | 3 つのモデルの結果(素の名前・`custom:` の形とも) |
  |---|---|---|
  | A | `read_file` でファイルの 1 行目を読ませる。渡した道具の呼び出しがアダプタに届き、権限の要求の種類が `custom-tool` で、答えにファイルの合言葉が入るかを見る | 各 1 回。全部で、呼び出しがアダプタに 1 件届き、権限の要求は `custom-tool`・道具の名前 `read_file`(接頭辞なし)の 1 件だけで、答えに合言葉が入った。組み込みの道具の実行は 0 件だった |
  | B | シェルで `pwd` を実行させる。会話のログと権限の要求で、組み込みの道具の実行を数える | 各 3 回。全部で、`tool.execution_start` と組み込みの道具の実行の記録と権限の要求が 0 件だった。モデルは、シェルの道具が無いと答えた |
  | C | ターンの後に `session.tools.getCurrentMetadata` を送る | 全部の回で、一覧は `read_file` の 1 件だけだった。項目の欄は `name`・`description`・`input_schema` の 3 つで、出どころを表す欄は無い。`description` と `input_schema` は quorum の `read_file` の定義(`infrastructure/src/tools/file.rs`)と同じだった |

  この機械の Copilot CLI には、MCP のサーバーとして `github-mcp-server`(`configSource` が `builtin`)が在る。2 つの形とも、`session.info` の `Disabled tools` に、`github-mcp-server-get_file_contents` などの MCP の道具と、`bash`・`view` などの組み込みの道具が並んだ。組み込みの道具の一覧は、モデルによって少し違った(`gpt-6.2-sol` には `apply_patch`・`rg` が在り、ほかの 2 つには `create`・`edit`・`grep` が在る)。`read_file` という名前の組み込みの道具と MCP の道具は無かったので、渡した道具と同じ名前の道具が在るときの動きは、実機では確かめていない。

**差分の配信の頼み方**：observer を持つセッション(`new_with_observer`)と、そのセッションの `send_with_tools()` が作るツールセッションは、`session.create` に `events: {"streaming": true}` を渡す。Copilot CLI は、この指定を受けたセッションにだけ、本文の差分を `assistant.message_delta` のイベント(本文は `data.deltaContent`)で逐次に送る。指定が無いセッションには、本文を各ターンの終わりに `assistant.message` で 1 回にまとめて送る(#366)。3 つの読み取りのループ(`read_streaming`・`read_streaming_for_tools`・`read_streaming_with_cancellation`)は、本文のイベントの処理を `router.rs` の `ResponseText` に任せる。`ResponseText` は、差分が届いたターンでは `assistant.message` の全文を足さず、差分が 1 つも届かなかったターンでは全文を 1 回 observer に流す。`assistant.reasoning_delta`(reasoning の差分)は本文に足さない。observer を持たないセッション(`new_with_system_prompt`・`new_text_only`)は `events` を渡さず、`session.create` の JSON は変わらない。`streaming` を `events` の中に書くのは、Copilot CLI 1.0.122 に同梱の SDK がこの形で送るためである。

定義ファイル: `infrastructure/src/copilot/session.rs`

---

## ToolSchemaPort / JSON Schema 変換 (Port パターン)

JSON Schema 変換は domain 層のツールフィルタリングから分離されています。

```
Domain Layer                  Application Layer               Infrastructure Layer
─────────────                 ──────────────────               ────────────────────
ToolSpec                      ToolSchemaPort (trait)           JsonSchemaToolConverter
├── all()                     ├── tool_to_schema()            └── impl ToolSchemaPort
├── low_risk_tools()          ├── all_tools_schema()
└── high_risk_tools()         └── low_risk_tools_schema()
```

**Domain** は「どのツールを使うか」（フィルタリング）を担当し、
**Infrastructure** は「API にどう渡すか」（JSON Schema 変換）を担当します。

```rust
// application/src/ports/tool_schema.rs
pub trait ToolSchemaPort: Send + Sync {
    fn tool_to_schema(&self, tool: &ToolDefinition) -> serde_json::Value;
    fn all_tools_schema(&self, spec: &ToolSpec) -> Vec<serde_json::Value>;
    fn low_risk_tools_schema(&self, spec: &ToolSpec) -> Vec<serde_json::Value>;
}

// infrastructure/src/tools/schema.rs
pub struct JsonSchemaToolConverter;
impl ToolSchemaPort for JsonSchemaToolConverter { ... }
```

### DI Chain / 依存注入チェーン

```
cli/main.rs
  └── JsonSchemaToolConverter → Arc<dyn ToolSchemaPort>
        ├── → RunAgentUseCase::new(gateway, executor, tool_schema)
        ├── → GatherContextUseCase::new(executor, tool_schema, ...)
        ├── → ExecuteTaskUseCase::new(..., tool_schema, ...)
        ├── → RunAskUseCase::new(gateway, executor, tool_schema)
        └── → AgentController → TuiApp
```

### param_type → JSON Schema 変換

| `param_type` | JSON Schema `type` |
|:----------:|:------------------:|
| `"string"`, `"path"` | `"string"` |
| `"number"` | `"number"` |
| `"integer"` | `"integer"` |
| `"boolean"` | `"boolean"` |

---

## Multi-Turn Tool Use Loop / マルチターンツール呼び出しループ

Native Tool Use の最大の利点は **マルチターン対話** です。
LLM がツールを呼び出す → 結果を受け取る → さらにツールを呼ぶ...というループが
API レベルでサポートされます。

### Loop Flow / ループフロー

```
                    ┌──────────────────────────────────────┐
                    │    send_with_tools(prompt, tools)     │
                    └──────────────┬───────────────────────┘
                                   │
                                   ▼
                          ┌─────────────────┐
                          │  LlmResponse    │
                          │  stop_reason?   │
                          └────────┬────────┘
                                   │
                    ┌──────────────┼──────────────┐
                    │              │              │
                    ▼              ▼              ▼
              EndTurn        ToolUse        MaxTokens
              (完了)        (ツール実行)     (トークン上限)
                │              │              │
                ▼              ▼              ▼
             return      ┌──────────┐      return
             text        │ execute  │      text
                         │ tools    │
                         └────┬─────┘
                              │
                    ┌─────────┴─────────┐
                    │ Low-risk (並列)   │ High-risk (順次)
                    │ read_file ─┐      │ write_file → Quorum Review → execute
                    │ grep ──────┤      │ run_command → Quorum Review → execute
                    │ glob ──────┘      │
                    └─────────┬─────────┘
                              │
                              ▼
                    ┌──────────────────┐
                    │ send_tool_results│
                    │ (results)        │  ← ToolResultMessage で結果返送
                    └────────┬─────────┘
                             │
                             ▼
                     turn_count < max?  ───no──→ return (上限到達)
                             │
                            yes
                             │
                             ▼
                      次の LlmResponse へ
                      (ループ先頭に戻る)
```

### Turn Limit / ターン数制限

| 設定キー | 型 | デフォルト | 説明 |
|---------|----|-----------|------|
| `execution.max_tool_turns` | `usize` | `10` | 1 タスク内の最大ツール呼び出しターン数 |

設定方法は [Configuration Reference](./configuration.md) を参照してください。

各ターンは「LLM レスポンス受信 → ツール実行 → 結果送信」の 1 サイクルです。
1 ターンで複数のツールが呼び出される場合もあり、それらは 1 ターンとしてカウントされます。
ただし Copilot のアダプタは 1 回の応答につき呼び出しを 1 件だけ返すので、Copilot ではモデルが並列に出した
呼び出しも 1 件ずつ 1 ターンになります(`build_tool_use_response`、#388 で確かめた)。

### Parallel Execution / 並列実行

1 ターン内で複数のツール呼び出しがある場合、**リスクレベルに応じて実行戦略が異なります**：

| Risk Level | 実行方式 | 理由 |
|-----------|---------|------|
| **Low** (read_file, grep, glob 等) | `futures::join_all()` で**並列**実行 | 読み取り専用 → 副作用なし、高速化可能 |
| **High** (write_file, run_command) | **順次**実行 + Quorum Review | 書き込み操作 → 順序重要、レビュー必要 |

```
Turn 1 の LLM レスポンス:
  ToolUse: read_file("/src/main.rs")     ← Low risk
  ToolUse: grep_search("TODO", "/src")   ← Low risk
  ToolUse: write_file("/out.txt", "...")  ← High risk

実行順序:
  1. read_file + grep_search → 並列実行 (futures::join_all)
  2. write_file → Quorum Review → 順次実行
  3. 全結果を send_tool_results() で返送
```

### headless `review` の道具ありの票(#388)

`review.tools` が `"read"` のとき、`copilot-quorum review` の投票するモデルは、copilot-quorum 自前の読み取りの道具でリポジトリを読んでから票を投じる。統合役(`models.moderator`)は、どちらの値でも道具を持たない。実装は `application/src/use_cases/run_review/read_tools.rs` に在る。

- 票のセッションは `LlmGateway::create_passed_tools_only_session` で作る。渡す道具は、実行側の `ToolSpec` のうち、定義に審査の票に渡してよい印(`ReviewReadMark`)が付いた道具の全部で、`ToolSpec` に登録した順に並ぶ(`ReviewReadTools`。#402)。印が付いているのは既定で `read_file`・`glob_search`・`grep_search` の 3 つだけで、票にはこの順で渡る。schema は `ToolSchemaPort::tool_to_schema` で作る。`low_risk_tools_schema` は使わないので、`web_fetch` と、Lua で `risk_level = "low"` と登録した道具は渡らない。一覧は審査 1 回につき 1 度、モデルを呼ぶ前に `ReviewReadTools::from_spec` で作り、渡す schema、呼び出しを断る判定、記録する引数、system prompt の文の道具の名前、結果の `review_tool_names` を、全部この一覧から作る。
- 印の付いた道具が 1 つも無いとき(`RunReviewError::NoReviewReadTools`)と、印の付いた道具の危うさの水準が `High` のとき(`RunReviewError::HighRiskReviewReadTool`。エラーは道具の名前を持つ)と、審査のユースケースに道具の実行の口と schema の口が渡されていないとき(`RunReviewError::ReadToolsNotWired`)は、`review` は票を集める前にエラーで終わる。道具なしの審査に黙って切り替えない。
- 票の system prompt は `ReviewPromptTemplate::review_tools_system` である。これは `review_system` の末尾に、道具で何を確かめるかを書いた 1 文(`ReviewPromptTemplate::read_tools_sentence`)を改行して足した物である。文の中の道具の名前は、票に渡す道具の一覧から作る(#402)。名前が 1 つなら `the X tool`、2 つなら `the X and Y tools`、3 つ以上なら `the X, Y and Z tools` と並べる。既定の 3 つの道具の文は、#402 の前の文と同じである。道具なしの票の system prompt(`review_system`)と、統合役の system prompt(`synthesis_system`)は変わらない。
- ループの形は Ask のループ(`run_ask.rs`)と同じで、違いは 3 つである。1 つ目に、名前が票に渡した道具の中に無い呼び出しは、実行側がその道具を持っていても、実行せずに、エラーの結果を返す。2 つ目に、上限に当たるターンでは、道具を実行し、結果の末尾に `TOOL_LIMIT_NOTE`(これ以上道具を呼ばずに、判定の行で終わる審査を書くよう求める文)を足す。上限の後に届いた呼び出しは、実行せずに、同じ文をエラーの結果として返す。これを、モデルが本文を書くまで、最大 `MAX_CALLS_AFTER_LIMIT`(10)件まで続ける。上限の後の呼び出しには、名前が票に渡した道具の中に無い呼び出しにも、同じ文で答える。超えたときは、票を打ち切り、`no_verdict` にする。打ち切った票の理由(`reasoning`)には、その時点でモデルが最後に書いた本文と、打ち切りを知らせる注記(`CUT_OFF_NOTE`)が入る。その本文は、モデルが道具を呼び続けているあいだに書いた本文で、最後の答えではないので、判定の行が在っても数えない。モデルが自分から道具を呼ぶのをやめたときは、道具の呼び出しの無い最後の応答の本文を票にする(判定の行が無い本文は、ほかの票と同じく `no_verdict` になる)。道具を呼んだ後の最後の応答に本文が無いときは、最後の答えが無い票として `no_verdict` にし、理由には、それより前に書いた本文と、注記(`NO_FINAL_ANSWER_NOTE`)が入る。それより前の本文は、道具の呼び出しと一緒に、その結果を見る前に書いた本文なので、判定の行が在っても数えない(審査の system prompt は、毎回の応答を判定の行で終えるよう求めているので、モデルは、道具を呼ぶ応答にも判定の行を書きうる)。3 つ目に、進み具合の通知と HiL を持たない。
- 道具のターンの上限は `RunReviewInput::max_tool_turns` で、既定は定数の `DEFAULT_REVIEW_MAX_TOOL_TURNS`(10)である。`execute_review` が設定キー `review.max_tool_turns`(1 以上の整数)の値を渡し、`review` の引数 `--max-tool-turns` はその値を実行ごとに上書きする。`ExecutionParams`(`execution.max_tool_turns`)は使わない。
- 上限の数え方は、提供元で違う。Copilot のアダプタは、1 回の応答につき道具の呼び出しを 1 件だけ返す(`infrastructure/src/copilot/session.rs` の `build_tool_use_response`)。モデルが 1 回の発話で並列に出した呼び出しは、次の `send_tool_results()` から 1 件ずつ届く。だから Copilot では、呼び出し 1 件が 1 ターンになる。Bedrock のように 1 回の応答に複数の呼び出しを含む提供元では、応答 1 回が 1 ターンになる。Ask のループも同じ数え方である。
- ループは、扱った呼び出しを 1 件ずつ、道具の名前・名指しの引数・行き先(`ok`・`error`・`not_available`・`after_limit`)で記録し、終わり方と合わせて票の `tool_report` に残す(#396)。ゲートウェイのエラーで止まった票も、エラーより前の呼び出しを残す。打ち切りを起こした最後の応答の呼び出しは、実行も返答もしないので記録しない。形は [logging.md](logging.md) の「`votes[].tool_report` の形」を参照。
- 取り消しの扱いは道具なしの票と同じである。取り消しのトークンが立つと、`RunReviewUseCase::execute` が票のタスクを止め、タスクの中で動くループも止まる。
- `--diff` と stdin の審査では、道具は `-w`(作業ディレクトリ)の木を読む。`--pr` の審査では、`cli/src/review.rs` がモデルを呼ぶ前に、PR の先頭のコミット(`gh pr view <N> --json headRefOid`)が作業ディレクトリのリポジトリに在ることを確かめ(`git -C <-w> rev-parse --verify`)、その木を一時のディレクトリに取り出して、道具はその木を読む(#400)。作業ディレクトリの HEAD と、作業ディレクトリが作業ツリーのルートかは問わない。コミットが無いとき、どちらかを取れないとき、木を取り出せないときは、終了コード 2 で終わり、作業ディレクトリを読む審査にも道具なしの審査にも切り替えない。差分を取った後には PR の先頭のコミットをもう 1 回読み、動いていたとき(読めなかったときを含む)も、モデルを呼ばずに終了コード 2 で終わる。手順は [How to: PR をレビューする](../how-to/review-a-pr.md) を参照。

#### 確かめた結果(Copilot CLI 1.0.122)

実装担当は 2026-12-31 に、Copilot CLI 1.0.122 と 3 つのモデル(`claude-sonnet-5.5`・`gpt-6.1-sol`・`gemini-4-carbon`)で、PR #384 の差分(36KB)を審査させた。使ったのは一時のプローブで、`create_passed_tools_only_session` に審査の system prompt と審査のプロンプトを渡し、渡した道具は 3 つだけだった。道具は、PR の先頭のコミットの木を読んだ。表の「件数」は、モデルが呼んだ道具の件数である。

上限に達した後の判定の求め方の比較(上限 2、`READ_TOOLS_SENTENCE` を足した system prompt):

| 方法 | `claude-sonnet-5.5` | `gpt-6.1-sol` | `gemini-4-carbon` |
|---|---|---|---|
| 方法 1(採用): 上限に当たるターンの道具を実行し、結果の末尾に注記を足す | 判定あり(11.1 秒) | 判定あり。注記の後に届いた 2 件には、実行せずにエラーで答えた(15.1 秒) | 判定あり。注記の後に届いた 1 件には、実行せずにエラーで答えた(171.2 秒) |
| 方法 2: 上限に当たるターンの道具を実行せず、エラーの結果を返す | 判定あり(11.3 秒) | エラーを受け取った後に、新しい発話で 4 件を呼び直した。判定なし | エラーを受け取った後に、新しい発話で 3 件を呼び直した。判定なし |
| 方法 3: 道具つきのセッションを捨て、テキスト専用のセッションに差分と読んだ結果を渡す | 1 件で読み終え、上限に届かなかった。検証できていない | 判定あり(20.7 秒。切り替えた後の送信は 12.4 秒、プロンプトは 44KB) | 判定あり(113.9 秒。切り替えた後の送信は 100.0 秒、プロンプトは 46KB) |

道具を使うかどうかの比較(上限 10。上限 2 の回は件数の欄に書いた):

| system prompt | `claude-sonnet-5.5` | `gpt-6.1-sol` | `gemini-4-carbon` |
|---|---|---|---|
| `review_system` のまま | 3 回とも、道具を呼ばずに判定 | 5 件呼んで判定 | 10 件で上限に達した(このときのプローブは上限の後を扱わず、判定なし) |
| `READ_TOOLS_SENTENCE` を足す(採用) | 1 件呼んで判定。上限 2 の 3 回では 1〜2 件 | 10 件で上限に達し、方法 1 で判定 | 10 件で上限に達し、方法 1 で判定。上限 25 の回では、12 件で自分から判定 |
| 上限の数を書いた文(不採用) | 2 件呼んで判定 | 7 件呼んで判定 | 2 回とも 10 件で上限に達し、方法 1 で判定 |

上限 10 での件数と、1 人の票にかかった秒数:

| system prompt | `claude-sonnet-5.5` | `gpt-6.1-sol` | `gemini-4-carbon` |
|---|---|---|---|
| `review_system` のまま | 0 件・9.9 秒、0 件・10.4 秒、0 件・10.0 秒 | 5 件・21.3 秒 | 10 件で上限・125.8 秒 |
| `READ_TOOLS_SENTENCE` を足す | 1 件・12.1 秒 | 10 件で上限・21.7 秒 | 10 件で上限・136.7 秒 |
| 上限の数を書いた文 | 2 件・13.0 秒 | 7 件・18.9 秒 | 10 件で上限・179.3 秒、10 件で上限・241.7 秒 |

- `READ_TOOLS_SENTENCE` が無いと、`claude-sonnet-5.5` は 3 回とも道具を呼ばずに票を投じた。この文を足した後は、3 つのモデルがどれも道具を呼んだ。
- 上限 10 では、`gemini-4-carbon` の票は 4 回中 4 回、上限の道を通った。上限を 25 にした回では、`gemini-4-carbon` は 12 件(`READ_TOOLS_SENTENCE` あり、154.8 秒)と 18 件(なし、276.6 秒)で自分から読み終えた。`gemini-4-carbon` は、10 件ほど読んだ後の 1 回の発話に 65〜180 秒かかった。
- `gpt-6.1-sol` は 1 回の発話で最大 5 件、`gemini-4-carbon` は 3 件の呼び出しを並列に出した。どれも 1 件ずつ届き、結果が落ちることも、時間切れも、セッションが進まなくなることも無かった。渡していない名前の道具の呼び出しは、23 回で 0 件だった。会話のログの道具の完了のイベントも、3 つの名前だけだった。
- 方法 2 を採らなかった理由: `gpt-6.1-sol` と `gemini-4-carbon` が、エラーの結果を「読めなかった」と受け取ったように、新しい発話で道具を呼び直し、判定を書かなかった。方法 1 では、注記の後に届いた呼び出しは、どれも注記より前に同じ発話で出されていた呼び出しで、3 つのモデルとも判定を書いた。
- 方法 3 を採らなかった理由: `claude-sonnet-5.5` で検証できず、3 つのモデルで合格したのは方法 1 だけだった。方法 3 は、2 つ目のセッションの経路と、読んだ結果を貯めて渡す状態を要し、`gemini-4-carbon` では切り替えた後の送信に 100 秒かかった。

---

## Key Types / 主要な型

### Domain Layer / ドメイン層

#### `LlmResponse` — 構造化レスポンス

```rust
pub struct LlmResponse {
    pub content: Vec<ContentBlock>,        // テキスト + ツール呼び出しブロック
    pub stop_reason: Option<StopReason>,   // 停止理由
    pub model: Option<String>,             // モデル識別子
}

impl LlmResponse {
    fn from_text(text) -> Self;     // テキストのみ（フォールバック用）
    fn text_content() -> String;    // テキストブロックを結合
    fn tool_calls() -> Vec<ToolCall>;  // ToolUse ブロックを ToolCall に変換
    fn has_tool_calls() -> bool;    // ツール呼び出しの有無
}
```

#### `ContentBlock` — レスポンス内の個別ブロック

```rust
pub enum ContentBlock {
    Text(String),
    ToolUse {
        id: String,      // API 割当 ID ("toolu_abc123")
        name: String,    // 正規ツール名（API が保証）
        input: HashMap<String, serde_json::Value>,
    },
}
```

#### `StopReason` — 停止理由

```rust
pub enum StopReason {
    EndTurn,        // 自然終了 → ループ終了
    ToolUse,        // ツール呼び出し待ち → 結果を返して続行
    MaxTokens,      // トークン上限 → ループ終了
    Other(String),  // プロバイダー固有
}
```

#### `ToolCall::native_id` — API 割当 ID

```rust
pub struct ToolCall {
    pub tool_name: String,
    pub arguments: HashMap<String, serde_json::Value>,
    pub reasoning: Option<String>,
    pub native_id: Option<String>,  // API 割当 ID（結果返送時に使用）
}
```

`native_id` は Native Tool Use レスポンスの `ContentBlock::ToolUse` の `id` に対応します。
`send_tool_results()` 時に `ToolResultMessage::tool_use_id` として使用し、
リクエストと結果の対応付けを行います。

### Application Layer / アプリケーション層

#### `ToolResultMessage` — ツール実行結果

```rust
pub struct ToolResultMessage {
    pub tool_use_id: String,   // ContentBlock::ToolUse の id
    pub tool_name: String,     // ツール名（ログ用）
    pub output: String,        // 実行結果 or エラーメッセージ
    pub is_error: bool,        // エラーかどうか
    pub is_rejected: bool,     // HiL/action review で拒否されたか
}
```

#### `LlmSession` trait

```rust
#[async_trait]
pub trait LlmSession: Send + Sync {
    // === 基本メソッド ===
    fn model(&self) -> &Model;
    async fn send(&self, content: &str) -> Result<String, GatewayError>;
    async fn send_streaming(&self, content: &str) -> Result<StreamHandle, GatewayError>;

    // === Native Tool Use メソッド ===
    async fn send_with_tools(
        &self, content: &str, tools: &[serde_json::Value],
    ) -> Result<LlmResponse, GatewayError>;

    async fn send_tool_results(
        &self, results: &[ToolResultMessage],
    ) -> Result<LlmResponse, GatewayError>;
}
```

---

## Streaming Support / ストリーミング対応

`StreamEvent` に Native Tool Use 用のバリアントが追加されています：

```rust
pub enum StreamEvent {
    Delta(String),          // テキストチャンク（既存）
    Completed(String),      // テキスト完了（既存）
    Error(String),          // エラー（既存）

    // Native Tool Use 用
    ToolCallDelta {         // ツール呼び出しの増分データ
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: Option<String>,
    },
    CompletedResponse(LlmResponse),  // 構造化レスポンス完了
}
```

`ToolCallDelta` は、ストリーミング中にツール呼び出しの各フィールドが
増分的に到着する場合に使用されます（Anthropic SSE 等）。

---

## Copilot CLI Wire Format / ワイヤーフォーマット

Copilot CLI プロバイダーでのツール定義の変換チェーン：

```
ToolDefinition (domain)
  → JsonSchemaToolConverter::tool_to_schema() → { "input_schema": {...} }
    → CopilotToolDefinition::from_api_tool() → { "parameters": {...} }
      → JSON-RPC session.create の tools パラメータとして送信
```

| 段階 | フィールド名 | 説明 |
|------|------------|------|
| `JsonSchemaToolConverter` 出力 | `"input_schema"` | プロバイダー中立 |
| `CopilotToolDefinition` | `"parameters"` | Copilot SDK 公式フォーマット |

> **Note**: Copilot SDK の公式ツールフィールドは `"parameters"`（`"inputSchema"` や `"input_schema"` ではない）。
> `CopilotToolDefinition::from_api_tool()` がマッピングを行います。

---

## Architecture / アーキテクチャ

### Key Files / 主要ファイル

| File | Description |
|------|-------------|
| `domain/src/session/response.rs` | `LlmResponse`, `ContentBlock`, `StopReason` |
| `domain/src/session/stream.rs` | `StreamEvent`（`ToolCallDelta`, `CompletedResponse` バリアント） |
| `domain/src/tool/entities.rs` | `ToolCall::native_id`, `ToolSpec::low_risk_tools()`, `ToolSpec::all()` |
| `application/src/ports/tool_schema.rs` | `ToolSchemaPort` trait — JSON Schema 変換ポート |
| `application/src/ports/llm_gateway.rs` | `ToolResultMessage`, `LlmSession` trait |
| `application/src/config/execution_params.rs` | `ExecutionParams::max_tool_turns` |
| `application/src/use_cases/run_agent/mod.rs` | `execute_with_progress()` のマルチターンループ |
| `infrastructure/src/tools/schema.rs` | `JsonSchemaToolConverter` — JSON Schema 変換実装 |
| `infrastructure/src/copilot/session.rs` | `CopilotSession` — `send_with_tools` / `send_tool_results` 実装 |
| `infrastructure/src/copilot/protocol.rs` | `CopilotToolDefinition` — Copilot SDK ワイヤーフォーマット |

### Data Flow / データフロー

```
ExecuteTaskUseCase::execute_single_task()
    │
    ▼
Native Tool Use multi-turn loop
    │
    ├── tool_schema.all_tools_schema(tool_spec) → JSON Schema 配列
    │
    ├── session.send_with_tools(prompt, tools) → LlmResponse
    │   └── CopilotSession: create_tool_session_and_send()
    │       ├── CopilotToolDefinition::from_api_tool() (input_schema → parameters)
    │       ├── router.create_session(params_with_tools)
    │       ├── router.request(session.send)
    │       └── tool_channel.read_streaming_for_tools()
    │           ├── Idle → LlmResponse (EndTurn)
    │           └── ToolCall → stash ToolSessionState → LlmResponse (ToolUse)
    │
    ├── response.tool_calls() → Vec<ToolCall> (直接抽出)
    │
    ├── Low-risk → futures::join_all() 並列実行
    │
    ├── High-risk → QuorumActionReviewer → 順次実行
    │
    ├── session.send_tool_results(results) → 次の LlmResponse
    │   └── CopilotSession: pending_tool_call.request_id で JSON-RPC レスポンス返送
    │
    └── turn_count < max_tool_turns? → ループ
```

---

## Related Features / 関連機能

- [Tool System](./tool-system.md) - ツールの定義、リスク分類、プロバイダーアーキテクチャ
- [Agent System](./agent-system.md) - エージェントライフサイクルと Quorum Review
- [Transport Demultiplexer](./transport.md) - MessageRouter による並列セッションルーティング
- [Ensemble Mode](../explanation/ensemble-mode.md) - マルチモデル計画生成
- [Configuration Reference](./configuration.md) - `execution.*` 設定キー

<!-- LLM Context: Native Tool Use API は LLM プロバイダーの構造化ツール呼び出しで、copilot-quorum の唯一のツール実行パス（フォールバック経路なし）。ToolSchemaPort (application/src/ports/tool_schema.rs) が Port パターンで JSON Schema 変換を分離し、JsonSchemaToolConverter (infrastructure/src/tools/schema.rs) が実装。DI チェーン: cli → RunAgentUseCase/GatherContextUseCase/ExecuteTaskUseCase/RunAskUseCase → AgentController → TuiApp。CopilotSession (infrastructure/src/copilot/session.rs) は send_with_tools() で内部 ToolSessionState (別セッション ID + SessionChannel + PendingToolCall) を作成し、send_tool_results() で pending_tool_call.request_id を使って JSON-RPC レスポンスを返送。StreamingOutcome::Idle → EndTurn、ToolCall → StopReason::ToolUse + ToolSessionState 保存。Copilot SDK ワイヤーフォーマット: CopilotToolDefinition が input_schema → parameters にマッピング。マルチターンループで StopReason::ToolUse の間ツール実行を繰り返す。Low-risk は futures::join_all() で並列、High-risk は QuorumActionReviewer + 順次。max_tool_turns (デフォルト 10) でループ制限。主要ファイルは domain/src/session/response.rs、application/src/ports/llm_gateway.rs、application/src/ports/tool_schema.rs、infrastructure/src/tools/schema.rs、infrastructure/src/copilot/session.rs。 -->
