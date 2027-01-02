# Configuration Reference / 設定リファレンス

> Canonical reference for all configuration keys and the Lua configuration API
>
> 全設定キーと Lua 設定 API の正規リファレンス

---

## Overview / 概要

copilot-quorum の設定は **Lua スクリプト**（`~/.config/copilot-quorum/init.lua` +
`~/.config/copilot-quorum/plugins/*.lua`）で管理されます。
旧 TOML（`quorum.toml`）ベースの設定基盤は撤去済みです。

> **Note**: Lua スクリプティングは `scripting` feature（デフォルト ON）で提供されます。
> `init.lua` が存在しない場合はサイレントにスキップされます（エラーにはなりません）。

リポジトリ直下の [`quorum.example.lua`](../../quorum.example.lua) が全設定のテンプレートです。

### Boot Sequence / 起動時の設定解決順序

```
Rust defaults  →  init.lua  →  plugins/*.lua (アルファベット順)  →  CLI フラグ
```

後段が前段を上書きします。CLI フラグ（`--ensemble` 等）が最優先です。
設定全体は `QuorumConfig`（SessionMode / ModelConfig / AgentPolicy / ExecutionParams に加え、
Debate 戦略専用の DebateConfig を保持）で管理され、
`AgentController` と `LuaScriptingEngine` が `Arc<Mutex<QuorumConfig>>` を共有するため、
Lua からの変更は runtime でエージェントに伝播します。

---

## Configuration Keys / 設定キー一覧

`quorum.config.set(key, value)` / `quorum.config.get(key)` で読み書きできる全 41 キー。
すべて runtime で変更可能です。

### `agent.*` — エージェント動作

| キー | 型 | 値 | デフォルト |
|------|-----|-----|-----------|
| `agent.consensus_level` | String | `"solo"`, `"ensemble"` | `"solo"` |
| `agent.phase_scope` | String | `"full"`, `"fast"`, `"plan-only"` | `"full"` |
| `agent.strategy` | String | `"quorum"`, `"debate"` | `"quorum"` |
| `agent.hil_mode` | String | `"interactive"`, `"auto_reject"`, `"auto_approve"` | `"interactive"` |
| `agent.max_plan_revisions` | Integer | 人間介入までの最大計画修正回数 | `3` |

3 軸（consensus_level / phase_scope / strategy）の意味と組み合わせ制約は
[Orchestration Axes](../explanation/orchestration-axes.md) を参照してください。

`agent.hil_mode` は Plan Review の人間介入だけでなく、`agent.strategy = "debate"`
（Debate 戦略）のエスカレーションにも効きます。moderator が critical/major な
反論が未解決のまま settle しようとするたびに（最終ラウンドに限らず、途中の
settle チェックポイントでも）このモードでゲートされます: `auto_reject` は
最終ラウンドでは討議を中止しますが、途中ラウンドでは settle を却下して
討議を続行します（討議自体を止めるのではなく、未解決のまま決着させないための
fail-secure）。`auto_approve` は未解決のまま強制的に settle し、`interactive`
は `HumanInterventionPort::request_debate_escalation` 経由で都度ユーザーに
判断を委ねます。

### `debate.*` — Debate 戦略のロースター/パラメータ（#325）

| キー | 型 | 値 | デフォルト |
|------|-----|-----|-----------|
| `debate.models` | StringList | Debate のロースター（先頭2つが proponent/opponent、3つ目以降は interjector 候補） | `[]`（空の場合は `models.participants` にフォールバック） |
| `debate.max_rounds` | Integer | 最大討議ラウンド数 | `3` |
| `debate.intensity` | String | `"mild"`, `"strong"` | `"mild"` |
| `debate.allow_interjection` | Boolean | 第三者モデルの割り込み発言を許可するか | `false` |

`debate.*` の設定値は `agent.strategy` を `quorum` ⇔ `debate` と切り替えても失われません
（`QuorumConfig` が `DebateConfig` を独立に保持し、`debate` へ切り替えるたびにその値を
引き継ぎます）。設定する順序（`debate.*` を先に設定してから `agent.strategy = "debate"`
にする／その逆）はどちらでも同じ結果になります。

`debate.models` を空のままにした場合、`DebateStrategyExecutor::roster()` が
`models.participants` にフォールバックします — Debate 専用のロースターを別途用意しなくても、
Quorum Discussion と同じ参加モデル構成で討議できます。

### `models.*` — ロール別モデル設定

| キー | 型 | 用途 |
|------|-----|------|
| `models.exploration` | String | コンテキスト収集 + 低リスクツール実行（高速・低コスト） |
| `models.decision` | String | 計画作成 + 高リスクツール判断 |
| `models.review` | StringList | Quorum レビュー（Plan / Action Review） |
| `models.participants` | StringList | Quorum Discussion / Ensemble 計画生成の参加モデル |
| `models.moderator` | String | Quorum Synthesis（Phase 3 統合役） |
| `models.ask` | String | Ask（Q&A）インタラクション |

ロール分割の設計経緯は [ADR 0004](../explanation/design-decisions/0004-role-based-model-configuration.md) を参照。

### `execution.*` — 実行ループ制御

| キー | 型 | 説明 | デフォルト |
|------|-----|------|-----------|
| `execution.max_iterations` | Integer | 最大計画イテレーション数 | `20` |
| `execution.max_tool_turns` | Integer | タスクあたり最大ツールターン数 | `10` |

### `output.*` — 出力

| キー | 型 | 値 | デフォルト |
|------|-----|-----|-----------|
| `output.format` | String | `"full"`, `"synthesis"`, `"json"` | `"synthesis"` |
| `output.color` | Boolean | カラー出力の有効化 | `true` |

### `repl.*` — REPL

| キー | 型 | 説明 | デフォルト |
|------|-----|------|-----------|
| `repl.show_progress` | Boolean | プログレス表示 | `true` |
| `repl.history_file` | String | 履歴ファイルパス | `~/.local/share/copilot-quorum/history.txt` |

### `context_budget.*` — コンテキスト予算

タスク実行間で保持する結果コンテキストの量を制御し、プロンプト肥大化を防ぎます。

| キー | 型 | 説明 | デフォルト |
|------|-----|------|-----------|
| `context_budget.max_entry_bytes` | Integer | 単一タスク結果の最大バイト数 | `20000` |
| `context_budget.max_total_bytes` | Integer | 全過去結果の合計最大バイト数 | `60000` |
| `context_budget.recent_full_count` | Integer | 完全保持する直近結果数 | `3` |

### `tui.input.*` — TUI 入力

| キー | 型 | 説明 | デフォルト |
|------|-----|------|-----------|
| `tui.input.submit_key` | String | 送信キー | `"enter"` |
| `tui.input.newline_key` | String | 改行挿入キー（マルチライン入力） | `"shift+enter"` |
| `tui.input.editor_key` | String | $EDITOR 起動キー（NORMAL モード） | `"I"` |
| `tui.input.editor_action` | String | $EDITOR 保存後の動作: `"return_to_insert"`, `"submit"` | `"return_to_insert"` |
| `tui.input.max_height` | Integer | 入力エリアの最大行数 | `10` |
| `tui.input.dynamic_height` | Boolean | 入力内容に応じた動的リサイズ | `true` |
| `tui.input.context_header` | Boolean | $EDITOR 起動時のコンテキストヘッダー表示 | `true` |

### `tui.layout.*` — TUI レイアウト

| キー | 型 | 説明 | デフォルト |
|------|-----|------|-----------|
| `tui.layout.preset` | String | `"default"`, `"minimal"`, `"wide"`, `"stacked"` | `"default"` |
| `tui.layout.flex_threshold` | Integer | Minimal フォールバックの端末幅閾値（0 で無効） | `120` |

| Preset | Layout |
|--------|--------|
| `default` | 70/30 横分割（conversation + sidebar） |
| `minimal` | 全幅 conversation、sidebar なし |
| `wide` | 60/20/20 三分割（conversation + progress + tools） |
| `stacked` | 70/30 縦分割（conversation 上、progress 下） |

### `supervisor.*` — 現地司令塔の状態自己申告（#309）

| キー | 型 | 説明 | デフォルト |
|------|-----|------|-----------|
| `supervisor.reporter` | String | `"auto"`（herdr 環境検出時のみ有効化）, `"none"`（常に無効） | `"auto"` |

working/blocked/idle を上位コックピット（herdr 等）へ自己申告する仕組み。`auto` でも
`HERDR_ENV` / `HERDR_PANE_ID` / `HERDR_SOCKET_PATH` が揃っていなければ完全 no-op
（スレッドもソケットも作られない）。詳細は
[architecture.md の Supervisor Reporting](architecture.md#supervisor-reporting-309) を参照。

`review` サブコマンドは、`supervisor.reporter` の値に関係なく herdr へ状態を申告しない
（#354）。`review` は別の agent が持つ pane の中で呼ばれることが多いため、
`pane.report_agent` も終了時の `pane.release_agent` も送らない。`supervisor.reporter`
が効くのは、サブコマンドなしの経路（TUI・`--headless`・1 回の質問）だけである。

### `review.*` — headless `review` の定足数と道具と時間の上限（#339・#388・#405）

| キー | 型 | 説明 | デフォルト |
|------|-----|------|-----------|
| `review.quorum` | String | `"majority"`（`models.review` の過半数が票を投じる）, `"all"`（`models.review` の全モデルが票を投じる） | `"majority"` |
| `review.tools` | String | `"none"`（投票するモデルは道具を持たない）, `"read"`（投票するモデルは `read_file`・`glob_search`・`grep_search` で作業ディレクトリを読んでから票を投じる） | `"none"` |
| `review.max_tool_turns` | Integer | `review.tools` が `"read"` のときの、票ごとの道具のターンの上限。1 以上の整数で、0・負の数・数でない値（文字列など）は拒否する。Lua の小数は、ほかの整数のキーと同じく切り捨てられてから検査される（`2.5` は `2` として通り、`0.5` は `0` として拒否される） | `10` |
| `review.vote_timeout_secs` | Integer | 票を待つ時間の上限（秒）。全部の票に共通の締切で、締切までに応答を返さなかった票は `timed_out` の票になり、承認にも否認にも数えない。1 以上の整数で、0（上限なし）・負の数・数でない値は拒否する。Lua の小数の扱いは `review.max_tool_turns` と同じ | `300` |
| `review.synthesis_timeout_secs` | Integer | 統合役を待つ時間の上限（秒）。統合役のセッションの作成と応答を合わせた時間に掛かる。1 以上の整数で、0（上限なし）・負の数・数でない値は拒否する | `90` |

定足数は、`copilot-quorum review` の合議が成立するのに要る、投じられた票（`approve` か
`reject`）の数である。分母は設定した `models.review` のモデル数（同じモデルを重複して書いた場合は
1 モデルとして数える）で、`model_error`・`no_verdict`（応答に判定行 `VERDICT: APPROVE` /
`VERDICT: REJECT` が無い票、#340）・`timed_out`（票を待つ時間の上限を超えた票、#405）・`abstain` の票は
投じられた票に数えない。`"majority"` の必要票数は、3 モデルなら 2 票、
2 モデルなら 2 票、1 モデルなら 1 票である。定足数に満たない合議は承認とも否認とも扱わず、
`review` は終了コード `2` を返す（[How to: PR をレビューする](../how-to/review-a-pr.md)）。
この設定は `review` サブコマンドだけに効き、Agent の計画審査と行動審査の合否の決め方は変えない。

```lua
-- 3 モデルの全部が票を投じたときだけ合否を出す
quorum.config.set("review.quorum", "all")
```

`review.tools` は、`copilot-quorum review` の投票するモデルが、票を投じる前にリポジトリを読むための道具を
決める（#388）。既定の `"none"` では、投票するモデルは道具を持たず、プロンプトに入った差分と PR の題名だけを
読む。`"read"` にすると、投票するモデルは、道具の定義に審査の票に渡してよい印（`ReviewReadMark`）が付いた
道具を全部、登録した順に渡されたセッションで、作業ディレクトリ（`-w`）の木を読んでから票を投じる（#402）。
印が付いているのは、既定で copilot-quorum 自前の読み取りの道具（`read_file`・`glob_search`・
`grep_search`）の 3 つだけである。
ファイルを書く道具、コマンドを実行する道具、`web_fetch`、Lua で登録した道具は渡さない。統合役
（`models.moderator`）は、どちらの値でも道具を持たない。印の付いた道具が 1 つも無いときと、印の付いた
道具の危うさの水準が `High` のときは、`review` はモデルを呼ぶ前にエラーで終わり、道具なしの審査に切り替えない。道具のターンの上限は `review.max_tool_turns`
（既定 10）で決まる（`execution.max_tool_turns` は使わない）。上限に達したモデルには、copilot-quorum が
これ以上道具を呼ばずに判定行を書くよう求める。`review.tools` と `review.max_tool_turns` は、`review` の
引数 `--tools` と `--max-tool-turns` で、実行ごとに上書きできる（[CLI](./cli.md)）。`review.tools` を
`"read"` にしたときは、`--diff` と stdin の審査では、道具が `-w` の木を読む。`--pr` の審査では、
copilot-quorum がモデルを呼ぶ前に、PR の先頭のコミットが `-w` のリポジトリに在ることを確かめ（無いときは
終了コード `2`）、その木を一時のディレクトリに取り出して、道具はその木を読む（#400）。`-w` の HEAD は問わない。手順は
[How to: PR をレビューする](../how-to/review-a-pr.md)、道具のループと
Copilot CLI 1.0.122 で確かめた結果は [Native Tool Use](./native-tool-use.md) の
「headless review の道具ありの票」を参照。この設定は `review` サブコマンドだけに効き、Agent の計画審査・
行動審査・最終審査は変えない。

```lua
-- 投票するモデルに、作業ディレクトリを読む道具を渡し、道具のターンの上限を 25 にする
quorum.config.set("review.tools", "read")
quorum.config.set("review.max_tool_turns", 25)
```

`review.vote_timeout_secs` と `review.synthesis_timeout_secs` は、`copilot-quorum review` が票と統合役を
待つ時間の上限を、秒で決める（#405）。どちらも 1 以上の整数だけを受け付け、0（上限なし）は受け付けない。
長く待ちたいときは、大きい値を設定する。

- 票の上限（既定 300 秒）は、全部の票に共通の締切である。copilot-quorum は、票の呼び出しを始める前に締切の
  時刻を 1 つ決め、締切までに応答を返さなかった票を `timed_out` の票として結果に残す。`timed_out` の票は、
  承認にも否認にも数えず、投じられた票にも数えない。残りの票が定足数を満たせば、合議は成立する。全部の票が
  上限を超えた回は、定足数を満たさないので、`review` は終了コード `2` を返す。道具ありの票では、上限は
  セッションの作成・全部の道具のターン・道具の実行を含む票の全体に掛かる（ターンごとには数えない）。
- 締切から 5 秒（設定にしない定数）たっても終わらない票の処理（同期的に止まった道具の実行など）は、
  copilot-quorum が止めて、同じく `timed_out` の票にする。
- 統合役の上限（既定 90 秒）は、統合役のセッションの作成と応答を合わせた時間に掛かる。票が定足数を満たした
  回は、統合役が上限の内に返さなくても、統合役のセッションの作成や応答がエラーになっても、`review` は票と
  集計を持つ結果を返す。その結果は `quorum_met: true` で `synthesis` を持たず、終了コードは票のとおり `0` か
  `1` である。`review` は、統合役の結果が無い理由を stderr に 1 行で書く。
- 審査の全体にかかる時間は、最長で「票の上限 + 5 秒 + 統合役の上限」（既定で 395 秒）に、起動と差分の取得の
  時間を足したものである。`review` を時間の上限つきで呼ぶスクリプトは、呼び出し側の上限を「票の上限 +
  統合役の上限 + 30 秒」以上にする。同期的な道具の実行が worker のスレッドを全部ふさぐあいだは、票の締切も、
  締切の 5 秒後の打ち切りも、道具が返るまで遅れうる。
- 上限を超えた票と統合役のセッションは、copilot-quorum の側で捨てるだけで、提供元に止める要求は送らない。
  Copilot CLI の側では、その呼び出しが続くことがある。
- 2 つのキーは、`review` の引数 `--vote-timeout` と `--synthesis-timeout` で、実行ごとに上書きできる
  （[CLI](./cli.md)）。

```lua
-- 票を 10 分、統合役を 3 分まで待つ
quorum.config.set("review.vote_timeout_secs", 600)
quorum.config.set("review.synthesis_timeout_secs", 180)
```

### `response.*` — モデルの応答の書き方（#353）

| キー | 型 | 説明 | デフォルト |
|------|-----|------|-----------|
| `response.style` | String | モデルの応答の書き方（言語と口調）を書いた自由な文字列。空なら指示を足さない。前後の空白を取り除いた後で 500 字まで | `""` |

`response.style` に文字列を設定すると、copilot-quorum は自分が作るすべてのセッションの system prompt の末尾に、
その書き方で応答するよう求める指示を足す。対象は `review` の審査役と統合役、Agent の計画・実行・審査、
Quorum Discussion、Debate など、copilot-quorum がモデルに問い合わせるすべてのセッションである。
copilot-quorum はセッションを作るたびにこの値を読むので、Lua が実行中に値を変えると、次に作るセッションから
新しい値が使われる。値は前後の空白を取り除いて保存し、空になった値は設定なしとして扱う。取り除いた後の値が
500 字を超えると、`quorum.config.set` は誤りを返し、前の値を保つ。

copilot-quorum は、利用者の文字列の後ろに決まった英語の文を足す。決まった文は、モデルに次の 2 つを求める。
1 つ目は、書き方の指示を文章の言語と口調だけに効かせ、評価や結論を変えないことである。2 つ目は、課題の指示が
指定した語・ラベル・見出し・区切り・構造を、翻訳も変形もせずに、指示どおりの形と位置で書くことである。
copilot-quorum が応答から機械的に読む語（`review` と Agent の計画審査・行動審査の判定行 `VERDICT: APPROVE` /
`VERDICT: REJECT`、最終審査の `SUCCESS` / `FAILURE`、計画の投票の点数、Debate の裁定と反論の
ラベル）と、JSON と道具の呼び出しがこれに当たる。モデルがこの指示に従わずに判定行を訳すと、`review` はその応答を
`no_verdict` の票として扱い、Agent の計画審査と行動審査はその応答を否認の票として扱う（#358）。

```lua
-- 審査と統合の応答を、日本語のくだけた口調にする
quorum.config.set("response.style", "日本語で、くだけた口調で答える")
```

### `context.*` — ホームの `~/.claude/CLAUDE.md` を読むか（#367）

| キー | 型 | 説明 | デフォルト |
|------|-----|------|-----------|
| `context.home_claude_md` | Boolean | エージェントの Context Gathering フェーズが、ホームの `~/.claude/CLAUDE.md` を利用者の全体の設定（補助の文脈）として読むか | `false` |

copilot-quorum は、既定ではホームの `~/.claude/CLAUDE.md` を読まない。`context.home_claude_md` を `true` にすると、
エージェントの Context Gathering フェーズは、この文書を補助の文脈として読む。この文書は利用者の個人の全体の設定であり、
プロジェクトの文脈ではないので、copilot-quorum はこの文書を Primary Context にせず、プロジェクトの探索も省かない。
プロンプトには、この文書の先頭の 1000 バイトまでが、Primary Context と別の見出し（`User's Global Instructions (...)`）の下に入る。
`/init` は、この値に関係なく、この文書を読まない。copilot-quorum はエージェントへの依頼を始めるたびにこの値を読むので、
Lua が実行中に値を変えると、次の依頼から新しい値が使われる。

この文書が入るプロンプトと渡るモデルは、
[How to: プロジェクトコンテキストを管理する](../how-to/manage-project-context.md#read-your-home-claudeclaudemd--ホームの-claudeclaudemd-を読ませる)
に表がある。#367 の前の copilot-quorum は、この文書をいつも読み、プロジェクトに `.quorum/context.md` と `CLAUDE.md` が
無いときは Primary Context にして探索を省いた。`true` にして戻るのは読み込みだけで、Primary Context の扱いと探索の省略は戻らない。

```lua
-- ホームの ~/.claude/CLAUDE.md を、エージェントの補助の文脈として読ませる
quorum.config.set("context.home_claude_md", true)
```

---

## Lua Configuration API / Lua 設定 API

### `quorum.config` — 設定アクセス

```lua
-- 関数形式
quorum.config.set("agent.consensus_level", "ensemble")
local level = quorum.config.get("agent.consensus_level")

-- メタテーブルショートカット（読み書き両対応）
local strategy = quorum.config["agent.strategy"]     -- 読み取り
quorum.config["agent.strategy"] = "debate"           -- 書き込み

-- 全キー一覧を取得
local keys = quorum.config.keys()
```

### `quorum.providers` — プロバイダー設定

デフォルトでは全モデルが Copilot CLI バックエンドにルーティングされます。

```lua
quorum.providers.set_default("copilot")

-- モデル → プロバイダーの明示ルーティング ("copilot", "anthropic", "openai", "bedrock", "azure")
quorum.providers.route("claude-sonnet-4.5", "bedrock")

-- AWS Bedrock（`bedrock` feature 必須: cargo build --features bedrock。IAM 認証）
quorum.providers.bedrock({ region = "us-east-1", profile = "default", max_tokens = 8192, cross_region = false })

-- Direct API（API キー必須）
quorum.providers.anthropic({ api_key = os.getenv("ANTHROPIC_API_KEY") })
quorum.providers.openai({ api_key = os.getenv("OPENAI_API_KEY") })
```

### `quorum.tools.register` — カスタムツール登録

外部 CLI コマンドをツールとして登録します。パラメータ値はシェルエスケープされ、
コマンドインジェクションを防ぎます。`risk_level` のデフォルトは `"high"`（安全側）です。

```lua
quorum.tools.register("my_tool", {
    description = "My custom tool",
    command = "echo {input}",
    risk_level = "high",     -- "low" or "high"
    parameters = {
        input = { type = "string", description = "Input text", required = true },
    }
})
```

手順とサンプルは [How to Add Custom Tools](../how-to/add-custom-tools.md) を参照。

### `quorum.keymap.set` — キーバインド

```lua
-- ビルトインアクションにマッピング
quorum.keymap.set("normal", "Ctrl+s", "submit_input")

-- Lua コールバックにバインド
quorum.keymap.set("normal", "Ctrl+d", function()
    quorum.config.set("agent.strategy", "debate")
end)
```

| モード | 説明 |
|--------|------|
| `"normal"` | Normal モード（Vim-like） |
| `"insert"` | Insert モード（テキスト入力） |
| `"command"` | Command モード（`:` コマンド） |

#### キー記述子

第 2 引数のキー記述子は、Remote Control API の `keys.feed` と同じ記法を使う（どちらも `parse_key_descriptor()` を通る）。キー名と修飾名は大文字小文字を区別する。

| 種類 | 記述子 |
|------|--------|
| 文字 | 1 文字をそのまま書く（`"j"`, `"G"`, `":"`, `"あ"`）。スペースキーは `"Space"`、`+` キーは `"Plus"`（`+` は修飾の区切り文字のため） |
| 編集 | `"Esc"` `"Enter"` `"Tab"` `"BackTab"` `"Backspace"` `"Delete"` `"Insert"` |
| 移動 | `"Up"` `"Down"` `"Left"` `"Right"` `"Home"` `"End"` `"PageUp"` `"PageDown"` |
| ファンクション | `"F1"`〜`"F12"` |
| 修飾 | `Ctrl+` `Shift+` `Alt+` を前に付ける。複数を任意の順で重ねられる（`"Ctrl+s"`, `"Ctrl+Shift+p"`, `"Ctrl+Plus"`） |

- Shift+Tab は端末から `BackTab` として届くので、`"Shift+Tab"` ではなく `"BackTab"` と書く。
- 次のキーには記述子がない: `F13` 以降、`CapsLock` / `ScrollLock` / `NumLock`、`PrintScreen` / `Pause` / `Menu`、テンキーの Begin、メディアキー、修飾キー単体。
- `quorum.keymap.set` は不正な記述子をエラーにせず、そのバインドだけを無視する。`keys.feed` は不正な記述子が 1 つでもあるとバッチ全体を拒否する。

対応するキーと対応しないキーの区別は、`presentation/src/tui/mode.rs` のテストにある `key_code_coverage` が crossterm の `KeyCode` 全 variant について固定している。

終了系のビルトインアクションは 2 種類ある:

| アクション | 相当コマンド | 挙動 |
|-----------|-------------|------|
| `"close_tab_or_quit"` | `:q` | 複数タブ時は現在のタブを閉じる（実行中エージェントはキャンセル）。最後の 1 枚でアプリを終了 |
| `"quit"` | `:qa` | タブ数に関係なくアプリ全体を即終了 |

### `quorum.command.register` — ユーザー定義コマンド

```lua
quorum.command.register("hello", {
    description = "Say hello",
    fn = function(args) print("Hello, " .. (args or "world") .. "!") end,
})
```

### `quorum.on` — イベントフック

```lua
quorum.on("SessionStarted", function(data)
    quorum.config["agent.consensus_level"] = "ensemble"
end)

quorum.on("ConfigChanged", function(data)
    -- data.key, data.old_value, data.new_value が参照可能
end)

quorum.on("ToolCallBefore", function(event)
    return true  -- false を返すとツール実行をキャンセル
end)
```

全イベント一覧は [Scripting Reference](./scripting.md) を参照。

### `quorum.tui.*` — TUI ルート/レイアウト/コンテンツ

```lua
-- Content → Surface のルーティング
quorum.tui.routes.set("progress", "main_pane")
quorum.tui.routes.get("progress")            --> "sidebar"
quorum.tui.routes.list()

-- レイアウト操作
quorum.tui.layout.current()                  --> "default"
quorum.tui.layout.switch("wide")
quorum.tui.layout.register_preset("my_layout", { direction = "horizontal", ... })
quorum.tui.layout.presets()

-- カスタムコンテンツスロット
quorum.tui.content.register("my_panel")
quorum.tui.content.set_text("my_panel", "Hello from Lua!")
quorum.tui.content.slots()
```

### Sandbox / サンドボックス

セキュリティのため、以下の制限が適用されます：

- C モジュールのロードをブロック（`package.loadlib = nil`, `package.cpath = ""`）
- 標準 Lua ライブラリ（`io`, `os`, `string`, `table` 等）は利用可能
- `os.getenv()` で環境変数を参照可能

---

## Plugin System / プラグインシステム

`~/.config/copilot-quorum/plugins/*.lua` は init.lua の後にアルファベット順で自動ロードされます。

- 番号プレフィックスで順序制御: `01_core.lua`, `02_lsp.lua`（Vim native packages スタイル）
- ディレクトリが存在しない場合: サイレントスキップ
- 個別ファイルの失敗: `eprintln!` 警告を出して続行

---

## Key Files / 主要ファイル

| File | Description |
|------|-------------|
| `quorum.example.lua` | 全設定のテンプレート（リポジトリ直下） |
| `application/src/config/quorum_config.rs` | `QuorumConfig`（4型コンテナ）+ 全キーの get/set 実装 |
| `application/src/response_style.rs` | `ResponseStyleGateway`（`response.style` の指示を全セッションの system prompt に足す `LlmGateway` の包み） |
| `domain/src/prompt/response_style.rs` | `response.style` の指示の文（利用者の文字列 + 決まった文）と上限の字数 |
| `application/src/ports/config_accessor.rs` | `ConfigAccessorPort` trait |
| `infrastructure/src/scripting/lua_engine.rs` | `LuaScriptingEngine`（mlua, Lua 5.4） |
| `infrastructure/src/scripting/config_api.rs` | `quorum.config` API |
| `infrastructure/src/scripting/providers_api.rs` | `quorum.providers` API |
| `infrastructure/src/scripting/tools_api.rs` | `quorum.tools` API |
| `infrastructure/src/scripting/keymap_api.rs` | `quorum.keymap` API |
| `infrastructure/src/scripting/command_api.rs` | `quorum.command` API |
| `infrastructure/src/scripting/tui_api.rs` | `quorum.tui` API |
| `infrastructure/src/scripting/sandbox.rs` | サンドボックス |
| `cli/src/main.rs` | DI 構築（defaults → Lua → CLI フラグの解決） |

---

## Related / 関連

- [CLI Reference](./cli.md) - CLI フラグと REPL コマンド
- [Orchestration Axes](../explanation/orchestration-axes.md) - 3 直交軸の意味と組み合わせ制約
- [Scripting Reference](./scripting.md) - イベント一覧・プラグインアーキテクチャ
- [How to Write Lua Plugins](../how-to/write-lua-plugins.md) - プラグイン作成手順
- [Tutorial: Customizing with Lua](../tutorials/customizing-with-lua.md) - 入門チュートリアル

<!-- LLM Context: 設定は Lua (init.lua + plugins/*.lua) のみ。TOML (quorum.toml) 基盤は撤去済み。Boot: Rust defaults → init.lua → plugins → CLI flags。全41キー runtime 変更可能: agent.*(5), debate.*(4), models.*(6), execution.*(2), output.*(2), repl.*(2), context_budget.*(3), tui.input.*(7), tui.layout.*(2), supervisor.*(1), review.*(5), response.*(1), context.*(1)。QuorumConfig(application/src/config/quorum_config.rs) が SessionMode/ModelConfig/AgentPolicy/ExecutionParams に加え DebateConfig を保持(agent.strategy の quorum⇔debate 往復でも debate.* を保持するため、#325)。AgentController と LuaScriptingEngine が Arc<Mutex<QuorumConfig>> を共有し runtime 伝播。Lua API: quorum.config/{get,set,keys}+metatable proxy, quorum.providers.{set_default,route,bedrock,anthropic,openai}, quorum.tools.register, quorum.keymap.set, quorum.command.register, quorum.on, quorum.tui.{routes,layout,content}。 -->
