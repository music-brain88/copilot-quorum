# Tool System / ツールシステム

> Plugin-based tool architecture with risk classification and provider routing
>
> リスク分類とプロバイダールーティングを備えたプラグインベースのツールアーキテクチャ

---

## Overview / 概要

ツールシステムは、エージェントがファイル操作やコマンド実行などのアクションを行うための仕組みです。
**プラグインベースのオーケストレーション** アーキテクチャを採用しており、
Quorum はツールの呼び出し・連携に専念し、実際のツール実装は外部プロバイダーに委譲します。

ツールはリスクレベルで分類され、高リスクツール（書き込み・コマンド実行）は
Quorum Consensus によるレビューを経てから実行されます。

---

## How It Works / 仕組み

### Built-in Tools / 組み込みツール

| Tool | Risk Level | Description | Parameters |
|------|-----------|-------------|------------|
| `read_file` | Low | ファイル内容の読み取り（プロジェクトのルートの中だけ。行番号付き） | `path` (必須), `offset`, `limit`, `line_numbers` |
| `write_file` | **High** | ファイルの書き込み/作成 | `path` (必須), `content` (必須), `create_dirs` |
| `run_command` | **High** | シェルコマンド実行 | `command` (必須), `working_dir`, `timeout_secs` |
| `glob_search` | Low | パターンによるファイル検索（プロジェクトのルートの中だけ。`.git` と `.gitignore` が外したパスを除く） | `pattern` (必須), `base_dir`, `max_results` |
| `grep_search` | Low | ファイル内容の正規表現検索（プロジェクトのルートの中だけ。`.git` と `.gitignore` が外したパスを除く） | `pattern` (必須), `path` (必須), `file_pattern`, `context_lines`, `case_insensitive` |
| `web_fetch` | Low | Web ページ取得・テキスト抽出 | `url` (必須), `max_length` |
| `web_search` | Low | DuckDuckGo で Web 検索 | `query` (必須) |

> **Note**: `web_fetch` と `web_search` は `web-tools` feature flag が有効な場合のみ利用可能です。

### Project Root / 読み取りの道具が読めるパス (#372)

読み取りの道具（`read_file`・`glob_search`・`grep_search`）は、プロジェクトのルートの中のパスだけを読みます。

- プロジェクトのルートは、`-w/--working-dir` の値か、起動したときのカレントディレクトリです。copilot-quorum は git のルートを探しません。サブディレクトリで起動すると、読み取りの道具は親のディレクトリを読めません。
- `LocalToolExecutor` は、作られるとき（`with_working_dir()`）に作業ディレクトリを実体のパスへ正規化し、それをルートにします。後でプロセスのカレントディレクトリが変わっても、ルートは変わりません。作業ディレクトリを渡されていない executor と、作業ディレクトリを正規化できなかった executor は、読み取りの道具を拒否します。`BuiltinProvider` も同じ決まりに従います。
- `run_command` とカスタムツールには、作業ディレクトリの値が今までどおり渡されたままの形で渡ります。この 2 つと `write_file` のパスの扱いは変わりません。
- `write_file` の相対パスの基準は、プロセスのカレントディレクトリのままです。`-w` の値が起動したディレクトリと違うとき、同じ相対パスが、読み取りの道具と `write_file` とで別のファイルを指します。
- 道具は、相対パスを、プロセスのカレントディレクトリでなく、ルートを基準に解決します。`glob_search` の `./` で始まるパターンと `base_dir` の既定値（`.`）も、ルートを基準にします。
- 道具は、ルートで始まる絶対パスだけを読みます。ルートは、`-w` に渡した形（シンボリックリンクを含む形）と実体のパスの形の、どちらで書いてもかまいません。
- 道具は、`.` と `..` を、ファイルシステムに触れずに字句として解決します。途中でルートより上へ出るパスは、最後にルートの中へ戻るとしても拒否します（例: `../proj/Cargo.toml`）。
- 道具は、参照先がルートの中に在るシンボリックリンクだけを辿ります。参照先がルートの外を指すリンクは、参照先が在っても無くても拒否します。
- ルートの外を指すパスへのエラー（`INVALID_ARGUMENT`）は、外のファイルが在るかどうかで変わりません。エラーの文は、パスがプロジェクトのルートの外に在ることと、ルートのパスを示します。ルートの中の存在しないパスには、今までどおり `NOT_FOUND` を返します。

探索の道具（`glob_search`・`grep_search`）は、パスを次のように扱います。

- 道具の引数がルートの外を明示しているときは、道具はエラーを返します。当たるのは、`grep_search` の `path`、`glob_search` の `base_dir`、`/` で始まる `pattern` がルートの外を指すときと、パターンの `..` が次の項目の決まりでエラーになるときです。
- `pattern` と `file_pattern` の最初のワイルドカード（`*`・`?`・`[`）より前に在る `..` は、字句として解決します。解決した結果がルートの外へ出ると、道具はエラーを返します（`../*.rs` はエラーになり、`sub/../*.rs` はルートの中を探します）。ワイルドカードより後ろに在る `..` は、道具がエラーにします（`*/../../*.rs`）。
- パターンの固定の部分は、最初の `*`・`?`・`[` より前の成分です。ルートのパスに `[`・`*`・`?` を含むプロジェクトでは、ルートを角括弧で書いた絶対パスのパターン（`/work/proj[[]1[]]/*.rs`）は、ルートの外として拒否されます。このときは、ルートからの相対のパターンを使ってください。
- `glob_search` の `base_dir` と `grep_search` の `path` は、パスとして読み、ワイルドカードとして読みません。
- 探索の途中で見つかったルートの外の候補（ルートの外を指すシンボリックリンク）は、エラーにせずに結果から除きます。探索は、ルートの外のディレクトリへ降りません。
- `**` は、シンボリックリンクの輪（降りてきた途中のディレクトリへ戻るリンク）の先へは降りません。輪になったリンク自身は、パターンに当たれば結果に出ます。
- ワイルドカードの無い `pattern` が、参照先の無いシンボリックリンクを名指すとき、`glob_search` は 0 件を返します。ワイルドカードの有る `pattern` は、ルートの中を指す参照先の無いリンクを結果に残します。
- 照合の意味と結果の順序は、次の節の「探索から外すもの」を除けば、`glob` クレートの `glob()` と同じです。`.git` と `.gitignore` の無い木では、結果と順序が `glob()` とそのまま一致します。`*` は `/` を越えず、`**` は越えます。`*` は `.` で始まる名前にも当たります。ただし、ワイルドカードは特別な名前の `.` と `..` に当たりません（以前の `.*` は `<dir>/.` と `<dir>/..` にも当たりました）。
- 道具が返すパスは、道具が歩いたとおりのパス（シンボリックリンクの名前を含むパス）です。相対パスで探したときはルートからの相対パス、絶対パスで探したときは絶対パスを返します。

### 探索から外すもの (#401)

読み取りの道具は、`.git` を読まず、`.gitignore` が外したパスを探索の結果から除きます。

- 道具は、名前が `.git` の項目を、どの深さでも歩きません。道具は、種類でなく名前で判定するので、`git worktree add` で作った木の `.git` のファイルと、入れ子のリポジトリの `.git` も外します。git は `.git` という成分を含むパスを追跡しないので、追跡しているファイルは 1 つも外れません。道具は、名前を ASCII の大文字と小文字を区別せずに比べるので、`.GIT` や `.Git` も `.git` と同じに扱います（大文字と小文字を区別しないファイルシステムでは、`.GIT` が `.git` を開くため）。区別しないのは ASCII の大文字と小文字だけで、HFS+ が無視する文字を含む名前と、NTFS の短い名前（`GIT~1`）は、`.git` として扱いません。
- 実体のパスが `.git` の中に在るシンボリックリンクと、先（`.` と `..` を字句として解決した後）に `.git` の成分が在るシンボリックリンクは、探索の途中で見つかったときは結果から除き、引数で名指ししたときはエラーにします。道具は、リンクの先を触る前にこれを判定するので、`.git` 自体がリンクのとき（`.git -> gitdata`）に `.git` を通るリンクと、`.git` の中の無いパスを指すリンクも、同じに扱います。`gitdata/` のように名前が `.git` でないディレクトリは、その名前で読めます。
- 道具は、引数が `.git` を名指しするとき、エラー（`INVALID_ARGUMENT`）を返します。当たるのは、`read_file` と `grep_search` の `path`、`glob_search` の `base_dir`、`pattern` と `file_pattern` の成分（`.` と `..` を字句として解決した後）が `.git` のときです。ワイルドカードが `.git` に当たるとき（`.*` など）は、エラーにせずに結果から除きます。
- 道具は、ワイルドカードで見つけた項目のうち、`.gitignore` が外すものを結果から除き、外すディレクトリへは降りません。規則の意味は git と同じです（否定の `!`、`/` で始まる規則、`/` で終わる規則、深い `.gitignore` が優先）。
- 道具が読む規則は、プロジェクトのルートの中の `.gitignore` だけです。ルートより上のディレクトリの `.gitignore`、利用者の全体の設定（global の ignore）、`.git/info/exclude` は読みません。道具は、木に `.git` が在るかどうかに関係なく規則を当てるので、`.git` の無い木、`.git` がファイルの木、`.git` がディレクトリの木で、同じ `.gitignore` から同じ結果が出ます。
- `.gitignore` が外したパスも、引数で名指しすれば読めます。名指しは、`read_file` と `grep_search` の `path`、`glob_search` の `base_dir`、パターンの最初のワイルドカードより前の部分、それより後ろのワイルドカードを含まない成分（`**` の直後の成分と、最後の成分も含む）です。規則が外したディレクトリを名指ししたときは、その下に規則を当てません。`**` 自体は、規則が外したディレクトリへ降りません。たとえば `.gitignore` に `target/` が在るとき、`**/target/*.txt` は `target/a.txt` と `src/target/a.txt` を出しますが、`**/*.txt` は `target/` の下を出しません。`**` は、名指しした外れたディレクトリの中へも展開しないので、`**/target/*.txt` は `target/target/a.txt` を出しません。
- 道具は git の index を読まないので、`git add -f` で追跡させたファイルも、規則に当たれば外れます。このファイルも名指しすれば読めます。

### 出力の形と上限 (#401, #394)

- `read_file` は、各行を `<行番号><タブ><中身>` の形で返します。行番号は 1 から数えます。`offset` は最初に出す行の番号（1 始まり。以前は 0 始まり）で、`limit` は出す行の数（1〜2,000、既定は 2,000）です。`line_numbers` に false を渡すと、行番号を付けません。このとき、ファイルの全体が上限に収まるなら、道具はファイルの中身をそのまま返します。
- `read_file` と `grep_search` の出力は、注記を含めて 50,000 バイトまでです。`read_file` は、この上限を超える 1 行を頭だけ示し、その行の残りは `read_file` では読めません（注記がそう書きます）。`grep_search` が示す一致は 100 件までで、道具は候補のファイルの中の一致を全部数えます（`match_count`）。注記の `Showing the first N of M matches` の N は、出力に選んだ一致の数です。出力がバイトの上限でも切れたときは、示した一致は N より少なく、道具はそのことを打ち切りの注記に書きます。`grep_search` が読む候補のファイルは 1,000 個まで、`context_lines` は 0〜10 です。`glob_search` の結果は `max_results`（1〜1,000、既定は 1,000）までです。
- `grep_search` は、`context_lines` を付けたとき、前後の行が重なるか隣り合う一致を 1 つの塊にまとめます。塊は `<path>:` の行で始まり、一致した行は `>`、前後の行は空白で始まります。塊は示さない一致（101 件目から後）の行の手前で終わるので、`>` の行の数は、示した一致の数と同じです。
- 道具は、打ち切ったこと・飛ばしたこと・引数を直したことを、出力の末尾の行に書きます。行は、打ち切りの `[truncated]`、飛ばしたファイルの `[skipped]`（5MB を超えるファイル、UTF-8 でないファイル、読めなかったパス）、範囲の外の数の引数を範囲に収めた `[adjusted]` の順に並びます。一致や結果が 0 件のときも、道具は `No matches found` などの行の後にこれらの行を書きます。
- 道具は、上限を超える項目が実際に在ったときだけ、打ち切りを書きます。ちょうど上限の件数のときは書きません。

**保証の範囲**: 道具は、判定で得た実体のパスをそのまま開き、渡されたパスを解決し直しません。判定と読み取りの間にほかのプロセスがパスを差し替える競合は、保証の外です。

この制限が掛かるのは、copilot-quorum 自身の読み取りの道具だけです。次の経路は、この制限の外に残ります。

- Copilot CLI の組み込みの道具がプロジェクトの外を読む経路（Issue #381）
- 文脈の読み込み（`infrastructure/src/context/loader.rs`）がシンボリックリンクを辿ってプロジェクトの外を読む経路（Issue #382）
- `CliToolProvider`（外部のコマンドで `grep_search`・`glob_search` を実行する provider）。この provider はパスを限りませんが、本番では使われていません。

### Risk Classification / リスク分類

| Risk Level | Behavior | Examples |
|------------|----------|----------|
| **Low** | 直接実行（レビューなし） | `read_file`, `glob_search`, `grep_search`, `web_fetch`, `web_search` |
| **High** | Quorum Consensus レビュー後に実行 | `write_file`, `run_command` |

高リスクツールの特性:
- ファイルシステムを変更する可能性がある
- 外部コマンドを実行する
- 元に戻すのが困難な操作

### Provider Architecture / プロバイダーアーキテクチャ

```
┌─────────────────────────────────────────────────────────────┐
│                     ToolRegistry                            │
│  (プロバイダーを集約、優先度でルーティング)                 │
└─────────────────────────────────────────────────────────────┘
          │              │              │              │              │
          ▼              ▼              ▼              ▼              ▼
   ┌──────────┐   ┌──────────┐   ┌──────────┐   ┌──────────┐   ┌──────────┐
   │ Builtin  │   │   CLI    │   │  Custom  │   │  Script  │   │   MCP    │
   │ Provider │   │ Provider │   │ Provider │   │ Provider │   │ Provider │
   └──────────┘   └──────────┘   └──────────┘   └──────────┘   └──────────┘
   最小限の        rg, fd, gh     init.lua        ユーザー        MCP サーバー
   フォールバック   等をラップ    で定義した       スクリプト      を統合
   (優先度: -100)  (優先度: 50)  カスタムツール   (優先度: 75)   (優先度: 100)
                                 (優先度: 75)
```

優先度が高いプロバイダーが同じ名前のツールを提供している場合、そちらが優先されます。
例えば、CLI Provider の `grep_search`（rg ベース）が Builtin Provider の `grep_search` より優先されます。

### Provider Types / プロバイダーの種類

| Provider | Priority | Status | Description |
|----------|----------|--------|-------------|
| **Builtin** | -100 | 実装済み | 最小限の組み込みツール（フォールバック） |
| **CLI** | 50 | 実装済み | システム CLI ツールのラッパー（grep/rg, find/fd） |
| **Custom** | 75 | 実装済み | init.lua (`quorum.tools.register`) で定義するユーザーカスタムツール |
| **Script** | 75 | 将来 | ユーザー定義スクリプト |
| **MCP** | 100 | 将来 | MCP サーバー経由のツール |

### Custom Tools / カスタムツール

カスタムツールは、CLI コマンドを `init.lua` の `quorum.tools.register()` で定義するだけで
ファーストクラスのツールとして登録できる仕組みです。

- **コマンドテンプレート**: `{param_name}` プレースホルダーでパラメータを埋め込み
- **シェルエスケープ**: パラメータ値は自動的にシェルエスケープされ、インジェクション攻撃を防止
- **安全デフォルト**: リスクレベルは未指定の場合 `high`（safe by default）
- **優先度 75**: CLI プロバイダー（50）より高く、MCP（100）より低い位置

登録手順は [How to Add Custom Tools](../how-to/add-custom-tools.md) を参照してください。

### Review Vote Tools / 審査の票に渡す道具 (#402)

headless `review` を道具あり（`review.tools = read`）で流すと、投票するモデルは、実行側の `ToolSpec` のうち、
定義に審査の票に渡してよい印（`ReviewReadMark`）が付いた道具を全部、`ToolSpec` に登録した順に受け取ります。
既定で印が付いているのは `read_file`・`glob_search`・`grep_search` の 3 つだけです。

道具を審査の票に渡すには、その道具の定義を作るコードで、`ToolDefinition::with_review_read_mark()` を呼んで
印を付けます。印は、その道具の呼び出しの記録（`votes[].tool_report`）に残す引数の一覧を、`RecordedToolArg`
（`path`・`pattern`・`base_dir`・`file_pattern`・`offset`・`limit`）で持ちます。記録が持てない引数は名指せません。
印は `Serialize` と `Deserialize` の対象にならないので、外から読み込んだ定義は印を持ちません。

次の道具には、印を付けられません。

- 危うさの水準が `High` の道具: 票のループは、渡した道具の呼び出しを、危うさの水準も HiL も見ずに実行します。
  そこで、`review` は、印の付いた `High` の道具を見つけると、モデルを呼ぶ前に、道具の名前を書いたエラーで止まります。
- Lua で登録した道具（`quorum.tools.register`）: 印を付ける手段がありません。Lua の道具の中身はコマンドの実行で、
  審査の票にはコマンドを実行する道具を渡さないためです。Lua が印の付いた組み込みの道具と同じ名前を登録すると、
  定義が置き換わって印が外れ、その道具は審査の票に渡らなくなります。

印の付いた道具が 1 つも無いときも、`review` はモデルを呼ぶ前にエラーで止まり、道具なしの審査に切り替えません。
結果の `review_tool_names` は、実際に票に渡した道具の名前を、渡した順に並べた配列です。

### Web Tools / Web ツール (`web-tools` feature)

Web ツールは `web-tools` feature flag で有効化されます（CLI crate ではデフォルト有効）。

**`web_fetch`**: URL からページを取得し、HTML をテキストに変換して返します。
- `script`, `style`, `noscript`, `svg` タグは除外
- デフォルト最大 50KB のテキストを返却（`max_length` パラメータで変更可能）
- レスポンスの最大サイズは 5MB

**`web_search`**: DuckDuckGo Instant Answer API を使用した Web 検索。API Key 不要。
- 即座に使える検索結果（Abstract, Answer, Definition, Related Topics）を返却
- より詳細な情報が必要な場合は `web_fetch` で直接 URL にアクセス

ビルド方法は [How to Add Custom Tools](../how-to/add-custom-tools.md#enable-web-tools--web-ツールを有効化する) を参照してください。

### CLI Tool Enhancement / CLI ツールの強化

CLI プロバイダーは標準ツールをデフォルトとしつつ、高速な代替ツールを検知して提案します。

| Tool | Standard (Default) | Enhanced (Recommended) | Improvement |
|------|-------------------|------------------------|-------------|
| `grep_search` | `grep` | `rg` (ripgrep) | ~10x faster, .gitignore support |
| `glob_search` | `find` | `fd` | ~5x faster, simpler syntax |
| `read_file` | `cat` | `bat` | Syntax highlighting |

---

## Configuration / 設定

カスタムツールの登録は `quorum.tools.register()`（[Configuration Reference](./configuration.md) 参照）。
CLI エイリアス（`grep_search` → `rg` 等）は現在 infrastructure 内蔵のデフォルトで管理され、
強化ツールは自動検出されます。MCP サーバー統合は将来の構想です。

## Architecture / アーキテクチャ

### Key Files / 主要ファイル

| File | Description |
|------|-------------|
| `domain/src/tool/entities.rs` | `ToolDefinition`, `ToolCall`, `ToolSpec`, `RiskLevel` |
| `domain/src/tool/value_objects.rs` | `ToolResult`, `ToolError` |
| `domain/src/tool/traits.rs` | `ToolValidator` trait |
| `application/src/ports/tool_executor.rs` | `ToolExecutorPort` trait |
| `infrastructure/src/tools/mod.rs` | `default_tool_spec()`, `read_only_spec()` |
| `infrastructure/src/tools/registry.rs` | `ToolRegistry` 実装 |
| `infrastructure/src/tools/builtin/provider.rs` | `BuiltinProvider` (priority: -100) |
| `infrastructure/src/tools/cli/provider.rs` | `CliToolProvider` (priority: 50) |
| `infrastructure/src/tools/cli/discovery.rs` | 強化ツール検知ロジック |
| `infrastructure/src/tools/custom_provider.rs` | `CustomToolProvider` (priority: 75) |
| `infrastructure/src/scripting/tools_api.rs` | `quorum.tools.register`（Lua カスタムツール登録 API） |
| `infrastructure/src/tools/cli/config.rs` | `CliToolsConfig`（エイリアス・強化ツール定義） |
| `infrastructure/src/tools/file.rs` | `read_file`, `write_file` 実装 |
| `infrastructure/src/tools/command.rs` | `run_command` 実装 |
| `infrastructure/src/tools/search.rs` | `glob_search`, `grep_search` 実装 |
| `infrastructure/src/tools/project_root.rs` | `ProjectRoot`（読み取りの道具をプロジェクトのルートの中に限る判定、#372） |
| `infrastructure/src/tools/glob_walk.rs` | `ConfinedGlob`（ルートの外へ降りない glob 探索、#372） |
| `infrastructure/src/tools/web/mod.rs` | Web ツールモジュール (`web-tools` feature) |
| `infrastructure/src/tools/web/fetch.rs` | `web_fetch` 実装 |
| `infrastructure/src/tools/web/search.rs` | `web_search` 実装 |

### Data Flow / データフロー

```
Agent (RunAgentUseCase)
    │
    ▼
ToolExecutorPort.execute(ToolCall)
    │
    ▼
ToolRegistry
    │
    ├── 1. ToolCall のバリデーション (ToolValidator)
    │
    ├── 2. プロバイダー選択（優先度順）
    │   ├── Custom Provider (75) ← init.lua 定義のカスタムツール
    │   ├── CLI Provider (50)    ← 同名ツールがあればこちら優先
    │   └── Builtin (-100)       ← フォールバック
    │
    └── 3. ToolResult を返却
```

### ToolProvider Trait

```rust
#[async_trait]
pub trait ToolProvider: Send + Sync {
    /// 一意な識別子 (e.g., "builtin", "cli", "mcp:filesystem")
    fn id(&self) -> &str;

    /// 表示名
    fn display_name(&self) -> &str;

    /// 優先度 (高い方が優先)
    fn priority(&self) -> i32 { 0 }

    /// プロバイダーが利用可能か確認
    async fn is_available(&self) -> bool;

    /// 利用可能なツールを検出
    async fn discover_tools(&self) -> Result<Vec<ToolDefinition>, ProviderError>;

    /// ツール実行
    async fn execute(&self, call: &ToolCall) -> ToolResult;
}
```

### ToolExecutorPort

```rust
#[async_trait]
pub trait ToolExecutorPort: Send + Sync {
    fn tool_spec(&self) -> &ToolSpec;
    fn has_tool(&self, name: &str) -> bool;
    fn get_tool(&self, name: &str) -> Option<&ToolDefinition>;
    fn available_tools(&self) -> Vec<&str>;
    async fn execute(&self, call: &ToolCall) -> ToolResult;
    fn execute_sync(&self, call: &ToolCall) -> ToolResult;
}
```

### Adding New Tools / ツール追加ガイド

- 設定のみで追加: [How to Add Custom Tools](../how-to/add-custom-tools.md)
- Rust での実装（BuiltinProvider / 新規 ToolProvider）: [How to Extend the Codebase](../how-to/extend-the-codebase.md)

---

## Related Features / 関連機能

- [How to Add Custom Tools](../how-to/add-custom-tools.md) - カスタムツールの登録手順
- [Agent System Reference](./agent-system.md) - ツールを使って自律タスク実行
- [Agent Behavior](../explanation/agent-behavior.md) - 高リスクツールの Consensus レビュー
- [Configuration Reference](./configuration.md) - `quorum.tools.register` API

<!-- LLM Context: Tool System はプラグインベースのアーキテクチャ。5つの組み込みツール（read_file, write_file, run_command, glob_search, grep_search）+ 2つの Web ツール（web_fetch, web_search、web-tools feature flag）。RiskLevel で Low/High に分類。ToolRegistry が優先度ベースでプロバイダーをルーティング（Builtin:-100, CLI:50, Custom:75, MCP:100）。Custom Provider（infrastructure/src/tools/custom_provider.rs）は init.lua の quorum.tools.register でユーザー定義の CLI コマンドをファーストクラスのツールとして登録可能。コマンドテンプレートは {param_name} プレースホルダーを使い、パラメータはシェルエスケープされる。リスクレベルはデフォルト high（safe by default）。ToolResultMetadata フィールド: duration_ms, bytes, path, exit_code, match_count（domain/src/tool/value_objects.rs）。ToolSchemaPort（application/src/ports/tool_schema.rs）が JSON Schema 変換を担当。主要ファイルは domain/src/tool/（entities.rs, value_objects.rs, traits.rs）、application/src/ports/tool_executor.rs、application/src/ports/tool_schema.rs、infrastructure/src/tools/（registry.rs, custom_provider.rs, schema.rs）、infrastructure/src/scripting/tools_api.rs。 -->
