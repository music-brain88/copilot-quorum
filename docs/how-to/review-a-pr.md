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
| `2` | 実行エラー（diff 取得失敗、定足数に満たない合議、道具ありの `--pr` の審査で PR の先頭のコミットが `-w` のリポジトリに無いときなど） |

**票の判定（#340）**: `review` は各審査モデルに、応答の最後に `VERDICT: APPROVE` か
`VERDICT: REJECT` の 1 行（判定行）を書き、その後ろに何も書かないよう指示し、この判定行だけから票を読みます。
判定行として読むのは、応答の最後の空でない行だけです（#361）。判定行の後ろに文が続く応答と、応答の途中だけに
判定行が在る応答は、判定行が無い応答として扱います。本文の語
（`unsafe` や `reject` など）は票に影響しません。判定行の大文字と小文字の違い、行の前後の空白、
コロンの前後の空白、全角のコロン（`：`）、末尾の `.`、Markdown の強調の記号（`*` と `_`）と
コードの記号（`` ` ``）は許容します。箇条書きの行（行頭が `- `・`* `・`+ `・`1. ` のような印で始まる行）と、
行頭が `#` か `>` の行は、判定行として読みません。`*` の直後に文字が続く `*VERDICT: APPROVE*` は、強調として
読みます。フェンスのコードブロック（行頭がバッククォートかチルダ 3 つ以上で始まる行で開き、同じ印だけの行で閉じる範囲）の中の行は、
判定行として読みません（#361）。審査役がプロンプトの判定行の例をフェンスの中に引用しても、票になりません。閉じられないまま
応答が終わったフェンスは、応答の最後までをフェンスの中として扱います。1 行のコードの印で囲んだ判定行（`` `VERDICT: APPROVE` ``）は、
フェンスの外なら今までどおり読みます。判定行が無い応答と、
判定行が食い違う応答は、票を投じていない応答として `no_verdict` の票になります。`no_verdict` の票は
承認にも否認にも数えず、`reasoning` に応答の全文を残します。Agent の計画審査と行動審査は
同じ判定行を読みますが、判定できない応答を否認として扱います（#358）。

**フェンスの読み違いへの備え（#362, #377）**: フェンスの追跡は、箇条書き・引用・HTML のブロックを追いません。このため追跡は
フェンスの範囲を読み違えることがあり、CommonMark ではコードブロックの中に在る最後の行の `VERDICT: APPROVE` を
承認として読むおそれがあります。そこで、承認には厳しい検査を足しています。バッククォートかチルダが 3 つ以上続く印の行のうち、
読み方が箇条書き・引用・字下げに左右される行を 1 つでも含む応答と、検査の追跡で最後の行がフェンスの中に在る応答では、
最後の行の `VERDICT: APPROVE` を承認として読みません。読み方が左右される印の行は、次の 5 つです。

- 箇条書きの印や `>` の後ろの印（`` - ``` `` や `` > ``` ``）
- フェンスの外で、4 つ以上の空白かタブで字下げした印
- 文の途中の印（同じ行の後ろに別のバッククォートが在るバッククォートの印は、1 行のコードの印として読むので含みません）
- フェンスの中で、開いた行より 1〜3 つ多い空白で字下げした閉じる形の行と、タブで字下げした閉じる形の行（閉じる形の行は、
  開いた印と同じ印を開いた行以上の数だけ並べ、ほかに空白とタブしか無い行です。4 つ以上多い空白で字下げした閉じる形の行は、
  フェンスの中身として読みます）
- フェンスの中で、開いた行より字下げの少ない、空でない行（空でない行は、空白とタブ以外の文字を含む行です）

検査は、次の 3 つの場合にも、最後の行の `VERDICT: APPROVE` を承認として読みません（1 つ目と 2 つ目は PR #370 のレビュー、3 つ目は #377）。

- 応答が単独の CR（直後が LF でない CR）を含むとき。CommonMark は単独の CR でも行を分けますが、追跡は分けないので、
  2 つの行を 1 つの行として読むおそれがあります。CRLF は今までどおり 1 つの行の区切りとして読みます。
- 検査の追跡でフェンスの外に在る行が、`VERDICT: REJECT` の判定行のとき。この行は、追跡がフェンスを読み違えて、
  フェンスの中の行として読み飛ばした行です。追跡は、4 つ以上の空白で字下げした印の行や、前後に U+00A0 か U+3000 の
  空白を置いた印の行を、閉じる行として読むことがあります。このとき判定行は実際には食い違っています。検査の追跡でも
  フェンスの中に在る `VERDICT: REJECT` の行（判定行の例の引用）は、承認を妨げません。
- 検査の追跡でフェンスの外に在る行が、HTML のブロックを始めうる行のとき。HTML のブロックを始めうる行は、行頭から空白・タブ・
  コンテナの印を繰り返し除いた残りが `<` で始まる行です。コンテナの印は、引用の `>`（後ろに空白が無くても除きます。
  CommonMark では `><!--` も引用です）と、後ろに空白かタブが在る箇条書きの印（`-`・`+`・`*`）と番号の印（1〜9 桁の数字と
  `.` か `)`）です。字下げの空白は、4 つ以上でも全部除きます。HTML のブロック（`<!--` で始まるコメントや、`<div>` のような
  タグで始まるブロック）の中の印の行は、CommonMark ではフェンスを開きません。ところが追跡と検査は、この行をフェンスを開く行
  として読み、次の印の行を閉じる行として読みます。CommonMark ではその次の印の行が新しいフェンスを開くので、追跡はコード
  ブロックの中の最後の行を承認として読むおそれがあります。検査は HTML のブロックを追わないので、HTML のブロックを始めうる行を
  1 つでも含む応答の承認を読みません。印の行を含まない `<details>` の行を含む承認と、行頭が自動リンク（`<https://example.com>`）
  の行を含む承認も、同じ扱いになります。自動リンクの行は CommonMark では HTML のブロックを始めませんが、検査は区別しません。
  検査の追跡でもフェンスの中に在る `<` の行と、行の途中の `<`（`a < b`、`` `Vec<T>` ``、`- x < 3`）は、承認を妨げません。

3 つまでの空白で字下げして開き、同じ字下げの行で閉じるフェンスは、検査を通ります。フェンスの中の、開いた印より短い印の行と
行の途中の印も、フェンスの中身として読むので検査を通ります。検査を通らない応答の `VERDICT: APPROVE` は、`review` では
`no_verdict` の票になり、Agent の計画審査と行動審査では REJECT の票になります。`VERDICT: REJECT` は、この検査をせずに
今までどおり読みます。

**CommonMark の参照実装との突き合わせ（#377）**: 実装担当は、CommonMark の参照実装 cmark 0.31.2 と結果を突き合わせました。
候補の行から作った 1,412,322 件の応答のうち、この関数が `VERDICT: APPROVE` を承認として読み、cmark では最後の行がコード
ブロックの中に在る応答は 0 件でした。この 0 件は、PR #385 の本文に書いた候補の行（印の行、文、判定行、コンテナの印の後ろと
字下げした HTML の行など 74 種）から作った応答の範囲での結果です。候補の外の書き方で読み違いが残っていないことまでは
確かめていません。

**定足数（#339）**: `review` は、設定した審査モデル（`models.review`）から定足数以上の
票（`approve` か `reject`）が投じられたときにだけ、合否を出します。既定（`review.quorum = "majority"`）の
定足数は `models.review` の過半数で、3 モデルなら 2 票、2 モデルなら 2 票、1 モデルなら 1 票です。
`models.review` に同じモデルを重複して書いた場合、そのモデルは 1 回だけ問い合わせ、1 モデルとして数えます。
応答を得られなかったモデルの票（`model_error`）、判定行の無い応答の票（`no_verdict`）、票を待つ時間の
上限を超えた票（`timed_out`、#405）、`abstain` の票は数えません。定足数に満たない
合議は承認とも否認とも扱わず、終了コードは `2` になります。このとき `--output json` は
`"quorum_met": false` と `"approved": false` を持ち、`votes` に全モデルの票を残します（応答を得られなかった
モデルと、審査の途中で異常終了したモデルの票は `model_error`、応答に判定行が無かったモデルの票は
`no_verdict`、上限の時間の内に応答を返さなかったモデルの票は `timed_out` になります）。呼び出し側は、どのモデルの票が
欠けたかを読めます。統合役（`models.moderator`）には問い合わせないため、
`synthesis` は出力されません（`--output synthesis` の stdout は空になり、理由は stderr に出ます）。
全モデルが票を投じたときだけ合否を出したい場合は `review.quorum = "all"` を設定します
（[Configuration Reference](../reference/configuration.md) の `review.*`）。

**時間の上限（#405）**: `review` は、票を既定で 300 秒、統合役を既定で 90 秒まで待ちます。300 秒は全部の
票に共通の締切で、締切までに応答を返さなかったモデルの票は `timed_out` の票になります。`timed_out` の票は
承認にも否認にも数えず、投じられた票にも数えません。たとえば 3 モデルのうち 1 つが応答を返さず、残る 2 つが
票を投じた回は、既定の定足数（2 票）を満たすので、`review` は締切の時刻に、2 つの票と集計で合否を出します。
全部のモデルが応答を返さなかった回は、定足数を満たさないので、終了コードは `2` になります。票が定足数を
満たした回は、統合役が 90 秒の内に返さなくても、統合役のセッションの作成や応答がエラーになっても、
`review` は票と集計を持つ結果を返します。その回の終了コードは票のとおり `0` か `1` で、`--output json` は
`"quorum_met": true` で `synthesis` を持たず、`--output synthesis` の stdout は空になります。`review` は、
統合役の結果が無い理由を stderr に 1 行で書きます。上限は、設定キー `review.vote_timeout_secs` と
`review.synthesis_timeout_secs`、または引数 `--vote-timeout <SECS>` と `--synthesis-timeout <SECS>`（どちらも
1 以上の整数の秒）で変えられます。上限なしの値はありません。`review` を時間の上限つきで呼ぶスクリプト
（`timeout` コマンドなど）は、呼び出し側の上限を「票の上限 + 統合役の上限 + 30 秒」以上にしてください。既定
では 420 秒以上です。

```bash
# 票を 10 分、統合役を 3 分まで待ち、呼び出し側は 900 秒で打ち切る
timeout 900 copilot-quorum review --pr 123 --output json --vote-timeout 600 --synthesis-timeout 180
```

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
  "review_tools": "none",
  "review_tool_names": [],
  "timestamp": "2026-07-04T..."
}
```

`review_tools` は、投票するモデルに道具を渡したかどうかを表します（#388）。値は `"none"`（道具なし）か
`"read"`（読み取りの道具あり）で、`review` は道具なしの審査でも `"none"` を出します。この欄が無い記録は、
#388 より前の copilot-quorum が出したものです。`review_tool_names` は、実際に投票するモデルに渡した道具の名前を、
渡した順に並べた配列です（#402）。道具ありの審査の既定は `["read_file", "glob_search", "grep_search"]` で、
道具なしの審査では空の配列です。`review_tools` が入る記録には、必ず `review_tool_names` も入ります。

道具ありの審査（`review_tools` が `"read"`）では、票ごとに、その票が呼んだ道具の記録 `tool_report` が入ります
（#396）:

```jsonc
"votes": [
  {"model": "...", "verdict": "reject", "reasoning": "...", "confidence": null,
   "tool_report": {
     "ending": "final",                 // final / cut_off / no_final_answer / error
     "executed": 2, "after_limit": 0, "not_available": 1,
     "calls": [                         // モデルが呼んだ順
       {"tool": "grep_search", "pattern": "fn collect_files", "path": "infrastructure", "status": "ok"},
       {"tool": "read_file", "path": "infrastructure/src/tools/search.rs", "offset": 360, "limit": 50, "status": "ok"},
       {"tool": "run_command", "status": "not_available"}
     ]}}
]
```

`calls` の長さは、`executed`・`after_limit`・`not_available` の和です。`read_file` の `offset` と `limit` は、
`read_file` の引数の値をそのまま出します。道具なしの審査の票には `tool_report` がありません。
欄と値の意味は、[logging.md](../reference/logging.md) の「`votes[].tool_report` の形」を参照してください。
票ごとに実行した呼び出しの数を見るには、`jq '.votes[] | {model, executed: .tool_report.executed}' review.json`
のように読みます。

`votes[].verdict` は `approve`・`reject`・`abstain`・`model_error`・`no_verdict`・`timed_out` のいずれかです。
`--output json` を読んで投じられた票を数える場合は、`approve` と `reject` だけを数えてください。
「`model_error` 以外を数える」のように除外する値を並べる数え方は、`no_verdict`（#340 で追加）や
`timed_out`（#405 で追加）のように値が増えたときに、票を投じていない応答を票として数えてしまいます。

---

## Configure review models / レビューに使うモデルの設定

投票（`models.review`）と統合（`models.moderator`）に使うモデルは、通常の Quorum レビューと共通の設定キーです:

```lua
quorum.config.set("models.review", { "claude-opus-5.5", "gpt-6.1-sol", "gemini-4-carbon" })
quorum.config.set("models.moderator", "claude-opus-5.5")
```

審査役と統合役の応答の言語と口調は、`response.style` で変えられます。たとえば `quorum.config.set("response.style", "日本語で、くだけた口調で答える")` と書くと、copilot-quorum は全セッションの system prompt にその書き方の指示を足し、判定行 `VERDICT: APPROVE` / `VERDICT: REJECT` は指定の形のまま書くようにも求めます。値が空のとき、copilot-quorum は何も足しません（[Configuration Reference の `response.*`](../reference/configuration.md)）。

全設定キーは [Configuration Reference](../reference/configuration.md) を参照してください。

---

## 道具ありで審査する / Review with read tools (#388)

既定（`review.tools = "none"`）では、投票するモデルは道具を持たず、プロンプトに入った差分と PR の題名だけを
読んで票を投じます。`review.tools = "read"` にするか、`review` に `--tools read` を渡すと、投票するモデルは、定義に審査の票に渡してよい印が
付いた道具（既定では copilot-quorum 自前の読み取りの道具 `read_file`・`glob_search`・`grep_search` の 3 つ。#402）で
リポジトリの木（下の「道具が読む木」）を読んでから票を投じます。
変更された関数の呼び出し元や、差分が頼る定義、既存のテストを、差分の外まで確かめられます。統合役
（`models.moderator`）は道具を持ちません。ファイルを書く道具とコマンドを実行する道具は、どちらの値でも渡しません。

```lua
-- ~/.config/copilot-quorum/init.lua
quorum.config.set("review.tools", "read")
```

設定を変えずに、1 回の実行だけ道具ありにするときは、`review` に `--tools read` を渡します。逆に、設定が `"read"`
でも `--tools none` を渡すと、その実行は道具なしで審査します。`--tools` を渡さないときは、設定の値を使います。

**道具が読む木**: `review.tools` を `"read"` にしたときに道具が読む木は、審査の入力で決まります。`review --pr` の
審査では、copilot-quorum が PR の先頭のコミットの木を一時のディレクトリに取り出し、道具はその木を読みます（#400）。
`--diff` と stdin の審査では、道具は `-w` で渡した作業ディレクトリの木をそのまま読みます（`-w` を省くと、プロセスの
カレントディレクトリの木を読みます）。`-w` はサブコマンドの名前の前に置きます。`gh` は `-w` でなくプロセスの
カレントディレクトリで走るので、`review --pr` はリポジトリの中で呼びます。

**`--diff` と stdin の審査では、審査のあいだ `-w` を動かさない**: `--diff` と stdin の道具ありの審査と、
Remote Control API の `interaction.spawn` が起こす道具ありの審査では、道具は呼ばれるたびに `-w` の木を
ディスクから読みます。審査のあいだに別のプロセスが `-w` の checkout を切り替えたりファイルを書き換えたりすると、
モデルは差分と違う木を読みます。呼び出し側は、審査が終わるまで `-w` を動かさないでください。

**PR の先頭のコミットの木の取り出し**: `review --pr` を道具ありで流すと、copilot-quorum はモデルを呼ぶ前に、
PR の先頭のコミット（`gh pr view <N> --json headRefOid`）を読み、そのコミットが `-w` のリポジトリに在ることを
確かめてから、コミットの木を一時のディレクトリに取り出します。続けて差分を取り、PR の先頭のコミットをもう 1 回
読んで、最初の値と比べます。投票するモデルの道具は、取り出した木を読みます。審査のあいだに `-w` の checkout が
切り替わっても、道具が読む中身は変わりません。審査が終わったら、copilot-quorum は一時のディレクトリを消します。
一時のディレクトリの場所と片付けは、[CLI Reference](../reference/cli.md) の「道具ありの `--pr` の審査の一時の
ディレクトリ」を参照してください。

copilot-quorum は、`-w` の HEAD と、`-w` がリポジトリのどのディレクトリかを問いません。`-w` は、PR の先頭の
コミットを持つリポジトリの中のディレクトリなら、作業ツリーのルートでも、サブディレクトリでも、作業ツリーを
持たない `.git` のディレクトリや bare リポジトリでもかまいません。取り出した木の根はリポジトリのルートなので、
道具は差分のパスをそのまま読めます。取り出しは、`-w` のリポジトリの作業ツリー・index・HEAD・参照・設定を
変えません。

次のときは、`review` はモデルを呼ばずに、理由を stderr に出して終了コード `2` で終わります。copilot-quorum が
黙って `-w` を読む審査や、道具なしの審査に切り替えることはありません。どのときも、`--tools none` を渡せば、
道具なしで審査できます。

- PR の先頭のコミットを読めないとき（`gh` の失敗）
- PR の先頭のコミットが `-w` のリポジトリに無いとき。エラーの文に、コミットを取り込むコマンド
  `git fetch origin pull/<N>/head` が出ます。copilot-quorum は、自分では fetch しません
- `-w` が git のリポジトリの中に無いとき
- 木を取り出せなかったとき（ディスクの不足や、blob を持たない部分クローンで blob が無いときなど。下の
  「部分クローンの制限」を参照してください）
- 差分を取るあいだに PR の先頭が動いたとき（もう 1 回を読めなかったときを含みます）。エラーの文には、差分の前と
  後の先頭のコミットが出ます。このときは、新しい先頭のコミットを取り込んでから、審査を流し直します

copilot-quorum が呼ぶ `git` からは、`GIT_DIR` などのリポジトリの場所を決める環境変数を外すので、git の hook の
中から `review` を呼んでも、copilot-quorum は `-w` のリポジトリを読みます。

```bash
# リポジトリの中で: PR #123 の先頭のコミットを取り込み、道具ありで審査する
git fetch origin pull/123/head
copilot-quorum review --pr 123 --tools read --output json
```

PR の先頭のコミットがリポジトリに在れば、作業ツリーを PR の先頭に合わせる必要はありません。審査のための作業
ツリーを `git worktree add` で作る必要もありません。`git fetch origin pull/<N>/head` は、コミットを取り込むだけで、
作業ツリーと HEAD を変えません。

**取り出す木の中身**: 取り出した木は、PR の先頭のコミットが追跡するファイルを全部含みます。中身の決まりは次の
とおりです。

- ファイルの中身は、コミットの blob のバイト列のままです。copilot-quorum は、行末の変換（`core.autocrlf` や
  `.gitattributes` の `eol`）と `.gitattributes` のフィルタを掛けず、フィルタのプログラムも起動しません。
  `export-ignore` の付いたパスも含みます。copilot-quorum は、`-w` のリポジトリの replace refs（`git replace`
  が作る `refs/replace/*`）を当てず、コミットそのものの木と blob を読みます
- Git LFS のファイルは、LFS の中身でなく、ポインタのファイルのまま取り出されます
- サブモジュールの中身は取り出しません。サブモジュールの場所は、空のディレクトリになります
- 実行の権限（モードが 100755 のファイル）は残ります
- シンボリックリンクは、リンクとして作られます。リンクが木の外を指していても、道具はリンクの先を読みません
- 取り出した木に `.git` は無く、`-w` の未コミットの変更と未追跡のファイルも入りません。そのため、`-w` で
  コミットする前の新しいファイルと `.gitignore` の編集は、道具に見えません

**部分クローンの制限**: copilot-quorum は、コミットを探すときと木を取り出すときに、git に環境変数
`GIT_NO_LAZY_FETCH=1` を渡します。そのため git は、リポジトリに無いオブジェクトを、リモートから取りに
行きません。blob を持たない部分クローン（`git clone --filter=blob:none`）では、
`git fetch origin pull/<N>/head` は PR の先頭のコミットと木を取り込みますが、blob を取り込みません。このとき
取り出しは失敗し、`review` は終了コード `2` で終わります。エラーの文には、`git cat-file --batch` の答えの
`missing` が出ます。直すには、PR の先頭のコミットを 1 回 checkout します（例:
`git worktree add --detach <場所> <コミット>`）。git が、その木の blob を取り込みます。Git 2.45 より前の git
は、`GIT_NO_LAZY_FETCH` を読みません。その git の部分クローンでは、git が足りないオブジェクトをリモートから
取りに行くことがあります。取り込むオブジェクトは ID で決まるので、取り出す中身は変わりません。

**時間と道具のターンの上限**: 道具ありの票は、道具なしの票より時間がかかります。Copilot CLI 1.0.122 で
PR #384（差分 36KB）を審査させた確かめでは、1 人の票に、`claude-sonnet-5.5` で約 12 秒、`gpt-6.1-sol` で
19〜22 秒、`gemini-4-carbon` で 137〜242 秒かかりました。道具のターンの上限は、既定で 10 です。設定キー
`review.max_tool_turns` か、`review` の引数 `--max-tool-turns <N>`（1 以上の整数）で変えられます。
票を待つ時間の上限（既定 300 秒、#405）は、道具のターンごとでなく、道具の実行を含む票の全体に掛かります。
上限を超えた道具ありの票は `timed_out` の票になり、その票の `tool_report` は、票が止まるまでに返った道具の呼び出しを
`ending: "timed_out"` で残します。組み込みの読み取りの道具は同期的に走り、票は道具が返った後の最初の待ちで止まるので、
上限の時刻に実行中だった呼び出しも、道具が返れば載ります。上限に達したモデルには、copilot-quorum がこれ以上道具を呼ばずに判定行を書くよう求めます。この確かめでは、
`gemini-4-carbon` の票は毎回上限に達しました。Copilot では、モデルが並列に出した呼び出しも 1 件ずつ 1 ターンに
数えます。上限の数え方と確かめの詳細は、[Native Tool Use](../reference/native-tool-use.md) の
「headless `review` の道具ありの票」を参照してください。

`--output json` の JSON には、道具を渡したかどうかを表す欄 `review_tools`（`"none"` か `"read"`）と、実際に渡した
道具の名前の配列 `review_tool_names`（#402）が入ります。
道具ありの審査では、票ごとの道具の呼び出しの記録 `votes[].tool_report` も入ります（#396。形は上の
「`--output json`」の例と [logging.md](../reference/logging.md) を参照）。これらのほかの欄の形は、
`review.tools` の値で変わりません。

---

## 観測方法 / Observability

`review` はヘッドレス App のラッパーとして動くため、他の interaction form と同じ配管が使えます:

- 実行結果は会話ログ（JSONL）に `quorum_result`（`topic: "pr_review"`）として記録されます（`--log-dir` / `--no-log-file` で制御）
- Lua の `quorum.on("QuorumResult", fn)` でも観測できます
- 内部的には `InteractionForm::Review` の spawn なので、将来 Remote Control API の `interaction.spawn {"form": "review", "query": "<diff>"}` からも同じ経路で呼び出せます（PR メタデータ・focus 込みのヘッドレス起動は `review` サブコマンドが提供）

herdr の pane の中で `review` を実行しても、copilot-quorum は pane の状態（working / idle）を herdr に申告しません。`supervisor.reporter` の値に関係なく、`pane.report_agent` も終了時の `pane.release_agent` も送らないので、`review` を呼んだ agent の pane の状態はそのまま残ります（#354）。

---

## Related / 関連

- [CLI Reference](../reference/cli.md) - `review` サブコマンドの全オプション
- [Logging Reference](../reference/logging.md) - `quorum_result` イベントと JSONL 会話ログ
- [How to Run a Quorum Discussion](./run-a-quorum-discussion.md) - 対話的な Quorum Discussion（`/council`, `:discuss`）
- [TUI Remote Control API](../reference/tui-remote-control.md) - `--headless --listen` と `interaction.spawn`
