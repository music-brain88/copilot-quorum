# AGENTS.md

This file provides guidance to coding agents (Claude Code, GitHub Copilot CLI, Codex, etc.) when working with code in this repository.

このプロジェクトの生存戦略（Claude Code + herdr との共存方針）と現在地は [docs/vision/organ-strategy.md](docs/vision/organ-strategy.md) を参照。

## Core Concepts

### Quorum

**Quorum** is the central concept, inspired by distributed systems consensus:

- **Quorum Discussion**: Multi-model equal discussion (collecting perspectives)
- **Quorum Consensus**: Voting-based approval/rejection for plans and actions
- **Quorum Synthesis**: Merging multiple opinions, resolving contradictions

### Solo / Ensemble Modes

| Mode | Description | Use Case |
|------|-------------|----------|
| **Solo** (default) | Single model driven, quick execution | Simple tasks, bug fixes |
| **Ensemble** | Multi-model Quorum Discussion | Complex design, architecture decisions |

## Debugging the TUI (Remote Control API)

TUI のバグ再現・修正確認はコードリーディングだけで済ませず、TUI を headless で起動して実機確認すること。
手順は `tui-debug` スキル（`.claude/skills/tui-debug/SKILL.md`）、メソッド一覧は [docs/reference/tui-remote-control.md](docs/reference/tui-remote-control.md) を参照。

## Configuration

Configuration via Lua: `~/.config/copilot-quorum/init.lua` (plugins in `plugins/*.lua`)

Boot sequence: Rust defaults → Lua (init.lua + plugins) → CLI arg overrides

全設定キーは [docs/reference/configuration.md](docs/reference/configuration.md)、設定サンプルは `quorum.example.lua` を参照。

## Architecture

**DDD + Onion Architecture with Vertical Domain Slicing**

### Dependency Flow (Inner layers have no dependencies)

```
           cli/                 # Entrypoint, DI assembly
             |
      presentation/             # CLI, TUI, output formatters
             |
infrastructure/ --> application/   # Adapters --> Use cases + ports
        |                |
        +----> domain/ <-+         # Pure business logic (no external deps)
```

### Adding New Features

- New LLM provider: Add to `infrastructure/src/providers/` implementing `ProviderAdapter`, then register it in the `providers` list in `cli/src/main.rs`, which `RoutingGateway` routes by model
- New orchestration strategy: Add variant to `domain/orchestration/strategy.rs`'s `OrchestrationStrategy`, then implement `StrategyExecutor` in `application/use_cases/run_quorum/` and add it to `RunQuorumUseCase`'s exhaustive match
- New output format: Add to `presentation/output/`
- New model: Add variant to `domain/src/core/model.rs` Model enum
- New tool: Add to `infrastructure/tools/`, register in `default_tool_spec()`. To give it to headless `review` votes with read tools, mark its definition with `with_review_read_mark()` (naming the arguments its tool report keeps; never on a `High` tool)
- Custom tool: Register via `quorum.tools.register()` in `init.lua`
- New agent capability: Extend `domain/agent/` and `RunAgentUseCase`
- New context file type: Add to `domain/context/` KnownContextFile enum
- New Lua API: Add to `infrastructure/scripting/`, register in `LuaScriptingEngine::new()`

### Vertical Slicing Principle

When adding features, maintain the same domain structure across all layers:
```
domain/new_feature/      → entities, traits
application/new_feature/ → use cases
infrastructure/new_feature/ → adapters
presentation/new_feature/   → UI components
```

## Agent System

The agent system extends quorum to autonomous task execution with safety through multi-model consensus.

**Flow**: Context Gathering → Planning → Quorum Plan Review → Task Execution → (Optional) Final Review

**Tools**: `read_file`, `write_file`, `run_command`, `glob_search`, `grep_search`, `web_fetch`, `web_search` (web-tools feature)
- Low-risk (read-only): Direct execution
- High-risk (write/command): Requires quorum review before execution

**Key Components**:
- `domain/agent/`: AgentState, Plan, Task, ModelConfig (exploration/decision/review + participants/moderator/ask), AgentPolicy, HilAction
- `domain/orchestration/session_mode.rs`: SessionMode (runtime-mutable: consensus_level, phase_scope, strategy)
- `domain/tool/`: ToolDefinition, ToolCall (native_id), ToolResult, RiskLevel
- `domain/session/response.rs`: LlmResponse, ContentBlock, StopReason
- `application/config/`: ExecutionParams (use case loop control), QuorumConfig (4-type container for buffer propagation)
- `application/use_cases/run_agent.rs`: RunAgentUseCase orchestrates the flow (Native Tool Use)
- `application/ports/llm_gateway.rs`: LlmSession trait (send_with_tools, send_tool_results)
- `infrastructure/tools/`: LocalToolExecutor implements ToolExecutorPort

**Native Tool Use**: LLM の構造化 Tool Use API を使用してツールを呼び出す（唯一のツール実行パス）。
- ツール定義は `ToolSchemaPort::all_tools_schema()` で JSON Schema に変換（Port パターン）
- Multi-turn loop: `send_with_tools()` → ToolUse stop → execute → `send_tool_results()` → repeat
- Low-risk ツールは `futures::join_all()` で並列実行、High-risk は順次 + Quorum Review

**Supervisor Reporting (#309)**: quorum が自分の状態(working/blocked/idle)を herdr 等の艦隊管制へ自己申告する仕組み。`application/src/status_tracker.rs` の `StatusTracker` が複数 interaction を集約し `AppEvent::AgentStatusChanged` を publish、`infrastructure/src/supervisor/` の `HerdrReporterAdapter`(`EventPublisher` 購読者)が herdr のソケットへ橋渡しする。`supervisor.reporter` 設定キー(`auto`/`none`)で制御。ただし `review` サブコマンドは、設定値に関係なく申告しない(`cli/src/supervisor.rs` の `should_build_supervisor_reporter()` — #354)。

詳細は [docs/reference/architecture.md](docs/reference/architecture.md) を参照。

## Lua Scripting (Phase 1–3)

User config via `~/.config/copilot-quorum/init.lua`, loaded at startup. Feature-gated behind `scripting` (default ON).

**Lua APIs**:
- `quorum.on(event, callback)` — Event subscription (ScriptLoading, ScriptLoaded, ConfigChanged, ModeChanged, SessionStarted, ToolCallBefore, ToolCallAfter, PhaseChanged, PlanCreated, QuorumResult)
- `quorum.config.get(key)` / `quorum.config.set(key, value)` / `quorum.config.keys()` — Runtime config access via `ConfigAccessorPort` (41 keys, all read-write)
- `quorum.config["key"]` — Metatable proxy (`__index`/`__newindex`)
- `quorum.keymap.set(mode, key, action)` — Custom keybindings (mode: normal/insert/command, action: string or Lua callback)
- `quorum.command.register(name, opts)` — User-defined slash commands (opts: fn, description, usage)

**Plugin System** (Phase 3):
- `~/.config/copilot-quorum/plugins/*.lua` auto-loaded in alphabetical order after init.lua
- Number prefix for ordering: `01_core.lua`, `02_lsp.lua` (Vim native packages style)
- Directory absence: silent skip. Individual file failure: `eprintln!` warning, continue loading

**Agent Events** (Phase 3):
- `ToolCallBefore` (cancellable) — Lua returns false to skip tool execution (before HiL)
- `ToolCallAfter` — tool_name, success, duration_ms, output_preview/error
- `PhaseChanged` — phase name as string
- `PlanCreated` — objective, task_count
- `QuorumResult` — topic, approved, approve_count, reject_count, api_version, rule, task_id?, tool?, feedback?, quorum_met?, review_tools?, review_tool_names_json?, votes_json（`EventPublisher` 継ぎ目経由。progress bridge ではない。道具ありの pr_review の票は `votes_json` の中に `tool_report` を持つ — #396。`review_tool_names_json` は票に渡した道具の名前の配列を JSON の文字列にした物 — #402）
- `CompositeProgressNotifier<'a>` — borrowed refs, delegates to TUI + ScriptProgressBridge
- `ScriptProgressBridge` — maps AgentProgressNotifier → ScriptingEnginePort::emit_event()
- ToolCallBefore: Vim BufWritePre timing + BufWriteCmd cancel = hybrid design

**Config Key Sections** (all mutable at runtime):
- `agent.*` — consensus_level, phase_scope, strategy, hil_mode, max_plan_revisions
- `debate.*` — models, max_rounds, intensity, allow_interjection（Debate 戦略のロースター/パラメータ。`QuorumConfig` が `DebateConfig` を独立保持するため `agent.strategy` の quorum⇔debate 往復でも失われない。`debate.models` が空なら `models.participants` にフォールバック — #325）
- `models.*` — exploration, decision, review, participants, moderator, ask
- `execution.*` — max_iterations, max_tool_turns
- `output.*` — format, color
- `repl.*` — show_progress, history_file
- `context_budget.*` — max_entry_bytes, max_total_bytes, recent_full_count
- `supervisor.*` — reporter (`auto`/`none` — #309)
- `review.*` — quorum (`majority`/`all` — headless `review` の定足数。`models.review` のうち票を投じる必要があるモデルの数で、満たさなければ終了コード 2 と `quorum_met: false` — #339)、tools (`none`/`read` — headless `review` の投票するモデルに渡す道具。`read` で、道具の定義(`ToolDefinition`)に審査の票に渡してよい印(`ReviewReadMark`)が付いた道具を全部、`ToolSpec` に登録した順に渡し、リポジトリの木を読んでから票を投じさせる。印が付いているのは既定で `read_file`・`glob_search`・`grep_search` の 3 つだけである。印の付いた道具が 0 個のときと、印の付いた道具の危うさの水準が `High` のときは、モデルを呼ぶ前に終了コード 2 で止まる — #402。統合役は道具を持たない。`--pr` の審査では、モデルを呼ぶ前に、PR の先頭のコミットが `-w` のリポジトリに在ることを確かめ(無ければ終了コード 2 で、直し方 `git fetch origin pull/<N>/head` を出す)、その木を一時のディレクトリに取り出して、道具はその木を読む。`-w` の HEAD と、`-w` が作業ツリーのルートかは問わない。一時のディレクトリは `review::run` が返る前に消す — #400。`--diff` と stdin の審査では、道具は作業ディレクトリ(`-w`)を読む。結果の JSON と JSONL と Lua に `review_tools` と、実際に票に渡した道具の名前の配列 `review_tool_names`(Lua では JSON の文字列の `review_tool_names_json`。`none` では空の配列 — #402)を出し、票ごとの道具の呼び出しの記録を `votes[].tool_report` に出す — #388・#396)、max_tool_turns (道具ありの票ごとの道具のターンの上限。1 以上の整数で既定 10。`execute_review` が `RunReviewInput::max_tool_turns` に渡し、`ExecutionParams` は使わない — #388)、vote_timeout_secs (票を待つ時間の上限の秒。1 以上の整数で既定 300。全部の票に共通の締切で、タスクの中で `timeout_at` をかけ(道具ありの票は `run_tool_loop` にかけて `tool_report` を残す)、締切 + 5 秒の安全網で残ったタスクを `abort_all` する。超えた票は `verdict: timed_out`(道具ありは `ending: timed_out`)で、投じられた票に数えない — #405)、synthesis_timeout_secs (統合役を待つ時間の上限の秒。1 以上の整数で既定 90。票が定足数を満たせば、統合役が時間切れでもエラーでも、票と集計を持つ結果(`quorum_met: true`・`synthesis` 無し・終了コードは票のとおり)を返し、理由を stderr に 1 行で書く — #405)。上限なしの値は無い。`review` の引数 `--tools`・`--max-tool-turns`・`--vote-timeout`・`--synthesis-timeout` は、渡したときだけ対応するキーを上書きする
- `response.*` — style（モデルの応答の書き方(言語と口調)の自由な文字列。空でなければ `ResponseStyleGateway`(`application/src/response_style.rs`)が全セッションの system prompt の末尾に、指示と「判定行などの機械的に読む語を指定の形のまま書く」決まった文を足す。空なら何も足さない — #353）
- `context.*` — home_claude_md（ホームの `~/.claude/CLAUDE.md` を Agent の Context Gathering で読むか。既定は `false` で読まない。`true` でも Primary Context にせず、`ProjectContext::user_global_instructions` として独立の見出しの下でプロンプトに入れ、探索を省かない。`/init` は値に関係なく読まない。値は `ExecutionParams::include_home_claude_md` を通り、読むのは `ContextLoaderPort::load_home_claude_md` だけ — #367）

**Key Components**:
- `domain/scripting/`: ScriptEventType (12 events), ScriptEventData, ScriptValue
- `application/ports/scripting_engine.rs`: ScriptingEnginePort trait, NoScriptingEngine, EventOutcome, KeymapAction
- `application/ports/composite_progress.rs`: CompositeProgressNotifier<'a> (borrowed delegate pattern)
- `application/ports/script_progress_bridge.rs`: ScriptProgressBridge (progress → scripting events)
- `application/ports/event_publisher.rs`: EventPublisher（typed イベントの継ぎ目 — `AppEvent::QuorumResult` を JSONL + Lua にファンアウト。将来の Application/Interaction Event Bus はこの port の impl 差し替えで導入）
- `infrastructure/scripting/`: LuaScriptingEngine (mlua), EventBus, ConfigAPI, KeymapAPI, CommandAPI, Sandbox
- `presentation/tui/mode.rs`: KeyAction::LuaCallback, CustomKeymap, `parse_key_descriptor()`
- `cli/main.rs`: DI wiring with `Arc<Mutex<QuorumConfig>>` shared between AgentController and LuaScriptingEngine

**Sandbox**: C module loading blocked (`package.loadlib = nil`, `package.cpath = ""`), standard Lua libs available.

**Shared Config**: `AgentController` and `LuaScriptingEngine` share `Arc<Mutex<QuorumConfig>>` — Lua config changes propagate to agent at runtime.

## Feature Documentation

ドキュメントは [Diátaxis](https://diataxis.fr/) 構成（[docs/README.md](docs/README.md) がハブ）。個別ドキュメントの索引はハブを参照。
