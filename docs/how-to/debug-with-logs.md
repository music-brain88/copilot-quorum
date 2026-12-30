# How to Debug with Logs / ログでデバッグする

> Enable operation logs, conversation transcripts and transport dumps
>
> 操作ログ・会話トランスクリプト・Transport dump を有効化して調査する

---

## Enable debug logging / デバッグログを有効化する

操作ログは `RUST_LOG` 環境変数、または `-v` フラグで制御します:

```bash
# デバッグログ有効化
RUST_LOG=debug cargo run -p copilot-quorum -- "Your question"

# 特定クレートのみ
RUST_LOG=quorum_infrastructure=trace cargo run -p copilot-quorum -- "Your question"

# CLI フラグで段階的に増加
copilot-quorum -v "Your question"      # verbose
copilot-quorum -vv "Your question"     # more verbose
copilot-quorum -vvv "Your question"    # trace 相当
```

---

## Control conversation transcripts / 会話ログの出力先を変える

会話トランスクリプト（JSONL）はデフォルトで自動生成されます:

```bash
# 出力先ディレクトリを指定
copilot-quorum --log-dir ./my-logs "Your task"

# 会話ログファイルを無効化
copilot-quorum --no-log-file "Your task"
```

ログのファイルにはプロンプトの全文が書かれるため、copilot-quorum はログを持ち主だけが読める権限で作ります。

- ログのファイル（`.log` と `.conversation.jsonl`）は `0600` で作られます。
- 既定の置き場（`~/.local/share/copilot-quorum/logs`）は `0700` で作られます。古いバージョンが作った置き場が `0755` などの広い権限で在るときは、起動時に `0700` に直されます。
- `--log-dir` に既に在るディレクトリを渡したときは、copilot-quorum はその権限を変えません。権限が広い（group か other のビットが立っている）ときは、stderr に次のような警告が 1 回出ます。必要なら、そのディレクトリを持ち主だけが入れる権限（mode 700）に自分で直してください。

```
Warning: Log directory ./my-logs is accessible by other users (mode 755). Log files contain the full text of prompts; restricting the directory to owner-only access (mode 700) is recommended.
```

- `--log-dir` に無いディレクトリを渡したときは、copilot-quorum がそのディレクトリを `0700` で作ります。

詳細は [Logging リファレンスの「ログのファイルとディレクトリの権限」](../reference/logging.md#ログのファイルとディレクトリの権限) を参照してください。

---

## Which log to look at / どのログを見るべきか

| シナリオ | 使うべきログ |
|---------|------------|
| 「セッション作成に失敗した」 | `tracing::warn!` (操作ログ) |
| 「LLM が 500 トークン返した」 | `ConversationLogger` (会話ログ) |
| 「TCP 上の raw メッセージ内容」 | `tracing::debug!` (transport dump) |
| 「ツール実行に 3 秒かかった」 | 両方（操作ログ + 会話ログの metadata） |

JSONL スキーマとログの内部構造は [Logging Reference](../reference/logging.md) を参照してください。

---

## Related / 関連

- [Logging Reference](../reference/logging.md) - 3 種類のログの仕組みと JSONL スキーマ
- [CLI Reference](../reference/cli.md) - `-v` / `--log-dir` / `--no-log-file` フラグ
