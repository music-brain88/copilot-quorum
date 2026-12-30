# How to Manage Project Context / プロジェクトコンテキストを管理する

> Generate and control the project context the agent reads before working
>
> エージェントが作業前に読み込むプロジェクトコンテキストの生成と制御

---

## Generate project context with /init / `/init` でコンテキストを生成する

```bash
# ワンショットで生成
copilot-quorum /init

# REPL / TUI 内から（--force で再生成）
/init
/init --force
```

`/init` はプロジェクトの情報を収集し、`.quorum/context.md` を生成します。
このファイルはエージェントがプロジェクトを理解するためのコンテキストとして使用されます。

---

## What gets loaded / 読み込まれるファイル

読み込み対象ファイル（優先度順）:

| Priority | File | Description |
|----------|------|-------------|
| 1 | `.quorum/context.md` | 生成された Quorum コンテキスト |
| 2 | `CLAUDE.md` | ローカルプロジェクト指示 |
| 3 | `README.md` | プロジェクト README |
| 4 | `docs/**/*.md` | docs ディレクトリ内の全 Markdown |
| 5 | `Cargo.toml` / `package.json` / `pyproject.toml` | ビルド設定 |

`.quorum/context.md` と `CLAUDE.md` は Primary Context です。どちらかが在ると、エージェントは
Context Gathering フェーズでプロジェクトの探索を省き、優先度が高い方の中身をプロンプトに入れます。

copilot-quorum は、既定ではホームの `~/.claude/CLAUDE.md` を読みません。読ませる手順は次の節にあります。

copilot-quorum は、プロジェクトの側で読むファイル（`docs/**/*.md` を含む）のうち、実体のパスが `~/.claude/CLAUDE.md` と同じものを、
プロジェクトのファイルとして読みません。たとえば、作業ディレクトリが `~/.claude` のときの `CLAUDE.md` と、
`~/.claude/CLAUDE.md` へのシンボリックリンクがこれに当たります。この文書は、次の節の設定キーで明示したときだけ、補助の文脈として入ります。

定義ファイル: `domain/src/context/`（`ProjectContext`, `KnownContextFile`）、
`infrastructure/src/context/`（`LocalContextLoader`）

---

## Read your home ~/.claude/CLAUDE.md / ホームの `~/.claude/CLAUDE.md` を読ませる

copilot-quorum は、既定ではホームの `~/.claude/CLAUDE.md` を読みません。この文書は利用者の個人の全体の設定であり、
作業ディレクトリのプロジェクトの文脈ではないためです。エージェントにこの文書を読ませたいときは、
設定キー `context.home_claude_md` を `true` にします。

```lua
-- ~/.config/copilot-quorum/init.lua
quorum.config.set("context.home_claude_md", true)
```

`context.home_claude_md` が `true` のとき、copilot-quorum は次のように動きます。

- エージェントの Context Gathering フェーズは、`~/.claude/CLAUDE.md` を補助の文脈として読みます。
- copilot-quorum は、この文書を Primary Context にしません。プロジェクトに `.quorum/context.md` と
  `CLAUDE.md` が無ければ、エージェントはこの文書が在ってもプロジェクトを探索します。
- プロンプトには、この文書の先頭の 1000 バイトまで（README と同じ上限）が、Primary Context と別の見出しの下に入ります。見出しは
  `User's Global Instructions (the user's personal settings for all projects, read from ~/.claude/CLAUDE.md; this is not context about this project)`
  で、この文書が利用者の個人の設定でありプロジェクトの文脈ではないことをモデルに伝えます。
- `/init` は、`context.home_claude_md` の値に関係なく、この文書を材料として読み込みません。`/init` が作る
  `.quorum/context.md` はプロジェクトの文脈なので、利用者の個人の設定をその材料に入れないためです。

copilot-quorum はエージェントへの依頼を始めるたびにこの値を読みます。Lua が実行中に値を変えると、次の依頼から新しい値が使われます。

### What this setting does not cover / この設定が決めないこと

`context.home_claude_md` が決めるのは、copilot-quorum が自分で `~/.claude/CLAUDE.md` を読み込んでプロンプトに入れるかどうかだけです。
モデルが道具（`read_file`・`grep_search`・Copilot CLI の組み込みの道具など）で自分からこのファイルを開くことは、この設定では止まりません。
文脈を探索するエージェントは道具を使えます。エージェントのモデルがこのファイルを読む操作を選ぶと、
値が `false` でも、ファイルの中身はそのモデルに渡ります。ただし、copilot-quorum 自身の読み取りの道具（`read_file`・`grep_search`・`glob_search`）は、
プロジェクトのルート（`-w/--working-dir` の値か、起動したときのカレントディレクトリ）の外を読みません（Issue #372）。
ホームの `~/.claude/CLAUDE.md` がルートの外に在れば、これらの道具はこのファイルを読めません。
Copilot CLI の組み込みの道具がプロジェクトの外を読む経路は残っていて、Issue #381 で扱います。
道具が読めるパスの決まりは [tool-system.md](../reference/tool-system.md#project-root--読み取りの道具が読めるパス-372) を参照してください。
`/init` の分析と統合のセッションは、道具を使えないセッションです。モデルは、プロンプトに埋め込まれたプロジェクトのファイルと分析の文章だけから答え、
このファイルを道具で開くことはできません（#372）。

### Where the file goes / 文書が渡るプロンプトとモデル

`context.home_claude_md` が `true` のとき、`~/.claude/CLAUDE.md` は、エージェントが集めた文脈と一緒に次のプロンプトに入ります。
提供元が違うモデルを `models.review` に並べていると、この文書はその全部のモデルに送られます。

| プロンプト | 渡る先 | 文書が入るか |
|---|---|---|
| 計画の作成 | Solo は `models.decision`、Ensemble は `models.review` の全部のモデル | 入る |
| 計画審査と行動審査 | `models.review` の全部のモデル | 入る |
| タスクの実行 | 実行役のモデル | 入る（タスクの `context_mode` が `fresh` のときは入らない） |
| `/init` の分析と統合 | `models.review` の全部のモデル | 入らない |
| 計画の投票・最終審査・実行の要約 | 該当のモデル | 入らない |
| Quorum Discussion・Ask・`review` | 該当のモデル | 入らない |

### Before #367 / 以前の動作との違い

#367 の前の copilot-quorum は、`~/.claude/CLAUDE.md` をいつも読みました。プロジェクトに `.quorum/context.md` と
`CLAUDE.md` が無いときは、この文書を Primary Context にして、プロジェクトの探索を省きました。
`context.home_claude_md` を `true` にして戻るのは読み込みだけです。copilot-quorum は、この文書を Primary Context にせず、
この文書を理由に探索を省くこともしません。

---

## Control context size / コンテキスト量を制御する

タスク実行間で持ち越す結果コンテキストの量は `context_budget.*` キーで調整できます:

```lua
-- ~/.config/copilot-quorum/init.lua
quorum.config.set("context_budget.max_entry_bytes", 20000)   -- 単一タスク結果の上限
quorum.config.set("context_budget.max_total_bytes", 60000)   -- 全過去結果の合計上限
quorum.config.set("context_budget.recent_full_count", 3)     -- 完全保持する直近結果数
```

全キーは [Configuration Reference](../reference/configuration.md) を参照してください。

---

## Related / 関連

- [Configuration Reference](../reference/configuration.md) - `context_budget.*` と `context.home_claude_md` キーの詳細
- [Agent Behavior](../explanation/agent-behavior.md) - Context Gathering フェーズの位置づけ
- [CLI Reference](../reference/cli.md) - `/init` コマンド
