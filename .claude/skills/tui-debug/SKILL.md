---
name: tui-debug
description: copilot-quorum の TUI を headless + JSON-RPC ソケット(Remote Control API)で起動し、画面の取得・操作・検証をする手順。TUI のバグ再現、修正の実機確認、キーバインドや HiL モーダルのデバッグをするときに使う。
---

# Debugging the TUI (Remote Control API)

Claude Code (や他のコーディングエージェント) から実際に TUI を起動して「見て・操作して・検証する」ためのワークフロー。
TUI のバグ再現・修正確認はコードリーディングだけで済ませず、この方法で実機確認すること。

```bash
# 1. Build first, then launch headless with a JSON-RPC socket (TTY 不要 — #303)
#    ソケットパスは短く (Unix socket の SUN_LEN ~108 文字制限。長いと "path must be shorter than SUN_LEN" で落ちる)
cargo build
./target/debug/copilot-quorum --headless --listen /tmp/quorum-dbg.sock &

# 2. Drive it with the built-in client (method 一覧は rpc.discover か docs/reference/tui-remote-control.md — #302)
./target/debug/copilot-quorum rpc --socket /tmp/quorum-dbg.sock state.get                          # モード・モデル・flash 等
./target/debug/copilot-quorum rpc --socket /tmp/quorum-dbg.sock command.exec '{"command": "init!"}' # `:` コマンド実行
./target/debug/copilot-quorum rpc --socket /tmp/quorum-dbg.sock input.send '{"text": "Fix the bug"}'
./target/debug/copilot-quorum rpc --socket /tmp/quorum-dbg.sock hil.respond '{"decision": "approve"}'

# 3. "See" the screen — ユーザーが見ているものと同じ画面をオフスクリーン描画で取得
./target/debug/copilot-quorum rpc --socket /tmp/quorum-dbg.sock screen.capture '{"width": 140, "height": 40}' \
  | python3 -c "import json,sys; print('\n'.join(json.load(sys.stdin)['lines']))"
./target/debug/copilot-quorum rpc --socket /tmp/quorum-dbg.sock pane.read '{"last": 5}'            # 会話ログを構造化 JSON で

# 4. Clean up (:qa! は常にアプリ終了。:q! はタブが複数あるとタブクローズになるので注意)
./target/debug/copilot-quorum rpc --socket /tmp/quorum-dbg.sock command.exec '{"command": "qa!"}'
```

`scripts/tui-rpc.py` は同じワイヤ形式(LSP Content-Length + JSON-RPC 2.0)を話す
プロトコル参照実装として引き続き存在する。`copilot-quorum rpc` が使えない環境
(ビルド前など)ではそちらでも同じソケットを操作できる。

Tips:
- `rpc.discover` で今呼べる全メソッド(params スキーマ + 説明)、`commands.list` /
  `keymaps.list` で `:` コマンド・キーバインド一覧、`config.keys` / `config.get` /
  `config.set` で設定の読み書きができる(TUI の `:config` や Lua と同じ挙動 — #302)
- `screen.capture` を実行前後で取れば「修正が画面にどう反映されたか」を diff で検証できる
- LLM 呼び出しを伴う操作 (`init!` 等) は非同期。完了は `pane.read` のメッセージ (例: "Context saved to") をポーリングして検知する
- `keys.feed` はキーボードと同一のディスパッチ経路なので、キーバインドや HiL モーダルのデバッグにも使える
- `--headless` は `--listen` 必須（付けないと起動時に clap がエラーで止める）。`:q!`/`:qa` に加え SIGINT/SIGTERM でも graceful shutdown する
