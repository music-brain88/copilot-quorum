# How to Run a Headless PR/Diff Review / ヘッドレスで PR/diff レビューを実行する

> Run a multi-model Quorum review of a PR or diff from the CLI, CI, or another cockpit — no TUI required
>
> CLI・CI・他のコックピットから、TUI なしで多モデル Quorum レビューを実行する

---

## Basic usage / 基本の使い方

```bash
# PR 番号を指定（gh CLI で diff + title を取得）
copilot-quorum review --pr 123

# 標準入力から diff を渡す（gh 非依存）
git diff main...feature | copilot-quorum review

# ファイルで diff を渡し、レビュー観点を指示
copilot-quorum review --diff changes.patch --focus "並行処理の安全性"
```

デフォルト出力（`--output synthesis`）は、モデレーターが投票内訳を統合した Markdown レビューをそのまま stdout に出します。`gh pr comment 123 --body-file -` のようにパイプして人間向けコメントとして使えます。

---

## CI ゲートとして使う / Use as a CI gate

```bash
# --output json で構造化結果を取得
copilot-quorum review --pr "$PR_NUMBER" --output json > review.json
```

終了コードで合否を判定できます:

| Exit code | 意味 |
|-----------|------|
| `0` | 合議承認（定足数を満たし、過半数の cast 票が approve） |
| `1` | 合議否認（定足数を満たし、approve が cast 票の過半数に届かない） |
| `2` | 実行エラー（diff 取得失敗、定足数に満たない合議など） |

**定足数（#339）**: `review` は、設定した審査モデル（`models.review`）から定足数以上の
票（`approve` か `reject`）が投じられたときにだけ、合否を出します。既定（`review.quorum = "majority"`）の
定足数は `models.review` の過半数で、3 モデルなら 2 票、2 モデルなら 2 票、1 モデルなら 1 票です。
`models.review` に同じモデルを重複して書いた場合、そのモデルは 1 回だけ問い合わせ、1 モデルとして数えます。
応答を得られなかったモデルの票（`model_error`）と `abstain` の票は数えません。定足数に満たない
合議は承認とも否認とも扱わず、終了コードは `2` になります。このとき `--output json` は
`"quorum_met": false` と `"approved": false` を持ち、`votes` に全モデルの票を残します（応答を得られなかった
モデルと、審査の途中で異常終了したモデルの票は `model_error` になります）。呼び出し側は、どのモデルの票が
欠けたかを読めます。統合役（`models.moderator`）には問い合わせないため、
`synthesis` は出力されません（`--output synthesis` の stdout は空になり、理由は stderr に出ます）。
全モデルが票を投じたときだけ合否を出したい場合は `review.quorum = "all"` を設定します
（[Configuration Reference](../reference/configuration.md) の `review.*`）。

**終了コードと統合役の結論は食い違うことがあります**: 合否（終了コードと `approved`）は票だけで
決まり、統合役の結論（`synthesis.conclusion`）は合否に関与しません。たとえば否認票の指摘が誤りだと
統合役が判断した場合、終了コードが `1`（否認）のまま、`synthesis.conclusion` が承認を勧めることがあります。
CI の合否は終了コードで判定し、`synthesis.conclusion` は人間向けのコメントとして扱ってください。

```yaml
# 例: GitHub Actions での使用イメージ
- run: copilot-quorum review --pr ${{ github.event.pull_request.number }} --output json > review.json
- run: gh pr comment ${{ github.event.pull_request.number }} --body-file <(jq -r '.synthesis.conclusion' review.json)
```

`--output json` の形状は `quorum_result` v1 契約（[logging.md](../reference/logging.md) 参照）と同一です:

```jsonc
{
  "type": "quorum_result",
  "api_version": 1,
  "topic": "pr_review",
  "target": {"pr": 123, "title": "..."},
  "approved": true,
  "rule": "majority",
  "votes": [
    {"model": "claude-opus-5.5", "verdict": "approve", "reasoning": "...", "confidence": null}
  ],
  "synthesis": {"moderator": "...", "conclusion": "...", "key_points": [], "consensus": [], "disagreements": []},
  "quorum_met": true,
  "timestamp": "2026-07-04T..."
}
```

---

## Configure review models / レビューに使うモデルの設定

投票（`models.review`）と統合（`models.moderator`）に使うモデルは、通常の Quorum レビューと共通の設定キーです:

```lua
quorum.config.set("models.review", { "claude-opus-5.5", "gpt-6.1-sol", "gemini-4-carbon" })
quorum.config.set("models.moderator", "claude-opus-5.5")
```

全設定キーは [Configuration Reference](../reference/configuration.md) を参照してください。

---

## 観測方法 / Observability

`review` はヘッドレス App のラッパーとして動くため、他の interaction form と同じ配管が使えます:

- 実行結果は会話ログ（JSONL）に `quorum_result`（`topic: "pr_review"`）として記録されます（`--log-dir` / `--no-log-file` で制御）
- Lua の `quorum.on("QuorumResult", fn)` でも観測できます
- 内部的には `InteractionForm::Review` の spawn なので、将来 Remote Control API の `interaction.spawn {"form": "review", "query": "<diff>"}` からも同じ経路で呼び出せます（PR メタデータ・focus 込みのヘッドレス起動は `review` サブコマンドが提供）

---

## Related / 関連

- [CLI Reference](../reference/cli.md) - `review` サブコマンドの全オプション
- [Logging Reference](../reference/logging.md) - `quorum_result` イベントと JSONL 会話ログ
- [How to Run a Quorum Discussion](./run-a-quorum-discussion.md) - 対話的な Quorum Discussion（`/council`, `:discuss`）
- [TUI Remote Control API](../reference/tui-remote-control.md) - `--headless --listen` と `interaction.spawn`
