# Scripting System / スクリプティングシステム

> Lua-based extensibility for configuration, keybindings, plugins, commands, and agent event hooks
>
> 設定・キーバインド・プラグイン・コマンド・エージェントイベントフックのための Lua 拡張基盤

---

## Overview / 概要

スクリプティングシステムは、copilot-quorum を Lua スクリプトでカスタマイズ可能にする拡張基盤です。
Vim/Neovim のプラグインエコシステムに倣い、段階的に構築されています。
書き方の入門は [How to Write Lua Plugins](../how-to/write-lua-plugins.md) を、
設定キーと API の一覧は [Configuration Reference](./configuration.md) を参照してください。

**3 フェーズ構成**:
1. **Phase 1**: `init.lua` + Config/Keymap API（基本設定）
2. **Phase 2**: TUI Route/Layout/Content API（UI カスタマイズ）
3. **Phase 3**: Plugin System + Agent Events + User Commands（拡張性）

---

## Architecture / アーキテクチャ

```
┌─────────────────────────────────────────────────────────┐
│                    CLI (main.rs)                         │
│  init.lua ロード → plugins/*.lua ロード → DI 組み立て     │
└────────────────────────┬────────────────────────────────┘
                         │ Arc<dyn ScriptingEnginePort>
                         ▼
┌─────────────────────────────────────────────────────────┐
│              Application Layer (Ports)                    │
│                                                          │
│  ScriptingEnginePort        AgentProgressNotifier        │
│  ├── emit_event()           ├── on_phase_change()        │
│  ├── on_tool_call_before()  ├── on_plan_created()        │
│  ├── registered_commands()  ├── on_tool_execution_*()    │
│  └── execute_command_cb()   └── ...                      │
│                                                          │
│  CompositeProgressNotifier<'a>   ScriptProgressBridge    │
│  └── [TuiProgress, ScriptBridge] └── progress → events   │
└────────────────────────┬────────────────────────────────┘
                         │
                         ▼
┌─────────────────────────────────────────────────────────┐
│           Infrastructure Layer (Lua Runtime)              │
│                                                          │
│  LuaScriptingEngine (mlua)                               │
│  ├── EventBus      (quorum.on)                           │
│  ├── ConfigAPI     (quorum.config)                       │
│  ├── KeymapAPI     (quorum.keymap)                       │
│  ├── CommandAPI    (quorum.command)                       │
│  └── Sandbox       (C module blocking)                   │
└─────────────────────────────────────────────────────────┘
```

---

## Plugin System

### ロード順序

```
~/.config/copilot-quorum/
├── init.lua              ← 最初にロード（グローバル設定）
└── plugins/
    ├── 01_core.lua       ← アルファベット順にロード
    ├── 02_lsp.lua
    └── 99_experimental.lua
```

- Vim native packages 方式（アルファベット順、数字プレフィックスで順序制御）
- ディレクトリ不在は silent skip
- 個別ファイルの失敗は `eprintln!` Warning で続行（他プラグインをブロックしない）
- `load_script()` を再利用（新トレイトメソッド不要）

---

## User Commands / ユーザー定義コマンド

登録方法は [How to Write Lua Plugins](../how-to/write-lua-plugins.md) を参照してください。

### 設計

- `CommandRegistry` が名前 → callback_id マッピングを管理
- `AgentController.handle_command()` で未知コマンド → Lua コマンド検索 → 見つかれば実行
- 同名の再登録は last-write-wins（上書き）
- 名前の先頭 `/` は自動ストリップ

---

## Agent Events / エージェントイベント

### イベント一覧

| Event | Cancellable | Data Fields |
|-------|-------------|-------------|
| `ToolCallBefore` | **Yes** | tool_name, args (JSON) |
| `ToolCallAfter` | No | tool_name, success, duration_ms, output_preview/error |
| `PhaseChanged` | No | phase (string) |
| `PlanCreated` | No | objective, task_count |
| `QuorumResult` | No | topic, approved, approve_count, reject_count, api_version, rule, task_id?, tool?, feedback?, quorum_met?, review_tools?, review_tool_names_json? (JSON), votes_json (JSON) |

`QuorumResult` は `EventPublisher` 継ぎ目経由で配信される（progress bridge 経由ではない）。
`task_id` / `tool` は action_review の相関情報（他 topic では nil）、`feedback` は否決時のみ。
`quorum_met` は pr_review だけが持つ真偽値で、定足数（`review.quorum`、#339）以上の票が
投じられたかを表す（他 topic では nil）。定足数に満たない pr_review は `approved = false` と
`quorum_met = false` で届くので、否認（`approved = false`、`quorum_met = true`）と区別できる。
`review_tools` も pr_review だけが持つ文字列で、投票するモデルに道具を渡したかを `"none"` か
`"read"` で表す（#388。headless `review` は道具なしでも `"none"` を渡す。他 topic では nil）。
`review_tool_names_json` も pr_review だけが持ち、投票するモデルに実際に渡した道具の名前の配列を、渡した順に
JSON の文字列にした物である（#402。例: `["read_file","glob_search","grep_search"]`。道具なしでは `[]`。
他 topic では nil）。`ScriptValue` は配列を持てないので、`votes_json` と同じく JSON の文字列で渡す。
`votes_json` は `quorum_result` v1 契約の votes 配列（[Logging](logging.md) 参照）。
道具ありの pr_review の票は、`votes_json` の中に道具の呼び出しの記録 `tool_report` を持つ
（#396。道具なしの票には無い。形は [Logging](logging.md) の「`votes[].tool_report` の形」）。
`topic` は `plan_review` / `action_review` / `final_review` / `pr_review` に加え、
Debate 戦略（`agent.strategy = "debate"`、敵対的パネル v2 #316）の最終裁定を表す
`debate` を取り得る。

### ToolCallBefore キャンセルフロー

```
ToolCall 受信
  → ScriptingEnginePort::on_tool_call_before(tool_name, args_json)
    → false: ToolResultMessage { is_rejected: true } で即返却、HiL スキップ
    → true: 通常フロー継続
      → Low-risk: parallel execute → ToolCallAfter (via ScriptProgressBridge)
      → High-risk: HiL review → execute → ToolCallAfter
```

**設計根拠**: Vim の `BufWritePre`（実行前に割り込むタイミング）と `BufWriteCmd`（本体処理をキャンセルできる能力）のハイブリッド。Lua フィルタ先 → HiL 後方式により、プログラマティックポリシーレイヤーとして機能する。

### CompositeProgressNotifier

```
RunAgentUseCase.execute_with_progress(input, &composite_progress)
                                                |
                    +---------------------------+---------------------------+
                    |                                                       |
        TuiProgressBridge (既存)                        ScriptProgressBridge (新規)
        → TuiEvent channel                              → ScriptingEnginePort::emit_event()
```

- `CompositeProgressNotifier<'a>` は借用参照ベース（`Vec<&'a dyn AgentProgressNotifier>`）
- `ScriptProgressBridge` が `AgentProgressNotifier` コールバックを `ScriptEventType` に変換
- `ToolCallBefore` は戻り値が必要なため、`ScriptProgressBridge` 経由ではなく `ExecuteTaskUseCase` が直接呼び出し

---

## Event Reference / 全イベント一覧

| Event | Phase | Cancellable | Description |
|-------|-------|-------------|-------------|
| `ScriptLoading` | 1 | No | スクリプトロード開始 |
| `ScriptLoaded` | 1 | No | スクリプトロード完了 |
| `ConfigChanged` | 1 | No | 設定変更 |
| `ModeChanged` | 1 | No | モード変更 |
| `SessionStarted` | 1 | No | セッション開始 |
| `RouteChanged` | 2 | No | ルート変更 |
| `ToolCallBefore` | 3 | **Yes** | ツール実行前（false でキャンセル） |
| `ToolCallAfter` | 3 | No | ツール実行後 |
| `PhaseChanged` | 3 | No | エージェントフェーズ変更 |
| `PlanCreated` | 3 | No | プラン作成 |
| `QuorumResult` | 3 | No | 合議レビュー完了（投票内訳付き） |
| `ContentRegistered` | 2 | No | コンテンツ登録 |

---

## Sandbox / サンドボックス

- `package.loadlib = nil` — C モジュール読み込みをブロック
- `package.cpath = ""` — C パス検索を無効化
- 標準 Lua ライブラリ（string, table, math, io, os）は利用可能
- `require()` は Lua モジュールのみ対応

---

## Key Files / 主要ファイル

| File | Description |
|------|-------------|
| `domain/src/scripting/mod.rs` | ScriptEventType (11 variants), ScriptEventData, ScriptValue |
| `application/src/ports/scripting_engine.rs` | ScriptingEnginePort trait, NoScriptingEngine |
| `application/src/ports/composite_progress.rs` | CompositeProgressNotifier<'a> |
| `application/src/ports/script_progress_bridge.rs` | ScriptProgressBridge |
| `infrastructure/src/scripting/lua_engine.rs` | LuaScriptingEngine (mlua) |
| `infrastructure/src/scripting/event_bus.rs` | EventBus (event → callback dispatch) |
| `infrastructure/src/scripting/config_api.rs` | ConfigAPI (quorum.config) |
| `infrastructure/src/scripting/keymap_api.rs` | KeymapAPI (quorum.keymap) |
| `infrastructure/src/scripting/command_api.rs` | CommandAPI (quorum.command) |
| `infrastructure/src/scripting/sandbox.rs` | Sandbox (C module blocking) |
| `cli/src/main.rs` | DI wiring, init.lua + plugins/ loading |

<!-- LLM Context: Scripting system Phase 1-3. Events: 12 types (ScriptLoading, ScriptLoaded, ConfigChanged, ModeChanged, SessionStarted, RouteChanged, ToolCallBefore, ToolCallAfter, PhaseChanged, PlanCreated, QuorumResult, ContentRegistered). ToolCallBefore is cancellable. QuorumResult is delivered via the EventPublisher seam (not the progress bridge); votes_json carries quorum_result v1 votes. Plugin loading: alphabetical order in ~/.config/copilot-quorum/plugins/. Commands: quorum.command.register(name, opts). CompositeProgressNotifier delegates to TUI + ScriptProgressBridge. -->
