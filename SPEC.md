# aish 仕様書

CLI SSH + AI (Claude Code) ツール。クライアント側の Claude Code から、ローカルシェルまたは SSH 接続先サーバを調査・操作する対話型 UI。

---

## 0. 用語

- **パススルーモード**: 通常のシェル操作状態。キー入力を PTY にそのまま転送。
- **aishプロンプト**（ミニバッファ）: `Ctrl+/` で開く `[aish]` 入力欄。最下行に表示し AI への質問を入力。ESC / Ctrl+C / Ctrl+/ でキャンセル。
- **ステータスバー**: 最下行の `aish v{version} | Ctrl+/ for AI` 行。
- **スピナー**: AI 応答待ちアニメーション（`⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏` + `Thinking...`）。
- **確認プロンプト**: AI 提案コマンドの実行可否を問う `Exec? {cmd} [y/n/A/q/e]`（最後／単一は `[y/n/e]`）。Enter=残あり All／最後 Yes、Space=このコマンド 1 件。
- **ReadLineモード**: 確認プロンプト応答など、ライン編集付き入力状態。

---

## 1. アーキテクチャ（ファイル構成）

| ファイル | 役割 |
|---|---|
| `main.rs` | メインループ（PTY 読み取り / ユーザ入力 / イベントの 3 スレッド）。slash command 処理 |
| `conversation.rs` | AI 対話 1 セッションの制御フロー (`AiConversation::run`)。打ちかけ消去 → send → (選択式の質問 → 回答送信) → Y/n/a 確認 → 実行 → 完了 passive 検出 → follow-up → 終了 refresh |
| `ui.rs` | ターミナル制御。raw モード（セッション全体で維持）、ライン編集、パススルー、ANSI 色、ミニバッファ |
| `input.rs` | 低レベル端末入力の framing（唯一の場所）。`ByteSource` → `next_event` → `Tok` |
| `input_gate.rs` | パススルー入力スレッド再開の 3 状態管理 (`InputGate` + `rearm_on_drop` RAII guard) |
| `ai/` | AI backend 層。`AiBackend` trait + claude/codex/gemini/qwen/cursor/copilot/cloudflare/nvidia/antigravity/grok/generic 実装、factory、共通 prompt/spawn (`common.rs`) |
| `config.rs` | TOML 設定ロード |
| `pty_handler.rs` | portable-pty による SSH / ローカルシェル起動。実端末サイズ + SIGWINCH 追従。`kill_line` / `refresh_prompt` / `send_approved_command` |
| `pty_drain.rs` | PTY 出力吸い出しの一元化 (`drain_pty` + `DrainOpts`) |
| `prompt_sniffer.rs` | シェルプロンプト復帰の passive 検出（終端文字学習つき） |
| `vetted_command.rs` | AI 提案コマンドの制御文字検証 newtype (`VettedCommand`) |
| `update.rs` | セルフアップデート (`--update`) |
| `history.rs` | minibuffer プロンプト履歴の永続化（`~/.aish/history`。エンコード純関数 + `init`/`append`。§ 15.16） |
| `ring_buffer.rs` | 1MB リングバッファ。ANSI 除去、backend 別差分送信、AI 注釈記録 (`record_ai_exchange`) |
| `mode.rs` | `Local` / `Remote` の 2 モード定義 |

---

## 2. 動作モード

| モード | 起動条件 | 挙動 |
|---|---|---|
| **Local** | SSH 引数なし (`aish`) | `$SHELL`（未定義なら `/bin/bash`）を PTY 起動 |
| **Remote** | SSH 引数あり (`aish user@host`) | `ssh` を PTY 起動。引数はそのまま ssh へ |

終了は `exit` または PTY プロセス終了。

---

## 3. コマンドラインオプション

| オプション | 意味 |
|---|---|
| `--version` / `-V` | バージョン表示して終了 |
| `--update` | 自己更新（§12）。`--stable`（既定）/ `--prerelease` の 2 チャネル |
| `--help` | ヘルプ表示して終了 |
| `--config <path>` | 設定ファイルパス（既定 `~/.aish/config.toml`） |
| `--ai <name>` | backend 選択。built-in または `[[ai.providers]]` の `name`。`[ai].backend` を上書き。built-in 名は予約語 |
| `--model <name>` | モデル名。`[ai].model` と `extra_args` の `-m` より優先 |
| `--effort <level>` | reasoning effort。claude → `--effort`、codex → `-c model_reasoning_effort=`、copilot → `--effort`、antigravity → `--effort`、grok → `--reasoning-effort`。gemini/qwen/cursor は CLI 非対応で無視 |
| `--list-providers` | native + 組み込み + config の全 backend を出所タグ付き一覧表示 |
| それ以外 | SSH 引数として `ssh` に渡す |

---

## 4. UI 要素

### 4.1 ステータスバー
- 最下行に常時表示の 1 行。DECSTBM (`\x1b[1;{rows-1}r`) でスクロール領域を最下行除外に制限し `\x1b[{rows};1H` に描画。
- PTY 出力 50ms 静音で再描画 (`resize_status_bar`)。`\x1b7`/`\x1b8` でシェル側カーソル保全。SIGWINCH でも再設定。終了時 `\x1b[r` + `\x1b[2K`。

### 4.2 aishプロンプト（ミニバッファ）
- `Ctrl+/` (0x1F) で開く最下行入力欄。`[aish] ` ラベル + 入力テキスト。表示中は `MINIBUFFER_ACTIVE` で PTY 描画抑制（リング記録は継続）。
- 確定時: `[aish] {text}` を各論理行の先頭ラベル付きでエコー → 履歴追加（直前と同一なら追加せず）→ `InputEvent::AiPrompt(text)`。
- **空 Enter（空白のみ含む）は `continue` とみなして AI に問い合わせる**（2026-11 ユーザ要望）。`[aish]continue` をエコーし `InputEvent::AiPrompt("continue")` を送る。**空入力なので ↑↓ プロンプト履歴には追加しない**（通常確定との差分はこの 1 点）。送信文字列は英語固定 `continue`。
- キャンセル経路: 単独 ESC / Ctrl+C / Ctrl+/ / 入力が `exit` のまま Enter。
- 開く直前にシェル側コマンド入力中（`at_line_start == false`）なら、キャンセル/確定時に `0x03` を PTY に送り部分入力を破棄。

### 4.3 マルチライン入力
- 入力長に応じ縦拡張（最大 `term_rows / 2` 行）。`compute_visual_layout` が論理行・折り返しを計算（第1論理行はラベル幅 `label_width` 差し引き、継続行はインデント/ラベル付き）。
- 伸長時の行確保は全画面 LF スクロール、縮小時は `\x1b[2K` クリア、確保済み行数は高水位 `reserved_rows` で追跡（理由・不変条件は §15.4）。
- 総可視行数が `max_rows` 超過時はカーソル行が見えるまでスクロール (`scroll_top`)。

### 4.4 起動時の表示確保
- `setup_status_bar` は DECSTBM 設定前に `\n` を 1 回出しステータスバー 1 行分を確保。
- ターミナルタイトル `\x1b]2;[aish] {ssh_args}\x07`（Local は `[aish]` のみ）。終了時に空タイトルで復元。
- 通常動作中は PTY 出力に aish 独自の文字列を一切挿入しない。

### 4.5 スピナー
- ステータスバー行に 80ms 周期で `{thinking_color}{frame} {thinking_message}\x1b[0m`。`\x1b7`/`\x1b8` でシェル入力欄保全。`stop()` / Drop でステータスバー再描画。

### 4.6 確認プロンプト
- AI 提案 `commands` を番号付き全件表示（プラン提示、各コマンドを危険度色）後、各コマンドごとに `Exec? {cmd} [...]` を表示（`build_confirm_prompt`。**コマンド本文のみ危険度色** = `ui::risk_color`、危険度は AI 由来の `risk` = Green/Yellow/Orange/Red、§6.3。`Exec?` ラベルとブラケットは confirm_color）。1 キー即確定（`read_confirm_key`）。最後／単一は `[y/n/e]`。キーの意味は §15.2。`e` = そのコマンドを編集してから再確認（§15.15。編集後も元の色を維持）。

---

## 5. キー入力

### 5.1 パススルーモード
| キー | 動作 |
|---|---|
| `Ctrl+/` (0x1F) | aishプロンプトを開く |
| それ以外 | PTY へ直送（Enter, Ctrl+C, Tab, 矢印, ESC シーケンス等すべて） |
| フォーカスイベント `\x1b[I` / `\x1b[O` | 破棄（PTY へ送らない） |
| UTF-8 マルチバイト | 全バイト読み取り PTY へ |

`passthrough_read_raw` は `Ctrl+/` 受信か PTY EOF までループ継続。

### 5.2 aishプロンプト（ミニバッファ）
| キー | 動作 |
|---|---|
| `Enter` (`\r`/`\n`) | 確定。`exit` のみならキャンセル扱い |
| `Alt+Enter` (`\x1b\r`/`\x1b\n`) / `Shift+Enter` (CSI u `\x1b[13;Nu`) | 改行挿入（Shift+Enter は端末依存で届かないことあり） |
| `ESC` 単独 / `Ctrl+C` / `Ctrl+/` | キャンセル |
| `Ctrl+D` | 空ならキャンセル、否ならカーソル位置文字削除 |
| `BS`/`DEL` | カーソル左の文字削除 |
| `Ctrl+A`/`Home` / `Ctrl+E`/`End` | 行頭 / 行末 |
| `Ctrl+B`/`←` / `Ctrl+F`/`→` | 1 文字左 / 右 |
| `Ctrl+U` / `Ctrl+K` | カーソルより左 / 右を削除 |
| `Ctrl+W` | 直前の単語（空白区切り）削除 |
| `↑`/`↓` | 履歴ナビゲーション（新規入力は退避）。履歴は `~/.aish/history` に永続化され再起動後も残る（§ 15.16） |
| `Delete` (`\x1b[3~`) | カーソル位置文字削除 |

### 5.3 ReadLineモード（確認プロンプト応答）
- 確認プロンプト（1 キー即確定）のキーは § 15.2。`Ctrl+/` は残りコマンドを中止して aishプロンプトを開く。
- 矢印↑↓は履歴、編集キーは aishプロンプトと同等。`exit` で終了、他は `UserInput::ShellCommand` として PTY へ。

### 5.4 Slash command（aishプロンプト内）

先頭 `/` の入力は AI に送らずローカル処理し、結果を dim grey 表示。aish 側実装で AI CLI 自身の対話モード `/<cmd>` とは独立（CLI は非対話モード起動）。

| コマンド | 動作 |
|---|---|
| `/help` | 一覧表示 |
| `/effort [LEVEL]` | reasoning effort を runtime 変更（次回 send 以降）。引数なし=候補ピッカー（§15.12）、`-`/`clear`=クリア、その他=検証せず set。gemini/qwen/cursor は保存のみ（antigravity/grok は native 適用） |
| `/model [NAME]` | モデルを runtime 変更（session/history 維持）。引数の扱いは `/effort` と同じ |
| `/clear` | 会話履歴/セッションをクリア。claude/codex/cursor/copilot/generic(native resume) は session_id を None、gemini/qwen/cloudflare/nvidia/antigravity/grok/generic(非 native) は内部 history を空に |
| `/ai [NAME]` | backend 切替。`create_backend` で新規構築し現セッション破棄。引数なし=候補ピッカー（§15.12。native 全種 + generic、現 backend を初期選択、取消は変更なし） |
| `/<unknown>` | 未知なら入力をそのまま AI へ（`/root/test.txt` 等も AI に届く） |

### 5.5 シグナル
- `SIGWINCH` → `sigwinch_handler` が `SIGWINCH_RECEIVED` をセットしメインループで非同期消費。
- SIGINT は OS 既定（raw モードで ISIG 無効のためキーボード Ctrl+C は SIGINT を発行しない）。

---

## 6. AI 連携

trait `AiBackend` で対応:
- **native backend**: Claude Code / OpenAI Codex CLI / Google Gemini CLI / Alibaba Qwen Code / Cursor Agent CLI / GitHub Copilot CLI / Cloudflare Workers AI / NVIDIA NIM / Google Antigravity CLI（`agy`）/ xAI Grok CLI（`grok`）（`src/ai/<name>.rs` に bespoke 実装）。
- **Generic CLI backend**: 任意 CLI を `src/ai/generic.rs` の単一 driver で解釈。recipe の出所は (a) 組み込みデフォルト recipe（`config::builtin_providers()` 同梱、zero-config で `--ai <name>` 可）、(b) ユーザの `[[ai.providers]]`。`name` は native 予約語と衝突不可。

各 backend は JSON で `{message, commands[]}` 相当を返し、aish は提案ベースで動作。透明性・サーバ無書き込みの原則は trait 実装側の責任。選択優先順位: `--ai` > `[ai].backend` > `claude`（既定）。

**組み込みデフォルト recipe**: aish が著者として安全フラグ込みで同梱（同梱基準は §15.10）。ユーザの `[[ai.providers]]` は同名エントリにフィールド単位マージ。マージ・検証は `AiConfig::resolve_providers`（`Config::load` 内）→ `resolved_providers` → `init_generics`。現同梱: `kimi`（§11.4）。

### 6.0 バックエンド能力差

| 機能 | Claude | Codex | Gemini | Qwen | Cursor | Copilot |
|---|---|---|---|---|---|---|
| 実行ファイル | `claude` | `codex` | `gemini` | `qwen` | `cursor-agent` | `copilot` |
| 非対話モード | `claude -p` | `codex exec -` | `gemini` (stdin) | `qwen` (stdin) | `cursor-agent -p --trust` (stdin) | `copilot` (stdin、`-p` 不可) |
| JSON 出力強制 | `--json-schema` | なし | なし | なし | `--output-format json`（外側ラッパのみ） | `--output-format json`（**JSONL**） |
| 危険ツール無効化 | `--disallowedTools` | `-s read-only` + `--disable` 12 種 | system prompt のみ | system prompt のみ | `--mode plan` + `--sandbox` + system prompt | 四段 deny（§15.10） |
| セッション再開 | `--resume <sid>`（JSON `session_id`） | `exec resume <UUID>`（rollout ファイル名） | best-effort (`--resume latest`) | best-effort (`--continue`) | `--resume <sid>`（JSON `session_id`） | `--resume <sid>`（JSONL `result.sessionId`） |
| reasoning effort | `--effort` | `-c model_reasoning_effort=` | なし | なし | なし | `--effort`（`none/low/medium/high/xhigh/max`） |

- プロンプト渡しは全 backend stdin。cloudflare/nvidia は表外（curl 経由 REST、§15.10）。
- **Antigravity（`agy`）/ Grok（`grok`）も表外**（Gemini 行と同型の system-prompt-only backend、§15.10）。Antigravity=**stream-json 入出力**（`--input-format stream-json --output-format stream-json --disable-slash-commands`、prompt は stdin に 1 行 NDJSON、`-p`/`--print` は不使用）/ 実行ファイル `agy` / JSON 強制なし（応答は result イベントの `response` を lossy 抽出）/ resume `agy --continue`（best-effort）/ **reasoning effort `--effort low|medium|high|xhigh|max` は native 対応**（2026-12、agy v1.5.24 実測）。Grok=`grok --prompt-file /dev/stdin`（Unix、stdin）/ `grok -p <prompt>`（Windows）/ 実行ファイル `grok` / **JSON 強制 `--json-schema`（claude と同じ `AI_RESPONSE_SCHEMA` を共有。封筒 `text` を構造化パース、失敗時 lossy fallback）** / 危険ツール無効化は system prompt のみ / resume なし（内部 history）/ **effort `--reasoning-effort low|medium|high|xhigh` は native 対応** / model は `-m`（一覧は `grok models` 動的取得）。両者とも headless で read-only/plan の permission-layer 強制を持たないため `--dangerously-skip-permissions` / `--always-approve` は絶対に付けない（§15.10）。
- JSON Schema 強制が無い backend は system prompt で `{"message":..., "commands":[...]}` 単独出力を指示し `extract_json` で抽出。失敗時は出力全体を `message` / `commands: []` でフォールバック。

**セッション履歴の持ち方**:
- Claude/Cursor/Copilot: 初回 send で `session_id` 捕獲、以降 `--resume <sid>`。Cursor/Copilot は `--append-system-prompt` 相当が無いので system prompt を初回プロンプト先頭に焼き込む（resume 後は再送しない）。Copilot は JSONL 行走査で最後の `assistant.message` の `data.content` を応答、`result` 行の `sessionId` を捕獲。
- Codex: 初回後 `~/.codex/sessions/.../rollout-...-<UUID>.jsonl` から UUID 捕獲し `codex exec resume <UUID>`（`--ephemeral` は付けない）。
- Gemini/Qwen/Cloudflare/Nvidia/Antigravity/Grok: 非対話の session resume が不安定/無いため、backend 内部で直近 8 ターン (user, ai) を保持し毎回プロンプトに再送（ring buffer 差分と合わせ multi-step の文脈を保つ）。

**安全性の差**（最大安全は `--ai claude` か `--ai copilot`）:
- **Claude**: `--disallowedTools "Bash,Edit,Write,Read"` でフラグレベル拒否。最も強力。
- **Codex**: `codex exec` はエージェントなので、確認 UI を迂回しないようツール系 feature 12 種を `--disable`（shell_tool / unified_exec / browser_use / computer_use / multi_agent / image_generation / tool_search / tool_suggest / plugins / apps / skill_mcp_dependency_install / tool_call_mcp_elicitation）+ `-s read-only`。純粋 LLM に退化。
- **Copilot**: claude 同等（四段 deny、§15.10）。
- **Cursor**: 個別ツール無効化フラグ無し。`--mode plan`（read-only、aish の提案セマンティクスと一致）既定 + `[ai.cursor].sandbox` + system prompt。`--trust` は headless 必須で常時付与。
- **Gemini/Qwen/Antigravity/Grok**: フラグ制約なし、system prompt の「ツール禁止」指示のみ（Antigravity/Grok の read-only 非強制の判断経緯は §15.10）。

### 6.1 起動
- 選択 backend のバイナリを `--version` で確認し、失敗なら「Please install ...」表示して終了（Claude のみインストールコマンドも表示）。実行ファイル名は `BackendKind::binary()`（cursor=`cursor-agent`、cloudflare=`curl`、他は `as_str()` と同じ）。

### 6.2 リクエスト引数（claude 例）
- 初回: `claude -p --append-system-prompt "{system_prompt} + 提案ルール" --output-format json --disallowedTools "..." --json-schema <SCHEMA> "<prompt>"`。
- 2 回目以降: `--append-system-prompt` を外し `--resume <session_id>` を付ける。`--disallowedTools` / `--json-schema` は毎回明示。
- 提案ルール要点: 「直接実行せず提案」「1 レスポンス 1 コマンド推奨」「`&&`/`||` は 1 コマンド維持」「独立コマンドは `commands` 配列に分割」。

### 6.3 JSON Schema
```json
{ "type": "object",
  "properties": {
    "message": {"type":"string"},
    "commands": {"type":"array","items":{"type":"object",
      "properties": {"command":{"type":"string"},
        "risk":{"type":"string","enum":["Green","Yellow","Orange","Red"]}},
      "required":["command","risk"]}},
    "command_result_followup": {"type":"boolean"},
    "question": {"type":"object",
      "properties": {"text":{"type":"string"},
        "options":{"type":"array","items":{"type":"string"}},
        "multiple":{"type":"boolean"}},
      "required":["text","options","multiple"]} },
  "required": ["message", "commands", "command_result_followup"] }
```
- **`question`（任意）= ユーザへの選択式の質問**（2026-12〜、§ 15.18）。`multiple=false` は 1 つ選択、`true` は複数選択。付いている応答の `commands` は無視する。
- **各コマンドは `command`(本体) + `risk`(危険度) のオブジェクト**（2026-09〜）。**コマンドごとの説明文 (`explanation`) は付けない**（当初 explanation も持たせたが確認画面が煩雑になるためユーザ指示で撤去。schema/prompt/型/表示すべてから削除）。risk 4 分類は **Green**=サーバ影響なし ReadOnly（軽負荷ログ表示・ファイル検索）/ **Yellow**=再起動等の一時的サービス停止の可能性・大量ログ/ファイル検索等の高負荷 / **Orange**=サーバ設定変更（設定ファイル書き換え・config 変更）/ **Red**=不可逆（ファイル削除・DB レコード削除・設定削除）。判定基準は `AI_RESPONSE_SCHEMA` の risk description と `build_system_prompt` の応答ルールに**同一文言**（片方だけ直さない = §15.10。`schema_and_prompt_share_risk_taxonomy` で drift 検知）。
- **後方互換**: `ProposedCommand` の custom `Deserialize` が**裸文字列も受理**（旧 `"commands":["ls"]`）→ `{command:"ls", risk:Yellow}`。object の**未知キー (旧 `explanation` 等) は無視**。**risk 欠落 / 不明値 / null / 裸文字列は `Risk::Yellow` 既定（安全側）**。claude/grok 以外の全 backend は `parse_ai_response_lossy` 経由なのでこの寛容 deserialize が唯一の互換点。

### 6.4 プロンプト組み立て
- ` ```terminal\n{リングバッファのマーク以降（ANSI 除去済み）}\n``` ` + ユーザ入力。リングバッファが空なら `terminal` フェンスなし。

### 6.5 コマンド実行ループ
1. `message` を `ai_color` で表示。`question` があれば選択肢ピッカーで尋ね、回答を AI に送って 1 へ戻る（`commands` は無視。取消なら対話終了。§ 15.18）。`commands` 空なら対話終了。
2. `commands` を番号付き全件表示。複数返っても 1 件ずつ確認。
3. **各コマンドを 1 つずつ** `Exec? {cmd} [y/n/A/q/e]` で確認（キーの意味は §15.2）し、承認分を**そのまま** `<cmd>\n` で PTY に送信（変形・ラップしない＝透明性が信頼の根幹）。
4. **完了待ちループ**（約 20ms 周期）: PTY ドレイン（表示 + ring 追記 + `PromptSniffer.feed()`）/ stdin→PTY 転送（ノンブロッキング。パスワード入力・Ctrl+C 中断可）/ SIGWINCH / 完了判定（`matches_prompt()` 真 + 200ms 静音）。
5. 1 つも実行されず、または Ctrl+C/Ctrl+D 中止なら AI に問わず終了。確認中の Ctrl+/ も同じく中止し、終了後に aishプロンプトを開く（§15.2）。
6. 1 つ以上実行し Ctrl+C/Ctrl+D 以外で抜けたら、各コマンド実行サマリ + 出力本体（`terminal` フェンス）を AI へ送信（`q` 中止時は「残りを中止した」旨に切替）。1 へ戻る。
7. ループ終了後 PTY に `\n` を送りシェルプロンプト再描画。

`PromptSniffer` は ANSI 除去後末尾 256 バイトを保持し、最終行が `[終端文字][空白]+` で終わるか構造判定。既定終端文字 `$ # > % ➜ ❯ »`（`:` は ssh password prompt 誤検出で除外）。検出時 `record_match()` が終端文字を学習し、多段 SSH や `sudo bash` の PS1 変化にも追従。

**サーバ側に何の書き込み・注入もしない**（`PROMPT_COMMAND` 改変・history 抑制・shell 統合の自動セットアップ等は一切しない）。完了判定は passive 観察のみ。代償として exit code は取れず、AI は出力から成否を推測。

#### 既知の制約
- 終端が既定セット外のカスタムテーマ（oh-my-zsh robbyrussell 等）は初回検出で見逃す（`record_match` で学習可）。
- `tail -f` 等の連続出力は完了判定されない。ユーザ Ctrl+C で抜ける運用。
- 出力途中の偽プロンプト風文字列は 200ms 静音条件で大半救済。

### 6.6 キャンセル（AI プロセス実行中）
- stdin をノンブロッキング poll し `0x03` 検知で `child.kill()`。`"Cancelled"` 扱いで `^C` 表示し対話終了（aish は継続）。

### 6.7 セッション再開コマンド表示
- 終了時 `AiBackend::resume_command()` が `Some(cmd)` なら stderr に `Resume this <kind> session with:\n  <cmd>`。
- claude `claude --resume <UUID>` / codex `codex resume <UUID>` / gemini `gemini --resume latest` / qwen `qwen --continue` / cursor `cursor-agent --resume <UUID>` / copilot `copilot --resume <UUID>` / antigravity `agy --continue`（best-effort） / generic `<binary> <resume_flag> <sid>`。grok は resume コマンドを出さない（None）。
- gemini/qwen/antigravity は非対話 session 永続化が CLI 仕様で保証されず読み戻せないことがある。cursor/copilot は実機確認済み。

### 6.8 JSON 抽出
- `extract_json` が最外の `{...}` をバランス解析で抽出（前後テキスト混入対応）。
- `structured_output` があればそれ、無ければ `result` を採用。`result` が文字列なら JSON パース試行、失敗で `message: <そのまま>, commands: []`。

### 6.9 ログ
- `[log] enabled = true` 時、コマンドライン / レスポンス本文 / `[stderr] ...` を `path` に追記。各エントリは `=== YYYY-MM-DD HH:MM:SS ===` ヘッダ（ローカル TZ）。

---

## 7. リングバッファ

- 固定 1MB。書き込み位置 / 未送信位置（`sent_pos`）を保持。
- `append`: `strip_ansi_escapes::strip` で ANSI 除去後に格納。`get_unsent`: `sent_pos` 以降を `from_utf8_lossy` で返す。`mark_sent`: AI 応答取得成功時に呼ぶ。
- 満杯で未送信長が capacity 超なら `sent_pos = 0`（最新 1MB を送る）。

---

## 8. スレッド構成

- **PTY 読み取りスレッド**: `pty_reader.read(buf[4096])` ループ → `pty_tx`。EOF/エラーで `alive_tx.send(())`。
- **入力スレッド**: `prompt_rx` から `Passthrough` / `ReadLine` / `OpenMinibuffer`（確認プロンプトの Ctrl+/ 後に minibuffer を直接開く、§ 15.2）を受け、`PassthroughEnded` / `Line` で通知。
- **メインループ**（約 1ms ポーリング）: ① SIGWINCH ② PTY ドレイン（minibuffer 中は描画抑制）③ 50ms 静音でステータスバー再描画 ④ 入力 idle + 同条件（または再 arm から 500ms 経過、§15.17）でリクエスト送信 ⑤ PTY 終了検知 ⑥ 入力イベント処理。

---

## 9. 入力イベント管理

| フラグ / 状態 | 役割 |
|---|---|
| `pending_input` | 入力リクエストを次の安定点で送るべきか |
| `input_idle` | 入力スレッドが `recv()` 待機中か（キュー重複防止） |
| `MINIBUFFER_ACTIVE` | ミニバッファ表示中（画面描画抑制） |
| `SIGWINCH_RECEIVED` | 端末リサイズ要求 |
| `TERM_ROWS` | 端末高さキャッシュ |

- AI 対話終了でパススルーへ戻る直前、確認プロンプト ReadLine で `input_idle` が false のままなので、メインループ側で明示的に `input_idle = true` へ戻す（忘れるとリクエスト再送されずハング）。
- `Ctrl+/` 受信時は `PassthroughEnded` が届き `input_idle = true` に戻る。

---

## 10. ターミナル制御

### 10.1 termios
- `save_terminal_settings` で起動時 termios 保存と同時に raw モード化（`VMIN=1, VTIME=0`）。raw はセッション全体で維持し `restore_terminal_settings` で終了時復元。詳細は §15.1。

### 10.2 ANSI エスケープ
- DECSTBM `\x1b[r`: ミニバッファ終了時の防御的フルリセットのみ（aish は scroll region を設定しない。§15.4）。
- DECSC/DECRC `\x1b7`/`\x1b8`、CUP `\x1b[{row};{col}H`、EL `\x1b[K`/`\x1b[2K`、SGR `\x1b[0m` + ユーザ色（256色・TrueColor）。

### 10.3 可視幅計算
- `visible_width(s)`: ANSI 除去後 `UnicodeWidthChar::width` を合算（全角=2、半角=1、制御=0）。ラベル幅・折り返し・BS 消去幅に使用。

---

## 11. 設定ファイル (`~/.aish/config.toml`)

TOML 形式。未指定はデフォルト。サンプルは `config.toml.example`。

### 11.1 トップレベル
| キー | 既定値 | 説明 |
|---|---|---|
| `system_prompt` | `"あなたはLinuxサーバ管理の専門家です。SSHセッションの内容を把握しています。"` | AI のシステムプロンプト |
| `language` | `"Japanese"` | 空以外なら `Respond in {language}.` を付加 |

### 11.2 `[display]`
| キー | 既定値 |
|---|---|
| `shell_prefix_label` | `[aish]`（ターミナルタイトル先頭） |
| `header_color` | `\x1b[38;5;141m`（ステータスバー / 終了メッセージ。紫 = ブランド色） |
| `prompt_label` / `prompt_color` | `[aish]` / `\x1b[38;5;141;48;2;35;28;50m`（紫 + 暗紫背景） |
| `thinking_message` / `thinking_color` | `Thinking...` / `\x1b[38;5;141m` |
| `ai_color` | `\x1b[38;5;183m`（淡紫） |
| `input_color` | `""`（ミニバッファ入力背景色） |
| `confirm_color` | `\x1b[38;5;153;48;5;239m`（淡青 + 灰背景） |

### 11.3 `[log]`
| キー | 既定値 |
|---|---|
| `enabled` | `false` |
| `path` | `~/.aish/logs/claude-code.log`（`~/` 展開） |

### 11.3b `[history]`
minibuffer（Ctrl+/）の ↑↓ プロンプト履歴の永続化（§ 15.16）。generic provider の `history_turns`（AI 内部会話履歴）とは無関係。

| キー | 既定値 | 説明 |
|---|---|---|
| `enabled` | `true` | `false` でメモリ内のみ（従来動作） |
| `path` | `~/.aish/history`（`~/` 展開） | `--config` に非連動。`[log].path` と同方針 |
| `max_entries` | `1000` | 起動時に末尾 N 件を読み込む。`0` は無制限 |

### 11.4 `[ai]`
| キー | 既定値 | 説明 |
|---|---|---|
| `backend` | `"claude"` | 使用 CLI。`--ai` で上書き可 |
| `model` | `""` | 空で CLI 既定。`--model` で上書き可 |
| `effort` | `""` | claude/codex/copilot に変換、gemini/qwen/cursor は無視。`--effort` で上書き可 |
| `system_prompt` / `language` | `""` | 空ならトップレベルにフォールバック |

各 backend の設定例（`backend` 行を切り替えるだけ。`--ai <name>` でも同値を指定可）:

```toml
[ai]
backend = "claude"     # Claude Code (既定)
backend = "codex"      # Codex
backend = "gemini"     # Gemini
backend = "antigravity" # Antigravity CLI (`agy`, Gemini CLI 後継)
backend = "qwen"       # Qwen
backend = "cursor"     # Cursor
backend = "copilot"    # GitHub Copilot
backend = "grok"       # xAI Grok (`grok`, https://x.ai/cli)
backend = "kimi"       # Kimi (同梱 recipe)
backend = "opencode"   # OpenCode (同梱 recipe)
backend = "cloudflare" # Cloudflare Workers AI (認証は環境変数: CLOUDFLARE_ACCOUNT_ID / CLOUDFLARE_API_TOKEN)
backend = "nvidia"     # NVIDIA NIM (認証は環境変数: NVIDIA_API_KEY)
```

##### `/model` `/effort` 候補リスト（全 backend 共通フィールド）

各 backend テーブル（`[ai.claude]` 等 + `[ai.cloudflare-workers-ai]` + `[[ai.providers]]`）に `#[serde(flatten)]` で `OptionLists` が埋め込まれ、ピッカー候補を決める:

| キー | 既定値 | 説明 |
|---|---|---|
| `models` | `[]` | model 候補 (static) |
| `models_command` | `""` | model 候補取得コマンド（unix `sh -c` / windows `cmd /C` でローカル実行）。stdout 1 行 = 1 候補、失敗時は候補なし |
| `efforts` / `efforts_command` | `[]` / `""` | effort 候補（同上） |

候補解決の優先順位（`common::resolve_option_list`）: **static list 非空 > 取得コマンド > backend 組み込み既定**。取得コマンドはピッカーを開く時だけ実行。

**組み込み既定**: effort は claude `low/medium/high/xhigh/max`、codex `low/medium/high/xhigh/max/ultra/persistent`（max/ultra/persistent は model 依存。`minimal` はどの現行 model も非対応になり 2026-12 に除外）、copilot `none/low/medium/high/xhigh/max`、antigravity `none/low/medium/high/xhigh/max`（`none` は 2026-12 追加）、grok `low/medium/high/xhigh`（`--reasoning-effort`、§15.10）、他は無し（effort 非適用 or recipe 由来のみ）。model は全 native backend に同梱（各 `MODEL_DEFAULTS` const。例: claude `default/opus/sonnet/haiku/fable`（エイリアス先頭）+ `claude-fable-5-2/opus-5-6/sonnet-5-6/…`（正式名スナップショット）、codex `gpt-6.3-astra/gpt-6.2-sol/…`、copilot `auto/claude-opus-5.6/…`、cursor `auto/composer-2.5/grok-4.7/…`、antigravity `gemini-helium/gemini-4-neon/carbon/hydrogen`（Argon / 3.8 Flash は 2026-11-30 提供終了で削除）、grok `grok-4.7/4.6/4.5`（ただし通常は `grok models` の動的取得を優先、§15.10））。値は best-effort で更新にはリリースが必要（§15.12）。generic は recipe 由来のみ。

#### `[ai.claude]`
| キー | 既定値 | 説明 |
|---|---|---|
| `disallowed_tools` | `"Bash,Edit,Write,Read"` | `--disallowedTools` の値（単一文字列の全置換）。`MANDATORY_DENY`(Bash/Edit/Write) は常に union され空にできない（§15.10） |
| `allow_unsafe_tools` | `false` | `true` のときのみ `disallowed_tools` を verbatim 使用（危険） |
| `extra_args` | `[]` | 追加引数（ビルトイン引数の後ろ） |

#### `[ai.codex]` / `[ai.gemini]` / `[ai.qwen]` / `[ai.antigravity]` / `[ai.grok]`
- `extra_args` (`[]`): 各 CLI への追加引数（例 `["-m", "gpt-5.5"]`）。
- `[ai.antigravity]` / `[ai.grok]` は `models` / `efforts` のピッカー候補も持つ（`OptionLists`。grok は effort も native 適用、§15.10）。

#### `[ai.cursor]`
| キー | 既定値 | 説明 |
|---|---|---|
| `extra_args` | `[]` | ビルトイン引数（`-p --output-format json --trust`、`--mode <m>`、`--sandbox <s>`、`--resume <sid>`）の後ろ |
| `mode` | `"plan"` | `--mode` 値（`"plan"`/`"ask"`/`""`）。`"plan"` = read-only の安全側既定。`""` は危険 |
| `sandbox` | `""` | `--sandbox` 値（`"enabled"`/`"disabled"`）。空なら付けない（defense-in-depth 用） |

- `--trust` は headless 必須のため常時自動付与（config 不可）。Free プランは Named models 不可で `auto` のみ → `[ai].model = "auto"` か `--model auto`。

#### `[ai.copilot]`
| キー | 既定値 | 説明 |
|---|---|---|
| `extra_args` | `[]` | ビルトイン引数の後ろ |
| `mode` | `"plan"` | `--mode` 値（`"plan"`/`"interactive"`/`"autopilot"`/`""`）。`"plan"` が安全側既定 |

- 四段 deny + `--output-format json`(JSONL) は常時自動付与・config 不可（§15.10）。
- 認証は `gh auth login` / `copilot login` / `COPILOT_GITHUB_TOKEN`/`GH_TOKEN`/`GITHUB_TOKEN` env。組織ポリシーで拒否され得る（`Access denied by policy settings`）。

#### `[ai.cloudflare-workers-ai]`
- `OptionLists`（`/model` 候補）のみ。認証・モデルは環境変数 `CLOUDFLARE_ACCOUNT_ID` / `CLOUDFLARE_API_TOKEN` / `CLOUDFLARE_MODEL`（§15.10）。

#### 組み込みデフォルト recipe（zero-config provider）

`config::builtin_providers()` がバイナリ同梱の recipe 一覧を返す（追加・更新はこの 1 関数に集約）。設定なしで `--ai <name>` / `/ai <name>` 可。同梱基準は §15.10。

| name | binary | args（安全フラグ込み） | 備考 |
|---|---|---|---|
| `kimi` | `kimi` | `--plan --quiet` | MoonshotAI/kimi-cli。`--plan`=read-only tools、`--quiet`=非対話。prompt 渡し・出力形式は実機検証が要 |

`aish --list-providers` で出所タグ（`built-in` / `built-in, overridden` / `config`）付き一覧。

#### `[[ai.providers]]`（組み込み上書き / 新規 Generic CLI backend レシピ配列）

ユーザが書く上書き / 追加エントリ（`ProviderOverride`、各フィールド `Option` で presence 判定）。`AiConfig::resolve_providers` が組み込みにマージし最終 `ProviderRecipe` 一覧（`resolved_providers`）を作る: `name` が組み込みと一致 → `Some` フィールドだけ上書き（フィールド単位マージ、`args` 等 Vec は丸ごと置換）、不一致 → 新規 generic backend（`binary` 必須）。

`GenericCliBackend` が読むレシピのキー:

| キー | 既定値 | 説明 |
|---|---|---|
| `name` | (必須) | provider 一意識別子 |
| `binary` | (必須) | 実行ファイル名（PATH 検索）または絶対パス |
| `args` | `[]` | 固定引数。aish が動的引数（resume/model/effort/prompt）を後ろに追加 |
| `prompt_delivery` | `"stdin"` | `"stdin"` / `"arg"`(positional 末尾) / `"flag"`(`prompt_flag` の値) |
| `prompt_flag` | `""` | `prompt_delivery="flag"` のとき必須 |
| `parse` | `"lossy"` | `"lossy"` / `"extract_json"` / `"jsonl"` |
| `jsonl_content_path` / `jsonl_session_path` | `""` | `parse="jsonl"` 時の `"type:dot.path"` |
| `session_id_path` | `""` | `parse="extract_json"` 時の session_id フィールド名（top-level） |
| `resume_flag` | `""` | resume 引数名。native resume は本キーと session id パス（`parse` に応じ `jsonl_session_path` / `session_id_path`）の両方非空で有効 |
| `model_flag` / `effort_flag` | `""` | 空なら渡さない（effort は保存のみ） |
| `color` | `208` | 256-color（ラベル・banner 色） |
| `system_prompt_inline` | `true` | `true`: 初回プロンプト先頭に焼き込み。`false`: 毎回 history + system + context 再構築 |
| `history_turns` | `8` | native resume 無効時の内部保持ターン数 |

起動時 `validate_recipes` で検証（配列長 ≤ 256 / `name` 一意 / native 予約語と非衝突 / `binary` 非空 / `parse`・`prompt_delivery` 妥当性 / `flag` 時 `prompt_flag` 非空）。予約語は `BackendKind::all_native()` から導出。不正なら `Invalid [[ai.providers]] in <path>: ...` で起動拒否。同名ユーザエントリは重複エラーにせず後勝ちマージ。

- **安全性**: 新規 provider は強制 deny フラグを付けない。利用者が `args` に `--mode plan` 等を明示する想定。**信頼できる CLI のみ登録**（§15.10）。
- **メモリ**: 各エントリは起動時 `Box::leak` で `&'static` 化（reload なし）。ordinal は `NATIVE_COUNT + index`（native 0..=(NATIVE_COUNT-1) の後。ring_buffer の sent_marks キー。NATIVE_COUNT は native backend 追加のたびに増える）。
- トップレベル `system_prompt` / `language` は後方互換（`[ai]` 側が空ならコピー）。

---

## 12. セルフアップデート (`--update`)

1. `detect_target()`（`target_for(os, arch)` 純関数）が `std::env::consts::{OS, ARCH}`（コンパイル時固定なので正確）からターゲット決定: linux/x86_64 → `x86_64-unknown-linux-musl`、linux/aarch64 → `aarch64-unknown-linux-musl`、macos/x86_64 → `x86_64-apple-darwin`、macos/aarch64 → `aarch64-apple-darwin`。他は `Unsupported platform`。
2. `curl` でリリース API から `tag_name` 取得（チャネルは §15.11）。現バージョン一致なら `"Already up to date."`。
3. `aish-{target}` をインストール先と同一ディレクトリの隠し一時ファイル（`.aish-update-{pid}`）へ DL（§15.11）。
4. **SHA256 検証**: 同リリースの `aish-{target}.sha256`（`<64-hex>  <filename>`）を取得し、ローカルは `sha256sum` → 失敗時（macOS）`shasum -a 256` フォールバック（`parse_sha256_hash` 共通）。不一致／`.sha256` 未公開は fail-closed でエラー終了。
5. `chmod 0755` → `current_exe()` へ `rename`（原子置換のみ、copy fallback なし、§15.11）。成功で `"Updated to v{latest}"`。

インストール先規約: **手動/self-update は `/usr/local/bin/aish`**（パッケージ管理外の FHS 正規位置、macOS SIP 回避、PATH 優先）、**deb/rpm は `/usr/bin/aish`**（`[package.metadata.deb]`、パッケージ管理下）。意図的に異なる。

`release.yml` が `.sha256` を生成・公開。build matrix は Linux musl 2 種（cross + deb/rpm）+ macOS darwin 2 種（cargo ビルド・tar.gz と生バイナリ）。macOS は `shasum -a 256` で生成（`sha256sum` 互換形式）。

---

## 13. エラー時の挙動

| 状況 | 挙動 |
|---|---|
| AI CLI 未インストール | 起動時エラー表示 + `exit 1` |
| 設定エラー（既定パス） | 警告して `Config::default()` で続行 |
| 設定エラー（`--config` 明示） | エラー終了（`exit 1`） |
| `--update` SHA256 検証失敗 / `.sha256` 取得失敗 | fail-closed でエラー終了 |
| AI CLI 実行失敗（非ゼロ終了） | `[{ai}] AI CLI failed: ...` + `Please check your login or usage limit.`、ループ継続。claude の `[claude-code:<tag>]` マーカー付きは `Claude Error: <tag>` 見出し + 種類別ヒント、claude が stdout で失敗理由を報告した場合（stderr 空）は `[claude] AI CLI failed: <理由>` のみで汎用文言なし（§ 15.10） |
| AI 出力が空 / JSON なし | `... returned empty output` / `No JSON found in ... output: ...` |
| AI キャンセル（Ctrl+C） | `^C` 表示後対話ループ終了。aish 継続 |
| PTY 終了 | 残り PTY 出力（logout 等）表示後 aish 終了 |

---

## 14. 既知の制約

- **Shift+Enter 改行**: kitty keyboard protocol (`\x1b[>1u`) は Enter/Esc/BS も別形式になり既存ハンドラと不整合、端末横断で不安定なため**非対応**。改行は `Alt+Enter`。
- **Windows**: `pty_handler` は portable-pty 対応だが UI 部は Unix 限定。`read_line_cooked` フォールバックのみ。
- **リングバッファの UTF-8 境界**: マルチバイト切断時は `from_utf8_lossy` で置換文字。
- **シェル互換性**: readline / emacs 互換の行編集を持つ対話シェル前提（bash / zsh emacs モード）。打ちかけ消去の `0x01,0x0b` は emacs 行編集依存で、**zsh vi モード (`bindkey -v`) のみ** `^A^K` がリテラルで残る劣化あり（未承認コマンド実行には至らない）。プロンプト検出は `%`/`#` を含むので zsh でも機能。
- **継続行に残った未完コマンドは消せない**（2026-12 Codex レビュー指摘、修正しない判断）: ユーザが `git status &&` のように未完の行で Enter し、シェルが継続プロンプト（bash の `> `）を出している状態で Ctrl+/ → AI 提案を承認すると、打ちかけ消去（`0x01,0x0b`）は**現在の編集行しか消せない**ため、シェルは保留中の `git status &&` と承認したコマンドを結合して実行する。継続プロンプト `> ` は完了検出の終端文字にも一致する。安全に取り消すには Ctrl+C が要るが、前景プロセスを殺し得るので aish からは送らない（§15.5）。passive な観察だけでは継続プロンプトと通常プロンプトを確実に区別できないため、**未完の行を残したまま AI に依頼しない**ことを利用上の注意とする。
- **対話プログラムのプロンプトを完了と誤認する**（2026-12 Neon レビュー指摘、原理的制約）: 完了判定は「末尾が終端文字 + 空白で 200ms 静音」の passive 検出なので、`python3` の `>>> `、`mysql> ` 等の REPL プロンプトや `Downloading 45% ` のような進捗表示で止まった出力もコマンド完了とみなす。残コマンドを一括承認（`A`）していると、次のコマンドがシェルではなく実行中のプログラムの入力へ送られる。**対話プログラムを起動する提案を含むときは一括承認せず 1 件ずつ承認する**。
- **確認待ち・AI 応答待ち中の PTY 出力はメモリに溜まる**（2026-12 Codex レビュー指摘、修正しない判断）: PTY 読み取りスレッドは無制限の channel へ送り続け、確認プロンプト表示中は main スレッドが吸い出さない。バックグラウンドジョブが大量に出力し続ける状態で確認プロンプトを長時間放置するとメモリ使用量が増える（吸い出しが再開すれば 1MB のリングバッファに収まる）。上限付き channel にすると、読み取りが止まって子が出力で詰まり、aish 側の PTY 書き込みと互いに待ち合う恐れがあるため採らない。
- **Windows で接続先が Unix シェルのときの打ちかけ消去**（2026-12 Neon/Codex レビュー指摘、実機未確認）: 打ちかけ消去キーと Enter のバイトは aish を実行している OS で決まる（Windows は ESC と `\r`）。Windows から Linux へ SSH した先の bash では ESC は行消去にならないため、打ちかけが残ったまま承認コマンドが連結される可能性がある。コード上の推定で、実機での再現は未確認。PowerShell 内から手動で `ssh` / `wsl` に入った場合は aish から接続先を判別できない。

---

## 15. 実装ノート（落とし穴）

コードから直ちに読み取れず後から間違えやすい注意。CLAUDE.md「実装上の注意」の 1 行ルールが参照する詳細（理由・過去バグ・エッジケース）の本体。

### 15.1 端末入力 framing / termios

- **raw モードはセッション全体で維持**（`save_terminal_settings`）。個別の再設定・復元はしない。
- **framing は `src/input.rs` が唯一の場所**: `ByteSource` から 1 byte ずつ読み、`next_event` が UTF-8 組み立て / ESC・CSI・SS3 解析 / poll を行い `InEvent { raw, tok }` を返す。`read_confirm_key` / `passthrough_read_raw` / `read_minibuffer_line` は `Tok` を消費する薄い層。**fd 0 直読み（`ManuallyDrop::from_raw_fd(0)`）を増やさない**（例外は `drain_stdin_nonblocking` と `query_cursor_position_dsr` のみ。passthrough 停止中に同スレッドが読むので競合しない）。
- **`raw`（元バイト列）が主・`tok` は副**: passthrough は必ず `ev.raw` を PTY へ送り、`Tok::Char` を再エンコードしない（invalid UTF-8 / Alt+非ASCII / paste / マウスシーケンスで壊れる）。focus event（`ESC[I`/`ESC[O` = `Tok::FocusIn/FocusOut`）の破棄判断は消費側（passthrough のみ破棄）。byte→Tok は golden test で固定。
- **termios は `c_lflag`(ICANON|ECHO|ISIG|IEXTEN) + `c_iflag` raw 化群(IGNBRK|BRKINT|PARMRK|ISTRIP|INLCR|IGNCR|ICRNL|IXON) を落とす**。ICRNL が残ると Enter(`\r`) が `\n` に化け、`\r` のみを確定にバインドする prompt_toolkit 系ピッカーで Enter 無反応（過去バグ: `aws configure sso` で再現）。**`c_oflag`(OPOST) は触らない**（`writeln!` が端末の NL→CRLF 変換に依存）。
- **PTY へ転送する ESC/CSI/SS3 は完全形まで読み切って一括送信**（CSI=`ESC [ … <0x40-0x7E>`、SS3=`ESC O <1 byte>`）。分割 write は受信側の ESC タイムアウト誤解釈を招く（例: vim で `ESC O`+`H` = open line above）。Home/End・F1〜F4・アプリケーションカーソル矢印が該当。
- **追加 byte 読みは全て poll(50ms=`POLL_TIMEOUT_MS`) 付き**（最初の 1 byte のみブロッキング）。blocking だと partial sequence で全入力ハング — raw mode では Ctrl+C も単なる `0x03`（過去バグ: whiptail の断片送信で再現）。timeout 時は不完全なまま PTY 転送（transparent proxy 原則）。上限 `MAX_SEQ_LEN = 64`。`Ok(1)` で厳密判定し `Ok(0)`(EOF) の未初期化 byte を push しない。
- **win32-input-mode（`ESC[Vk;Sc;Uc;Kd;Cs;Rc_`、`_`=0x5F 終端）のデコード**: Windows Terminal + PowerShell では **PSReadLine がこのモードを有効化**し、キー入力が `ReadConsoleInputW` の KEY_EVENT でなくこの CSI シーケンスのバイト列で aish に届く（2026-07 実測: Ctrl+/ = `ESC[191;53;0;1;40;1_`、Vk=191=0xBF=VK_OEM_2、Cs=0x28 に LEFT_CTRL_PRESSED=0x8）。`_` は CSI 終端範囲(0x40-0x7E)なので `decode_csi` が既に 1 つの `InEvent`(raw 保持) に framing 済み → `classify_csi` の先頭で `final_byte==b'_'` なら純関数 `classify_win32_input_mode(params)` に委譲する。**`#[cfg]` を付けない**（Unix では来ず無害、ubuntu CI で golden test を回すため）。パラメータを `Vk;Sc;Uc;Kd;Cs;Rc` に数値化し、**key-down(Kd≠0) のみ `Some(Tok)`**、key-up(Kd=0)・非数値・フィールド 4 未満は `None`→`EscSeq` に落とす（全 tok 消費者が EscSeq を無視し passthrough は raw を送るので、1 キー=down/up 2 連でも二重入力にならず新 Tok variant も不要）。マッピング: Ctrl(Cs に 0x8/0x4)+（Vk=0xBF or Uc∈{0x1f,0x2f}）→ `Ctrl(0x1f)`（term/windows.rs の pump 正規化と同値・エントリキー）、Vk で Enter/Backspace/Esc/矢印/Home/End/Delete、Uc<0x20 → `Ctrl(uc)`（Ctrl+C 等）、印字可能 BMP → `Char`。**Alt+Enter の特例**: 改行挿入（`Tok::AltEnter`）は Unix では `ESC`+`CR` の 2 バイトで届き `decode_escape` が分類するが、win32-input-mode では **Alt は ESC 前置でなく Cs（修飾状態）ビットで運ばれる**ため、Vk=0x0D(VK_RETURN) の分岐で Cs に Alt（LEFT_ALT_PRESSED=0x02 / RIGHT_ALT_PRESSED=0x01）があれば `Tok::Enter` でなく `Tok::AltEnter` を返す（この分岐が無く Alt ビットを無視していたため **Windows で Alt+Enter が改行でなく送信になっていた** — 2026-10 実機報告。`AISH_DEBUG_KEYS=1` の keys.log で確定: Alt+Enter=`ESC[13;28;13;1;34;1_`（Cs=0x22=NUMLOCK 0x20|LEFT_ALT 0x02）・素の Enter=`ESC[13;28;13;1;32;1_`（Cs=0x20）。Alt キー単体の down/up=Vk=0x12 は従来どおり `Win32Modifier` で破棄）。**非 BMP=サロゲート（1 record=1 UTF-16 unit）は None フォールバック**（稀。passthrough は raw で無事）。これがないと **Ctrl+/ が PowerShell に素通りしミニバッファが開かない**（実測: Ctrl+/ 後の入力が PowerShell コマンド化し CommandNotFoundException、文字が PSReadLine の構文ハイライトで黄色くなる）。全 UI（confirm/picker/minibuffer/passthrough）が `next_event`→`ev.tok` 経由なので 1 箇所で直る。
- 「bash readline」= readline / emacs 互換シェルの意（§14）。

### 15.2 確認プロンプト y/n/A/q/e（`read_confirm_key`）

- **1 キー即確定**（`src/ui.rs`、Enter 不要）。byte 解析は `input::next_event` に集約。
- 受理: `y/Y/n/N/a/A/q/Q/e/E` + IME 全角 `ｙＹｎＮａＡｑＱｅＥ` + ひらがな `あ`(=a) / `ん`(=n) / `え`(=e)。Space は常に Yes（このコマンド 1 件だけ、文脈に依らず）。**未知キーは無視して再読み取り**（打ち間違いを No にしない）。`e`=編集は §15.15（`[a]` 自動承認中は confirm prompt が出ないので存在しない）。
- **Enter は `b < 0x20` 判定より先に `Tok::Enter` に分類**（「Enter が効かない」回帰が過去 2 回。golden test `enter_is_not_swallowed_by_control_filter` 等で固定）。
- **Enter は残コマンド有無で意味が変わる**（2026-11 ユーザ要望で再変更。経緯: 2026-08 に「複数時 Enter=All」→ 2026-09 に「意図しない一括承認を避けたい」で Enter=常に Yes へ撤回 → 2026-11 に **Enter=All を再採用**。今回は「Enter=残り全部、Space=このコマンド 1 件」を明確に分離することで『Enter 連打の暴発』懸念を Space への役割分担で吸収する、というユーザ判断）。**残コマンドあり → All（残り全部を自動承認）、最後／単一 → Yes（このコマンド 1 件だけ実行）**。プロンプトは残コマンドあり = `[y/n/A/q/e]`（**A 大文字=デフォルト=Enter**、y 小文字=このコマンド 1 件、**e=編集はキー列挙の末尾**）、最後／単一 = `[y/n/e]`（Enter=1 件実行、e は既に末尾）。echo は Enter 残あり=`A`／Enter 最後=`y`／Space=`y`（`echo_confirm` 自体は分岐を持たず、呼び出し側が渡す文字を変えてプロンプトのデフォルト表記と一致させる）。Enter=All かどうかは `InputRequest::ReadConfirmKey { enter_all }`（`conversation` が `ui::enter_runs_all(i+1, total, skipped)` を渡す。旧名 `has_remaining` = `i+1 < total` にスキップ後の保険を加えたもの、下記）→ `read_confirm_key(enter_all)` → `read_confirm_key_impl` の `Tok::Enter` 分岐で All/Yes を切り替える。**2026-09 の「`Tok::Enter` 無条件 Yes・`ReadConfirmKey` フィールド無し」は撤回**（`has_remaining` フィールドを復活）。`match_confirm_char` は Enter（`\n`/`\r`）/Space を扱わず（文脈依存のため `Tok::Enter`／`Tok::Char(' ')` 分岐で判定）、純粋な `y/n/a/q/e` 文字マップに限定。追加の 1 キー割り当て（Tab / Alt+Enter 等での All）は検討したが**見送り**（Shift+Enter/Ctrl+Enter は多くの端末で素の Enter と同一バイトで区別不可、aish は端末状態を変えない原則で kitty keyboard protocol 等を有効化しないため）。
- **キー説明行（初回のみ・揮発）**: ブラケット `[y/n/A/q/e]` だけでは各キーの意味がパッと見で分からないという指摘（2026-09）に対し、**プロセス起動後、最初に確認プロンプトを描画する 1 回だけ**、淡グレー（`38;5;245`）の英語説明行 `  Enter=run all  Space=run  n=skip  q=abort  e=edit`（最後／単一は `  Enter=run  n=skip  e=edit`）を `Exec?` 行の**上**に出す。初回判定は `ui::CONFIRM_HELP_PENDING: AtomicBool`（初期 true）の `swap(false)` で行い、**永続化しない**（プロセスごとに true から始まる = 保存不要というユーザ指示）。e 編集後の再確認・2 個目以降のコマンド・次の AI ターンでは出ない。**説明行をプロンプトの上に置く**のは、確認プロンプトの末尾 `[options] ` の直後でカーソルがキー入力を待ち `echo_confirm` がその位置に echo するため（下に置くとカーソルの上下移動が必要になり、ConPTY 座標整合を崩さないという原則に反する）。実装は `build_confirm_prompt` の `show_help: bool` 引数（純関数・golden test 対象）で、`print_single_confirm_prompt` が `swap` の戻り値を渡す。
- **キー semantics**: `y`/Space=実行、Enter=デフォルト（上記）、`n`=1 回スキップ、`a`=残り自動承認、`q`=残り中止（実行済みあれば AI follow-up）、`Ctrl+C`/`Ctrl+D`=残り中止かつ **AI に問わない**、`Ctrl+/`=残り中止（AI に問わない）+ aishプロンプトを開く。**ESC 単独は `n` と同じ 1 回スキップ**（旧「残り全部キャンセル」から変更。**Ctrl+C 系 abort arm に戻さない**）。Quit と Abort の差は follow-up の有無のみ（`ExecOutcome::{Quit,Abort}`。Abort は executed 非空でも follow-up せず `break`）。
- **AI 応答の `command_result_followup: false` は実行後の AI 自動問い合わせ（follow-up）を抑制**（2026-07 追加）。「コマンドを教えてほしいだけ」のとき実行結果を AI に送り返す待ち時間が煩わしい、という要望に対し AI 自身が「出力確認が必要か」を毎ターン宣言する設計。`AiConversation::run` の follow-up 送信直前で `!response.command_result_followup → break`。**false のときは `q`（Quit）でも follow-up しない**（false = 一切 follow-up なしで一貫。Abort は従来どおり常になし）。**欠落時は true（従来動作）**: `#[serde(default)]` で、フラグを出さないモデル・lossy フォールバック（この場合 commands 空で follow-up 自体起きない）でも調査ループが壊れない後方互換。follow-up しなくても実行結果は ring_buffer の未送信 cursor に残り、次のユーザ質問時に terminal コンテキストとして送られる（情報は失われない）。承認ゲート Y/n/a/q は不変（信頼の根幹への影響なし）。
- **スキップ後は Enter を All にしない（一括承認の保険、2026-12 ユーザ指示）**: AI 提案の後続コマンドは前のコマンドを前提にしていることがある（`cd /var/tmp/work` → `rm -rf ./*` 等）。従来は前提を `n` でスキップしても次の確認の Enter が All（残り全部を自動承認）のままで、Enter 1 回で残りが別の状態のまま一括実行されえた。対策として **その提案（1 回の AI 応答の `commands`）で 1 件でもスキップしたら、以降の確認では Enter=Yes（このコマンド 1 件だけ）** にする。判定は純関数 `ui::enter_runs_all(index, total, skipped_before)` = `index < total && !skipped_before`（golden test）で、`confirm_and_execute` が同じ結果を `print_single_confirm_prompt`（表示）と `InputRequest::ReadConfirmKey { enter_all }`（キー読み取り）の両方へ渡す（旧フィールド `has_remaining` を改名）。
  - スキップ = `ConfirmDecision::Skip` になる全経路（`n` / ESC / `e` で空に編集 / 制御文字で拒否されたコマンド）。`skipped` は `confirm_and_execute` のローカル変数なので、次の AI ターン（follow-up 含む）ではリセットされる。
  - 表示: スキップ後で残コマンドありは `[y/n/a/q/e]`（**a を小文字** = デフォルトではない。`a` キーを明示的に押せば従来どおり All）。説明行（初回のみ）は `  Enter=run  a=run all  n=skip  q=abort  e=edit`。Enter の echo は `y`。
  - **経緯（不採用案）**: 当初は「コマンドごとに『スキップしたら後続を中止する』フラグを AI に出させ、依存コマンドを `&&` 連結でなく配列に分割させる」案を検討した（`&&` 連結は確認画面で読みにくいという動機）。しかし `&&` が担う「前が**失敗**したら次を走らせない」は exit code を取れない aish では代替できず（取るにはコマンドのラップ / `echo $?` の別送 / `PROMPT_COMMAND` 仕込みのいずれかが必要で、どれも「承認したコマンドだけを送る・サーバに書き込まない」に反する。passive に観察できる OSC 133 は設定済み環境でしか出ない）、フラグで防げるのはスキップ時だけなので、AI 指示を「分割＋フラグ」に変えると失敗時の安全性が下がる。よってフラグ案は見送り、AI の申告に依存せず効くこの保険だけを入れた。**依存するコマンドは従来どおり `&&` 連結**（§ 15.10 の指示は不変）。
  - **対象外**: `[a]` 自動承認中に制御文字拒否でスキップが起きても、確認プロンプトが出ないため残りは従来どおり自動実行される（自動承認の解除はしていない）。
- **Ctrl+/ = 残りコマンドを中止して aishプロンプトを開く**（2026-12 ユーザ要望。「提案を見て方針を変えたい／指示し直したい」ときに `Ctrl+C` → `Ctrl+/` の 2 手を 1 手にする）。中止の semantics は `Ctrl+C` と同一（このコマンドを含む残り全部を実行しない・実行済みがあっても AI に follow-up しない・対話終了 refresh は行う）で、実行済みコマンドの出力は ring_buffer の未送信 cursor に残り、開いた aishプロンプトで送る次の質問に同梱される。経路: `read_confirm_key_impl` の `Tok::Ctrl(0x1f)` → `ConfirmChoice::OpenPrompt`（Ctrl+C と同じく echo char が無いので抜ける前に `\n` を出す）→ `ConfirmDecision::AbortOpenPrompt` → `ExecOutcome::AbortOpenPrompt` → `run()` が通常の終了後始末（`kill_line` → `resync` → `refresh_prompt` → drain）を済ませて `ConversationEnd::OpenPrompt` を返す → main loop が `RearmOnDrop::open_minibuffer_next()` を呼び、`InputGate` が次の発行（50ms 静音 or 500ms 上限）を 1 回だけ `InputRequest::OpenMinibuffer` に差し替える → 入力スレッドが `ui::open_minibuffer`（`show_minibuffer` + `PassthroughEnded`）を実行。以降は通常の Ctrl+/ と同じイベント列（`AiPrompt` / `MinibufferCancelled` + `PassthroughEnded`）なので main loop 側に特例は無い。
  - **入力スレッドが確認キー読み取りの場で直接 minibuffer を開かない理由**: その時点で main スレッドは対話を畳んで `refresh_prompt` + `DrainDisplay::Always` の drain を行うため、同時に minibuffer を描くと画面が競合する。また `show_minibuffer` は入口で `conpty_sync::set_anchor` を記録するが、確認プロンプト表示中は実 cursor ≠ ConPTY 内部 cursor（§ 15.14）で、anchor が壊れる。シェルプロンプト復帰後に開けば「シェルプロンプト上で Ctrl+/ を押した」のと同じ画面状態・同じ anchor 条件になる。
  - **`InputGate::open_minibuffer` は再 arm で倒さない**: 対話の起点になった minibuffer が積んだ `PassthroughEnded` が main loop に残っており、`AiPrompt` arm の guard Drop の後にもう 1 回再 arm が挟まってから発行されるため。発行時の `mem::take` だけが消費する（テスト `open_minibuffer_next_fires_once_and_survives_rearm`）。
  - **既知の制約**: Ctrl+/ から minibuffer が開くまで約 250ms（`PROMPT_REFRESH_WAIT` 200ms + 静音 50ms）。この間の先行入力は Unix では DSR 応答パース（`query_cursor_position_dsr`）のバッファに混入して捨てられる（シェルにも AI にも届かない = 安全側）。
  - bracketed paste 本文中の 0x1f は他キーと同じく破棄。`[a]` 自動承認中は confirm prompt が出ないので対象外。実行完了待ち中の Ctrl+/（`WaitAborted`、§ 15.13）・`e` エディタ内の Ctrl+/（編集キャンセル → 再確認、§ 15.15）は別経路で挙動は変えていない。E2E（fake generic backend を PTY 駆動、2026-12）で「未実行のままシェルプロンプト復帰 → minibuffer が開く → 次の質問が AI に届く / ESC キャンセルでパススルー復帰」を確認。
- **Ctrl+C/Ctrl+D キャンセルは抜ける前に必ず stdout へ `\n` を 1 つ出す**（`Tok::Eof` は対象外）。出さないと直後のリフレッシュが `Exec? …` 行を上書きして消す（過去バグ）。他キーは `echo_confirm` 末尾 `\n` でクリーン。
- echo は押されたキー 1 文字を大小そのまま + `\n` で手動描画（raw mode で ECHO off のため）。Enter は `'Y'`、ESC は `'n'` を固定 echo、Space は UTF-8 デコード経由。**`echo_confirm` は `match` を持たず `write!("{c}\x1b[0m\n")` だけ。大小区別の分岐を足さない**（「押下が常に大文字化」旧バグと区別不能になる）。

### 15.3 AI 提案コマンド実行中の Ctrl+C 中断

- **完了待ち中の Ctrl+C(0x03) は実行中コマンドを中断し残りも中止**。検知は `wait_for_command_completion`（`src/conversation.rs`）の stdin→PTY 転送部: `interrupted` を立てつつ**バイトは PTY へ転送**（SIGINT を実行中コマンドへ届ける。即 return は `^C`+復帰出力を取りこぼし画面/ring がずれるため、判定はプロンプト復帰まで遅延）。復帰後 `CommandWait::Interrupted` → `confirm_and_execute` が当該コマンドを `executed` に積み `ExecOutcome::Abort` で即 return（残り送らず・AI follow-up なし）。
- **`Approval::All`(a) / `AskEach`(y) 両モードで一様**（wait 側は承認モードを知らない）。**Ctrl+D(0x04) は対象外**（対話プログラムでは EOF として正当。転送のみ）。SIGINT を無視するコマンドは従来どおり待ち続ける。

### 15.4 minibuffer 描画・キャンセル・ペースト

- **表示中は PTY 出力の画面描画を抑制**（`MINIBUFFER_ACTIVE`）。リング記録は継続。
- **入口で DSR(`\x1b[6n`) により cursor row を取得し、`row == rows`（画面下端）のときだけ `\n` で 1 行退避**。終了時は DECSC/DECRC でなく `\x1b[{row - total_scrolled};{col}H` で**絶対座標復元**（`total_scrolled` = 入口 + grow scroll の累積。`read_minibuffer_line` → `redraw_minibuffer` に `&mut u16` で伝搬）。DSR 応答は 80ms timeout で読み（`query_cursor_position_dsr`）、無応答端末は `was_at_bottom = false` fallback。stdout 専用で PTY に送らない。alt screen 中に開くと崩れるが `Ctrl+L` で redraw 可の許容仕様。
- **grow scroll は cursor を実画面最下行(`term_rows`)に置いた LF の全画面 scroll。DECSTBM の scroll region は使わない**。全画面でない region scroll は押し出し行を scrollback に保存せず破棄するのが xterm 系標準（過去バグ: 1 行伸びるたび直上行が恒久消失 + cursor 復元 1 行ズレ）。**cursor を `term_rows` に置くことと DECSTBM 不使用は不可分**。grow は `was_at_bottom` に関わらず発火（minibuffer は常に最下行起点）。grow-shrink-grow の再 scroll は高水位 `reserved_rows`（shrink でも減らさない）で抑止し、**shrink branch の `\x1b[2K` 行クリアはこの空白不変条件を支えるので撤去しない**。saved_row が小さく grow が多いと clamp でプロンプト行が scrollback へ逃げる既知の劣化（内容は残る）。golden test `minibuffer_grow_*`/`minibuffer_shrink_*` で固定。
- **キャンセル（ESC / Ctrl+C / Ctrl+/ / "exit" / 空 Ctrl+D）は跡を clear + cursor 復元後、`InputEvent::MinibufferCancelled` → main loop が `pty.refresh_prompt()`（打ちかけ消去 → 改行）でプロンプト再表示**（他の refresh 経路と一貫）。`show_minibuffer` 側は **stdout に `\n` を出さない**（bash が新プロンプトを描くので二重空行防止）。**打ちかけは消えるが kill_line 後の改行なので未承認 submit しない**（信頼の根幹）。「クリーンな再表示」を「打ちかけ温存」より優先（旧仕様は逆）。refresh_prompt は `MinibufferCancelled` arm でのみ呼ぶ（二重実行しない）。既知: 全画面 TUI 中のキャンセルは `0x01,0x0b`+改行がその TUI に届く（許容）。
- **bracketed paste マーカー（`ESC[200~`/`201~` = `Tok::PasteStart/End`）を honor**: マーカー間の Enter は送信でなく `\n` 挿入（複数行ペーストの途中送信防止）、CRLF は `ev.raw` で判別し 1 つの `\n` に正規化、ペースト中の他トークンは無視。**aish 自身は `ESC[?2004h` を出さない**（端末状態を変えない原則。shell が有効化済みのマーカーを利用）。readline 無効環境（古い bash / dash）は最初の改行で送信される既知の制約。passthrough はマーカーも raw 転送。

### 15.5 打ちかけ消去 / `refresh_prompt`

- **打ちかけ消去（Ctrl+A+Ctrl+K = `0x01 0x0b`）は `PtyHandler::kill_line()` / `refresh_prompt()` にカプセル化し、リテラルを `pty_handler.rs` 以外に書かない**（grep で機械検査可能に保つ）。消去は AI 提案の「最初の実行」直前 1 回だけ（`confirm_and_execute` の `executed.is_empty()`）。minibuffer 確定（質問送信）時は送らない。
- **リフレッシュ改行（slash 処理後 / AI 対話終了後 / minibuffer キャンセル）は必ず `refresh_prompt()`（行消去→改行）。素の `pty.write(b"\n")` は Ctrl+/ 前の打ちかけ（既に readline に到達済み）を submit する**（= 未承認コマンド実行。信頼の根幹）。`0x03` でなく `0x01,0x0b` なのは SIGINT を発火させないため（vim/top を kill しない）。非 readline プログラムに `^A^K` リテラルが流れる副作用は SIGINT より穏当。消去側 write エラーは握りつぶし改行側 Result のみ返す。（旧仕様では minibuffer を空 Enter で抜けると打ちかけを温存していたが、2026-11 に空 Enter=`continue` 問い合わせへ変更したため温存ケースは消滅し、AI 対話経路で通常どおり消える。）
- **AI 対話開始直前（`AiConversation::run` 冒頭、`get_unsent_for` 直前）に打ちかけを消去してから drain**。実カーソル == readline カーソルはこの瞬間だけ（DSR 絶対復元直後・AI 出力前）なので、ここでしか正しく消せない。入れないと折り返し打ちかけ + `n` キャンセルで bash の `ESC[A` 上移動が `Exec?` 行を上書きする（過去バグ）。消去 redisplay バイトは表示せず drain して捨てる（cursor 制御を流すと AI 出力開始位置がずれる）が `ring_buffer` には追記（不変条件）。`sleep(150ms)` は redisplay 到着待ち。**撤去時は折り返し打ちかけ + n キャンセルを pyte 等で必ず再検証**。

### 15.6 PTY drain / 入力スレッド再開

- **PTY 吸い出しは全て `pty_drain::drain_pty` 経由**。手書き `try_recv` ループを main.rs に再導入しない。不変条件「表示有無・先頭改行 trim（`skip_leading_newline` は表示のみ）に関わらず data は trim 前の完全形で ring_buffer に記録」を一元保証。チャンク内処理順（debug → 表示 → flush → 記録 → sniffer）と「表示 write 失敗はそのチャンクを記録せず伝播」は単体テストで固定。AI 対話直前の消去+吸収は `discard_stale_readline_input`（`src/conversation.rs`）に関数化。
- **通常動作中は PTY 出力に aish 独自の文字列を挿入しない**。
- **入力スレッド再開の 3 状態（idle / pending / 静音タイマ）は `InputGate` に集約し、再 arm は `rearm_on_drop()` RAII guard**。idle に戻る arm（AiPrompt / Line / PassthroughEnded / MinibufferCancelled）の入口で `let _rearm = gate.rearm_on_drop();` を取れば continue / break / `?` 全経路で Drop が再 arm。`arm_passthrough` は private（過去バグ: 手書き呼び出しの呼び忘れで入力ハング 2 回）。PtyData arm（入力スレッド継続中）では guard を取らない。判定+送信+フラグ遷移は `maybe_request_passthrough()` に一体化（ばらの bool を再導入しない）。

### 15.7 trust ガード（承認 = 実行の保証）

- **制御文字ガードは `VettedCommand` 型（`src/vetted_command.rs`）**。実行ループ先頭（`Approval` 分岐前）で `VettedCommand::vet` が検証し、**`\n`/`\t` 以外**の制御文字（CR/ESC/NUL/他 C0/DEL/C1）入りは確認に載せず `print_rejected_command` → `continue`（PTY に送らない）。**`\n`（改行）と `\t`（TAB）は許可** — heredoc / 複数行スクリプトを 1 提案として送るため。`print_single_confirm_prompt` が `\n` を実際の改行 + 字下げで**全行描画**（TAB は字下げ literal、他制御文字は caret 化）するので「画面で見た全行 = 送信する全行」が保たれ隠れ行を作れない（`\r` での行頭復帰偽装だけを弾く）。検証後は表示（`print_single_confirm_prompt`）も送信（`send_approved_command`）も `&VettedCommand` のみ受理 → **「画面で承認した物 = サーバで実行される物」が型レベルで保たれ、撤去・迂回は型エラー**（vet は検証のみで変形しない。`as_str()` が同一スライスを返すことをテストで固定）。`[a]` 経路も通る。関連型: `ConfirmDecision`（Run/Skip/RunRest/QuitRest/AbortNoAi/Edit）/ `Approval`（AskEach/All）/ `ExecOutcome`（Completed/Quit/Abort）。`e`=編集した文字列も送信前に再 vet される（§15.15）。
- **AI 由来の `message` / `commands` は描画前に制御文字を caret 可視化**（`visualize_control_line`、`print_ai_message` / `print_ai_commands` / `print_single_confirm_prompt` で適用。ESC→`^[`、CR→`^M`、TAB→`^I`、NUL→`^@`）。`\r` 行頭復帰 + `\x1b[2K` 行消去による「見た目 ≠ 送るバイト」偽装を防ぐ。AI 出力はプロンプトインジェクションで未信頼になり得るので**生 `println!` に戻さない**。`message` は複数行が正当なので `.lines()` 分割を維持し行内のみ可視化。
- **完了判定は `PromptSniffer` の passive 検出**（§6.5）。承認文字列はそのまま PTY へ。
- **危険度分類の metadata は信頼境界の外**（2026-09〜）。`ProposedCommand.risk` は**表示専用**で、`VettedCommand` にも `send_approved_command` の送信バイトにも一切入れない。`confirm_and_execute` は loop index で `&ProposedCommand` を並走参照し、`command` だけを `Cow`→`VettedCommand` に載せる。`e=編集`しても risk は index 固定の元コマンド由来をそのまま維持（編集後のバイトに対する分類ではない点は許容 = ユーザ合意）。確認プロンプトは `build_confirm_prompt`（純関数・golden test）が**コマンド本文だけ**を危険度色（`ui::risk_color`: Green=`38;5;108` / Yellow=`38;5;178` / Orange=`38;5;208` / Red=`38;5;196`、ハードコード）で描画。**2026-09 に配色を見直し**: 従来のネオン原色（緑 40 / 黄 226 / 橙 208）は目立ちすぎ、かつ橙 208 は aish ブランド色（`[aish]` プロンプト・スピナー）と同一で「aish が話す色」と「危険度色」が混同したため、トーンダウンした値（緑は当初 71、その後さらに彩度を落としたセージ 108 / 黄 178 / 橙は深橙 166）へ変更（赤 196 は危険を目立たせるため維持）。**2026-12 にブランド色を紫へ移し、橙を 208 に戻した**: 「オレンジはコマンドの警告色として使いたい」というユーザ要望で、aish ブランド色（`[aish]` プロンプト・スピナー・`edit>` ラベル・終了メッセージ・カーソル色）の既定をオレンジ 208 から**紫 141**（プロンプト背景は暗紫 `48;2;35;28;50`、AI 応答は淡紫 183、カーソルは `#af87ff`）へ変更。紫は危険度 4 色（暖色側）・`Exec?` の明黄・ブラケットの淡青のどれからも色相が離れており、端末で特定の意味を持たない。混同の原因が無くなったので橙は警告として目立つ 208 に戻した（**ブランド色を暖色に戻さない／橙 208 をブランド用途に再利用しない**）。**起動バナーのロゴ（Sunset グラデーション）と claude の backend 識別色 208 はユーザ判断で据え置き**（起動時とスピナーの backend 名にしか出ず、コマンド本文の危険度色とは場所で区別できる）。generic provider の既定色 208 も backend 識別色なので据え置き。既定値のみの変更で、`[display]` を明示設定している利用者には影響しない。`Exec?` ラベルは**明黄 + 灰背景**（`38;5;228;48;5;239`）で描画する（2026-09 ユーザ選択）。当初オレンジ+暗茶背景で prompt_color と同一だったため一旦青系（`38;5;117`+濃紺）にしたが、最終的に明黄+灰背景に決定。aish プロンプト（当時オレンジ+暗茶背景、2026-12 から紫+暗紫背景）とは**背景色**で、確認ブラケット（淡青+灰背景）とは**前景色**で区別する（危険度色 228 は不使用なので被らない）。`[y/n/A/q/e]` ブラケットは confirm_color を維持（ブラケットは bold+reverse なので危険度色を当てると派手すぎる = ユーザ指摘）。confirm_color 既定も暖色（淡黄 228）から寒色（淡青 `38;5;153` + 灰背景 239）へ変更（`[display]` で上書き可）。`print_ai_commands` の事前一覧も各コマンドを危険度色に。**コマンドごとの説明文は当初持たせたが表示が煩雑になるため撤去**（explanation を schema/prompt/型/表示から削除。2026-09）。

### 15.8 その他の UI ルール

- **起動バナー（`print_startup_banner`）は PTY spawn より前に描画する**。Windows Terminal + PowerShell（ConPTY）では、**ConPTY が spawn 時点の実カーソル位置を基準に子シェルの描画をアンカーする**。spawn 後にバナーを出すと、ConPTY 内で生成された初回プロンプト（row1 への絶対位置 `\x1b[H` 等を含む）が最初の `drain_pty` で流れてバナーを上書きする（2026-07 実測: 起動バナーが一瞬出て PowerShell プロンプトに消える）。バナーを spawn 前に出し、カーソルをバナー下へ進めてから spawn すれば ConPTY はバナーの下にアンカーされる（`main.rs` で `print_startup_banner` を `spawn_local_shell` の直前に配置）。**追補（2026-08 実測）**: spawn 前バナー配置をしても「起動バナーが最初のプロンプトで消える」現象が Windows Terminal + PowerShell 5.1 で残っていた。`AISH_DEBUG_PTY` 相当の実出力採取で原因が判明: バナーは上書きされておらず（スクロールで戻ると残存）、**ConPTY 内で起動した子 `powershell.exe` が自分の起動ロゴ（`Windows PowerShell` / `Copyright ...` / `新機能と改善のために最新の PowerShell をインストールしてください!`）を再出力**し、その 4〜5 行ぶんビューポートが下へスクロールして aish バナーが画面外へ押し出されていた（＝アンカリング/上書きではなくスクロールアウト）。対策として **PowerShell 系子シェル（`powershell`/`pwsh`）を `-NoLogo` 付きで spawn** する（`pty_handler::spawn_local_shell` が `is_powershell_shell` で shell 名を検出し `-NoLogo` を付与。cmd/他 shell には付けない）。`-NoLogo` は起動ロゴ抑止のみでプロンプト形・履歴・コマンド実行を変えず、`PromptSniffer` にも非干渉。多くの環境では更新通知（`aka.ms/PSWindows`）も `-NoLogo` で一緒に消えるが、残る環境向けの `POWERSHELL_UPDATECHECK=Off` 注入は「子 env を触る」ため保留（ユーザ合意 2026-08、まず `-NoLogo` 単独で運用）。**追補 2（2026-08 実測、`portable_pty` プローブで確定）**: `-NoLogo` 後もバナーが消える環境が残った。真因はスクロールアウトでなく **ConPTY が spawn 直後に全画面クリア（`\x1b[?25l\x1b[2J\x1b[m\x1b[H` + 初回プロンプト）を必ず emit する**こと（= spawn 前に何を描いても消される。「アンカリング」モデル自体が誤りだった）。対策として **Windows のローカルシェルではバナーを spawn 前でなく、初期バーストを吸収した後に `main::windows_local_startup` が描画する**（§ 15.14）。Unix / SSH は従来どおり spawn 前描画（Windows + SSH ではバナーが初期クリアで消える既知の劣化モード。リモートへの空 Enter 注入はしない方針のため）。**旧 Bug 2（AI 応答行の上書き）は ConPTY 再同期（`conpty_sync`、§ 15.14）で解決済み（2026-08）**。
- **PTY 出力の実測は `AISH_DEBUG_PTY=1`**: `drain_pty` が受け取った生チャンクを `debug_bytes` で escape して **stderr** に出す（`main::debug_pty`。`AISH_DEBUG_KEYS` と対で既定無効・OnceLock キャッシュ）。**aish が PTY へ書いたバイト列も `[aish-pty-w ...]` で対にダンプする**（`main::debug_pty_write`、`PtyHandler::write` 経由の全書き込み。読み書きを突き合わせて「送ったキーが子にどう届いたか」を実測する用途。win32-input-mode 修飾キー転送の調査で使用 — § 15.13）。`/tmp/aish-debug.log` に書く `AISH_DEBUG`（Unix 前提）とは別系統で、**stderr 出力なので Windows でも `aish 2> pty.log` で取れる**。ConPTY のカーソル位置指定シーケンス調査用。
- **TUI（vim / less / top 等）終了後は aish から何も出さない**。旧ステータスバー復旧の `Ctrl+L` はステータスバー廃止（commit 7d13700）で全廃。再導入するなら vim insert モードへの `^L` 混入を避けるため passive 検出だけで「終了」を一意判定できる根拠が必要（`\x1b[2J`・DECSTBM・alt screen 突入は TUI 動作中にも出るので使えない）。
- **AI 応答ラベルは `[backend/model/effort]> `**（`print_ai_message`。中身は純関数 `format_backend_label`（golden test `backend_label_omits_none_fields`）が組む）。**model/effort は明示選択済み（config の `model`/`effort` / `/model`・`/effort` ピッカー / claude なら `extra_args` の `-m`）の欄だけを順に `/` で連結し、None の欄は省略する**（両方あり=`[claude/fable-5.1/high]`、model のみ=`[claude/fable-5.1]`、両方なし=`[claude]`）。この省略方針は**思考中スピナー `Spinner::start` と一致させる**こと。旧 `[ai/claude]>` から変更（ユーザ要件 2026-09: AI/model/effort を一目で分かるように）。**CLI 内部デフォルトは表示しない** — ユーザ未指定時 aish は `--model`/`--effort` を渡さず CLI が自前デフォルトを選ぶが、その値を aish は取得しない（問い合わせは passive 方針違反かつ headless JSON で確実に返す手段がない）。表示できるのは aish が把握している明示選択値のみ、という制約は意図的。**ring_buffer の注釈ラベル（`[ai/<kind>]>` = `record_ai_exchange`、§ 15.9）とは別物**で、そちらは AI へ再送する記録なので書式を変えない。
- **Shift+Enter 改行は非対応**（端末間で CSI u / legacy が揃わない）。改行は `Alt+Enter`（§14）。
- **IME の未確定文字（preedit）は取得不能**。preedit は OS 入力メソッド層が保持し確定まで stdin に 1 バイトも流れない（端末が overlay 描画するだけ）。Kitty keyboard protocol でも変わらない。確定済み文字でマッチするのが現実解。

### 15.9 ring_buffer / backend 解決

- **未送信 cursor は backend ごと独立**（`get_unsent_for(kind)` / `mark_sent_for(kind)`。`/ai` 切替時に新 AI が catch-up）。**sent_marks は `HashMap<usize, u64>`**（Generic を ordinal `NATIVE_COUNT + idx` で扱うため。entry なし = 0 = 全 catch-up）。`mark_sent_all()` は `all_native()` + `all_generics()` を回す。**新規 native backend は `all_native()` に追加**（実行ファイル名 ≠ enum 名なら `binary()` に分岐。spawn / `check_installed` は `binary()`、設定 / 表示は `as_str()`）。
- **`BackendKind::parse(s)` は `parse_native` → `GENERIC_REGISTRY` 線形検索の 2 段**。`main::run()` は `Config::load`（`resolve_providers` + 検証）→ `init_generics(&config.ai.resolved_providers)` → parse の順序を守る。registry へ渡すのは生 `providers` でなく**マージ済み `resolved_providers`**。テストで Generic resolution を直接検証しない（`OnceLock` がプロセス共有で並列テスト干渉）。Generic の動作確認は `src/ai/generic.rs` 単体テストで `Box::leak(Box::new(recipe))` 直書き。
- **backend 自動フォールバック（`ai::auto_detect_backend`、2026-07）**: parse で決めた `kind`（既定 `claude` / `--ai` / `[ai].backend`）が `check_installed` で未検出のとき、実際に使える AI CLI を探して切り替える（`main::run` の check_installed 分岐）。探索順は純関数 `auto_detect_order()` = `[claude, codex, antigravity, gemini, copilot, cursor, qwen]`（Claude Code → Codex → Antigravity → Gemini → 以降は人気順。**2026-12 に Antigravity を Gemini より先へ入れ替えた**: Gemini CLI は 2026-06-18 に個人向け（無料 / Google AI Pro / Ultra）の提供が終了して Antigravity CLI へ移行したため、`gemini` が入ったままの環境で動かない Gemini が先に選ばれるのを避ける。Gemini は有料 API キー / 企業ライセンスでは使えるので候補自体は残す）→ その後 `all_generics()`（registry 登録順）を `check_installed` で順に試し**最初に見つかったものを採用**。発動条件は「選択 backend が未インストールなら常に」（明示指定の未インストールでもフォールバックする ＝ 初回導入者が何か 1 つ入れれば動く体験を優先）。**REST backend（Cloudflare/Nvidia）は `binary()`="curl" でほぼ常に検出成功し、かつ API key 必須で AI CLI ではないため `auto_detect_order` から除外**（含めると curl 在中の全環境で Cloudflare に化ける）。**Grok も除外**（バイナリ名 `grok` がコミュニティ製 `@vibe-kit/grok-cli` と衝突しうるため誤検出を避け、明示 `--ai grok` 指定に限定）。切替時は `println!` で `AI backend \`X\` not found — using \`Y\`.` を 1 行表示（banner と同じく raw モードでも OPOST(Unix)/newline-auto-return(Windows) で `\n`→CRLF。切替後の `kind` は `print_startup_banner` に反映）。1 つも見つからなければ **`ai::install_guide(color)`**（先頭 `No AI agent found. Please install one:` + `  ▸ 名前` の次行に `      URL` を段差表示。`auto_detect_order` と同じ 7 種を人気順: Claude Code=code.claude.com/docs/ja/quickstart, Codex=learn.chatgpt.com/docs/codex/cli, Antigravity=antigravity.google/docs/cli/install, Gemini=github.com/google-gemini/gemini-cli, GitHub Copilot=docs.github.com/copilot/…/install-copilot-cli, Cursor=cursor.com/docs/cli/installation, Qwen=github.com/QwenLM/qwen-code）を Err で返す（`main` が他の Err と同じく `Error:` プレフィックス付きで出力し非ゼロ終了。cleanup 経路を通すため直接 exit しない）。**着色は `main::stderr_use_color()`（`std::io::stderr().is_terminal()` かつ `NO_COLOR` 未設定。libc/Console API 直叩きでなく std の `IsTerminal` を使う）で判定**し、true のとき install_guide が名前太字(`\x1b[1m`)/URL 淡色(`\x1b[2m`)、main の error 分岐が `Error:` を赤(`\x1b[31m`)にする。名前と URL の交互行で「どこがリストか」が読みにくいという指摘への対応（2026-07）。`unknown` backend 名の parse エラー（フォールバック前段）とは区別する。順序不変条件は `auto_detect_order_is_stable`、URL 一覧/レイアウト/着色有無は `install_guide_lists_all_backends` で固定。
- **Generic（`BackendKind::Generic(u8)`）は registry で動的解決**。`init_generics` が OnceLock に 1 度 populate し `Box::leak` で `&'static` 化。init 前 / 範囲外は `"?"` フォールバック（panic せず spawn 失敗）。built-in と flat namespace（`generic:` prefix なし）。
- **AI 応答の注釈記録は `RingBuffer::record_ai_exchange` 経由**。注釈（`[aish→<kind>]> ...` / `[ai/<kind>]> ...` / `[ai/<kind> suggests] ...`）の append → `mark_sent_for(current)` の順序不変条件（逆順だと current AI が自分の発話をループ受信。他 backend は次回 catch-up）をこのメソッドに閉じ、ばらの `append_text` + `mark_sent_for` を再導入しない。ラベル書式はここが唯一の定義（テスト `record_ai_exchange_format_is_stable`）。
- **`/clear` は `mark_sent_all()` で全 backend の cursor を進める**が、AI CLI 内部 session/history は current backend のみリセット（他 backend の instance を保持していないため）。
- PTY 文字列と注釈ラベルは衝突しうる（AI が文脈で区別。多発したら XML 風へ変更余地）。

### 15.10 AI backends（ツール抑制 / 引数の罠）

- **Claude の system prompt（`--append-system-prompt`）は初回ターンのみ**（resume での二重 append 回避）。内容は `system_prompt_rules`（役割・ツール不使用の安全制約・応答ルール）で、schema 非対応 backend 向けの JSON 単独出力指示（`JSON_OUTPUT_INSTRUCTIONS`）は付けない — 構造化出力として `--json-schema` が強制するため、prompt 側の「JSON だけを出力」指示は重複になる。**毎ターン守らせるルールは `--json-schema` の field description に書く**（スキーマは毎ターン送られる）。**この schema は `common::AI_RESPONSE_SCHEMA` に集約され claude と grok が共有**（grok も 2026-09 から `--json-schema` を使う。description の文言を直すときは両 backend に効くことに留意）。`command_result_followup`（§ 15.2）は Claude/grok では schema の **required に含めて毎ターン明示判定**させ、他 backend は `build_system_prompt` の応答ルール + JSON 例で指示し serde default（欠落=true）で吸収する。判定基準の文言は両経路で同一:「提案コマンドの実行後、その出力を見て分析・調査・操作を続行する必要があるなら true。ユーザにコマンドを教える・提示するだけで出力の確認が不要なら false」。`commands` description の整合性ルール: 「本文で実行コマンドを出したら配列にも入れる / 提案が無ければ空配列」（「空にするな」式の強制は付けない — 不要時にコマンドを捻り出す）+ 「独立した複数コマンドを `;` 連結せず配列の別要素に分割。**ただし `&&`/`||` と `for`/`while`/`until`/`case`/`if` 等制御構文内の `;` は 1 コマンド維持**」（分割すると `for i in 1 2 3; do …; done` が壊れる。codex 対策で共有 `build_system_prompt` にも併記）。
- **Claude の `--disallowedTools` は `MANDATORY_DENY`(Bash/Edit/Write) を常に union**（`effective_disallowed_tools`）。`disallowed_tools` は単一文字列の全置換で、空にすると安全集合が消える footgun のため `allow_unsafe_tools = false`（既定）の間は baseline を必ず混ぜる（Read だけ外せる）。`true` のときのみ verbatim（危険）。**args の末尾で push**（`extra_args` 等の後。`extra_args = ["--disallowedTools", ""]` を後置きされても CLI 後勝ちで baseline が non-removable）。**前方へ戻したり union を外したりしない**。codex/copilot/cursor の deny 系は固定埋め込み（extra_args 上書きは未対策）。
- **cursor は `--trust` を常時付与**（headless `-p` は無いと `Workspace Trust Required` で非ゼロ終了）。config 不可。`--yolo`/`-f`（Run Everything）は絶対に付けない。ツール抑制は `--mode plan` + system prompt の二段（個別無効化フラグが無い）+ 任意 `--sandbox`。`mode = ""` は確認 UI 迂回リスクで非推奨。Free プランは `auto` のみ（Named model 指定は `EmptyOutput` エラー）。
- **copilot は `-p` フラグを付けない**（stdin 渡しと排他で `too many arguments` になる。CLI が stdin 自動検出。他の `-p` 必須 backend と逆）。**ツール抑制は四段**: `--allow-all-tools`（非対話必須）+ `--deny-tool=shell` + `--deny-tool=write` + `--no-ask-user` + `--mode plan`（deny が allow に優先）。config 不可。`--yolo`/`--allow-all` は絶対に付けない。**`--output-format json` は JSONL**（`parse_jsonl_envelope` で行走査、ephemeral 行は無視）。
- **Generic backend（ユーザの新規 `[[ai.providers]]`）は安全フラグを自動付与しない**。recipe 著者が `args` に `--mode plan` 等を明示する想定。信頼できない CLI は確認 UI を迂回して shell 実行し得る。
- **組み込みデフォルト recipe（`config::builtin_providers()`）は aish が著者なので安全フラグを `args` に焼き込んで同梱**（generic 原則の例外）。**read-only / plan 相当を強制できない CLI は同梱しない**（強制できないと承認 UI を迂回してサーバを変更し得る = 信頼の根幹違反）。同梱前に read-only モードの有無を実機検証（例: kimi の `--plan`）。追加・更新は `builtin_providers()` 1 関数に集約。
  - **注記: read-only 強制の必須は「builtin generic recipe」の話**。native backend（gemini/qwen/antigravity/grok）は歴史的に system-prompt-only の安全 posture を許容してきた（フラグ制約なし、system prompt の「ツール禁止」指示のみ）。この住み分けは §15.10 の Antigravity/Grok 項参照。
- **OpenCode（`opencode`、anomalyco/opencode = 旧 sst/opencode）は generic recipe として同梱**（2026-07、v1.17.13 / **v1.18.30 で再検証済み（2026-09）**）。read-only 強制の設計:
  - **CLI フラグ単独では read-only を強制できない**。built-in の `plan` agent は edit/bash が deny でなく **ask** で、headless で ask に達すると無限ハングする既知 issue（anomalyco/opencode#14473）があるため **`--agent plan` を根拠にしない**。`--auto`（auto-approve。"explicit deny 以外を自動承認"）は `--yolo` 系と同類で**絶対に付けない**。
  - **強制経路は環境変数 `OPENCODE_CONFIG_CONTENT`**（インライン JSON config）。opencode の config マージ順は remote → global → `OPENCODE_CONFIG` → project → `.opencode` → **`OPENCODE_CONFIG_CONTENT`（最後）** → managed で、ユーザのグローバル/プロジェクト設定の allow を上書きできる。この注入のために `ProviderRecipe` に汎用 `env` フィールドを追加した（`run_cli_capture_stdout_env`。透明性のため env もログに記録）。
  - **agent 側 permission はトップレベル permission より優先される**仕様があるため、トップレベル deny だけでは project config の緩い agent に負けうる。対策として CONFIG_CONTENT 内に **deny 付き専用 agent `aish`** を定義し `--agent aish` で指定（同名 agent を project 側に定義されても CONFIG_CONTENT が後勝ち）。さらに **`task`（サブエージェント起動）/ `todowrite` / `skill` を `tools` で無効化**（task 経由で project 定義の緩い agent に迂回してファイル書き込みされる穴を塞ぐ。`skill` は v1.18.30 で deny 後も残っていたため 2026-09 に明示無効化＝skill を間接経路にした迂回も予防）。
  - 実機検証結果（scratch dir、`--auto` なし。v1.17.13 / v1.18.30）: deny された edit/bash は**ツールセット自体から除去**され（モデルが呼ぶと "unavailable tool"）、ファイル不変で拒否説明がテキストで返る。`skill` を明示無効化した後の残ツールは **glob/grep/read/webfetch/websearch のみ**（web 系は非 Claude 系 backend の意図的緩和方針どおり許可。モデルにツール名を列挙させて実測）。※非力な無料モデルは deny 済み操作を繰り返し試みて長時間ストールする場合があるが、書き込みは漏れない（aish は Ctrl+C で中断可）。
  - recipe 詳細: `prompt_delivery="arg"`（`opencode run [message..]` の positional、複数行 OK）、`parse="lossy"`（stdout はヘッダ行 `> aish · <model>` + 応答テキストで、`{message,commands}` JSON が extract 可能なことを実機確認）、`model_flag="--model"`（`provider/model` 形式）、`effort_flag="--variant"`（provider 依存: high/max/minimal 等）、models_command=`opencode models`（1 行 1 候補の `provider/model` 形式）。session resume は `--session <id>` があるが `--format json`（イベントストリーム）の構造検証をしていないため初版は内部 history fallback（`--format json` の jsonl パスが検証でき次第 native resume 化を検討可）。
  - バイナリ名 `opencode` は**元祖 Go 版 opencode（Charm 買収後 charmbracelet/crush に改名）の残骸と衝突しうる**。ユーザには `which -a opencode` での実体確認を促す（npm パッケージ名は `opencode-ai`）。
- **組み込みのユーザ上書きは「フィールド単位マージ」**（`ProviderOverride` の `Some` フィールドだけ `apply_to` で反映、`args` 等 Vec は丸ごと置換）。`name` 不一致は新規 provider（`binary` 必須）。同名重複は後勝ちマージ。実装は `AiConfig::resolve_providers`（テストは `resolve_with_builtins` で builtins 差し込み）。ユーザが上書きで安全フラグを外すのは自己責任。
- **Cloudflare Workers AI（`cloudflare` / `src/ai/cloudflare_workers_ai.rs`）は REST を `curl` サブプロセスで叩く native backend**。HTTP/TLS クレートを足さない（`--update` と同方針 = 追加 crate 依存ゼロ）。`run_cli_capture_stdout("curl", …)` で Ctrl+C 中断・ログ・確認フローを再利用。`binary()`="curl"（`check_installed` は `curl --version`）。session/resume 無しで gemini/qwen 同型の内部 history を毎ターン前置き。
  - **認証は環境変数のみ**（`CLOUDFLARE_ACCOUNT_ID` / `CLOUDFLARE_API_TOKEN`、任意 `CLOUDFLARE_MODEL`）。config.toml は平文なのでトークンを置かせない（`[ai.cloudflare-workers-ai]` は `OptionLists` だけ）。**呼び出し名は `cloudflare`、設定セクション/ファイル名は `cloudflare-workers-ai` 系**（Rust モジュールはハイフン不可で `cloudflare_workers_ai.rs`、TOML は serde `rename = "cloudflare-workers-ai"`）。
  - **curl に `-f`(`--fail`) を付けない**: HTTP エラー時も JSON エラーボディ（`success:false` + `errors`）を読んでメッセージ化する。`success` 確認 → `result.response` → `parse_ai_response_lossy`（`{message,commands}` JSON なら提案化、否なら全文 message）。body は `--data-binary @-` で stdin 経由（ARG_MAX / クォート回避）。
  - **既定モデルは `@cf/zai-org/glm-5.3`**（2026-11-29 変更）。旧既定 `glm-5.3-flash` は Cloudflare が 2026-11-20 に廃止（changelog 2026-11-05 告知、`kimi-k2.7-code` 等 LLM 16 種を含む 24 モデル。以後 HTTP `410 Gone` / code `5028`）。**既定が廃止されると `--ai cloudflare` が zero-config で必ず失敗する**ので、モデル一覧更新時は `DEFAULT_MODEL` も changelog の廃止告知と突き合わせる。
  - 既知トレードオフ: Bearer token が argv に乗り `ps` で見え得る（ローカル・本人資格情報なので許容。気になれば `-H @-` 方式へ）。提案品質はモデル依存（大きめ instruct モデル推奨）。テキスト生成のみでサーバ側実行はなく、提案は従来どおり Y/n/a/q でゲート。
- **NVIDIA NIM（`nvidia` / `src/ai/nvidia_nim.rs`）は cloudflare と同方式の curl REST native backend**（2026-07 追加、実機検証済み）。OpenAI 互換 `POST https://integrate.api.nvidia.com/v1/chat/completions`、`binary()`="curl"、内部 history（gemini/qwen 同型）、system prompt でツール非使用 + JSON 出力を指示。
  - **認証は環境変数 `NVIDIA_API_KEY`（nvapi-...）のみ**、任意で `NVIDIA_MODEL`。config セクションは `[ai.nvidia-nim]`（OptionLists のみ。呼び出し名 `nvidia` と住み分け — cloudflare の命名規則に準拠）。既定モデルは `nvidia/nemotron-3.5-lightning-30b-a3b`（2026-11 に `meta/llama-3.3-70b-instruct` が公開カタログから消えたため変更）、ピッカー既定は MODEL_DEFAULTS 5 種（2026-11-29 に `nemotron-3.5-bolt-e4b` 追加）、全カタログは `GET /v1/models`（config.toml.example に models_command 例）。
  - **成功判定は `choices[0].message.content` の有無**。cloudflare の `success` フィールドに相当する物が無く、**エラーボディは JSON とは限らない**（認証失敗は `{"status":403,"title":"Forbidden",...}` だが、存在しない model は素のテキスト `404 page not found`）ため、JSON parse 失敗も生ボディごとエラー化する。`max_tokens: 4096` を明示（モデル依存の小さい既定で JSON 応答が切れるのを防ぐ）。
- **Google Antigravity CLI（`antigravity` / `src/ai/antigravity.rs`）は gemini/qwen と同型の system-prompt-only native backend**（2026-08 追加。呼び出し名 `antigravity`、実行ファイルは **`agy`**＝`binary()` で分岐、cursor と同じ enum名≠バイナリ名パターン）。headless は **stream-json 入出力**で prompt を stdin に 1 行 NDJSON 渡し、result イベントの `response` を取り出して `parse_ai_response_lossy` で `{message,commands}` 抽出、内部 history 8 ターン。Gemini CLI の後継（2026、Gemini 系モデル）で `auto_detect_order` は Gemini より先（Codex の直後、2026-12 に入れ替え）。
  - **headless 呼び出し形（agy v1.5.24 実測、2026-12）**: `agy --input-format stream-json --output-format stream-json --disable-slash-commands [--model <m>] [--effort <e>]`（`build_args`）。prompt は引数でなく stdin に 1 行の NDJSON `{"event":"user","message":{"role":"user","content":"<prompt>"}}`（`build_stream_input`。serde_json でエスケープ）。応答は stdout の NDJSON（`init`→`step_update`*→`result`）から最終 `{"event":"result","result":{...}}` を `extract_stream_response` で拾い、`status=="SUCCESS"` なら `response`（全文）を返す。`status=="ERROR"` や result 不在は `error` 本文ごと `AiError::Other` に。golden test: `build_stream_input`/`extract_stream_response`/`args_use_stream_json_and_never_bypass_permissions`。
  - **`-p`/`--print` は使わない**: agy 1.5.24 で `-p`/`--print`/`--prompt` が**引数必須**（prompt を添付する形）に変わり、旧実装の「`-p` を単独フラグにして prompt を stdin」が壊れた（`flag needs an argument: -p` / `-p took "--model" as its prompt`）。stream-json 入力が print モードを含意するので `-p` 自体が不要。ARG_MAX 安全性（stdin 渡し）は stream-json で維持。`--disable-slash-commands` は prompt 内 `/...`・skill の誤展開を防ぐ安全側デフォルト。
  - **model は `--model`、reasoning effort は `--effort none|low|medium|high|xhigh|max` を native 対応**（gemini/qwen と違い effort が効く。EFFORT_DEFAULTS=none/low/medium/high/xhigh/max。`none` は agy v1.6.2 の `--help` 実測で追加を確認、2026-12-22）。**2026-12-18 に Gemini Helium が Antigravity CLI に追加**（全プラン利用可、thinking level は Low/Medium/High(既定)/Extra の 4 段）されたため `gemini-helium` を MODEL_DEFAULTS 先頭に追加した。slug は agy v1.6.2 バイナリ内の文字列（`gemini-helium` と effort 焼込形 `gemini-helium-{low,medium,high,xhigh}`）で確認したのみで、**`agy models`（要 auth）での実測と「素 slug + `--effort`」の受理確認はしていない** best-effort（以下の gemini-4 系 3 ファミリは実測済み）。**`agy models` の実 slug は effort 焼込形（`gemini-4-neon-high` 等）だが、素のファミリ slug（`gemini-4-neon`）+ `--effort` でも agy が受理することを実測確認**。MODEL_DEFAULTS は実測で存在した gemini-4 系 3 ファミリ（neon/carbon/hydrogen）。旧 `gemini-3.1-pro-preview` は `agy models` に無く削除。orchestrator 系・Claude 5.5 も `agy models` にあるが用途特殊のため既定に出さず明示選択に委ねる。注: Carbon は effort が low/medium/high のみで、xhigh/max を選ぶと agy 側がエラー。resume は `agy --continue`（best-effort、履歴があるときだけ提示）。
  - **read-only / plan の permission-layer 強制は headless では未提供**（Antigravity Issue #45。`-p` は非対話ユーザが居ないため write/exec を自動承認しうる。`--sandbox` は shell のみ制限で `write_file` は通り、`--mode plan` は `/plan` prompt 接頭辞で permission 層の deny ではない）。よって**同梱 generic recipe の「read-only 強制必須」ルールは適用せず**、gemini/qwen と同じ system-prompt-only 姿勢で native 化した。**判断根拠（ユーザ合意、2026-08）**: aish の信頼の根幹（サーバ保護）はコマンド承認 UI（Y/n/a/q）で担保され、AI backend の read-only 有無に依存しない。read-only 強制はローカルの AI CLI が承認 UI を迂回してクライアント側で write/exec する余地を塞ぐ defense-in-depth に過ぎず、リモート実行時のサーバ安全性は損なわれない。**`--dangerously-skip-permissions`（auto-approve）は絶対に付けない**（`args_use_stream_json_and_never_bypass_permissions` で固定）。
  - **実測確認済み（agy v1.5.24、2026-12）**: prompt の渡し方（stream-json stdin、上記）、非対話出力フォーマット（stream-json NDJSON の result イベント `response`）、model slug（素のファミリ slug + `--effort` が通る）はいずれも実機で確認した。config は `[ai.antigravity]`（extra_args + models/efforts）。
- **xAI Grok CLI（`grok` / `src/ai/grok.rs`）は Antigravity と同型の system-prompt-only native backend**（2026-08 追加。呼び出し名 = 実行ファイル名 `grok`）。lossy 抽出、内部 history 8 ターン。model は `-m`。
  - **公式 xAI CLI `grok` v1.0.25（"Grok Build TUI"、grok.com ログイン）で実測し実装を修正（2026-09）**。当初は未検証で `grok -p` に prompt を stdin で流す実装だったが、**公式 `-p/--single <PROMPT>` は PROMPT を引数値として要求し stdin を読まない**ため全リクエストが `error: a value is required for '--single'` で失敗していた。修正: **Unix は `grok --prompt-file /dev/stdin`（stdin をファイル経由で読ませる＝複数行/ARG_MAX 安全）、Windows は `/dev/stdin` が無いので `grok -p <prompt>` 引数**（send() で cfg 分岐、`build_args` は model/effort/extra のみの純関数に分離）。
  - **reasoning effort は実在する**（当初「フラグ無し・保存のみ」は誤り）。`--reasoning-effort`（別名 `--effort`、値 `low/medium/high/xhigh`。無効値はエラー）を send で付与。`EFFORT_DEFAULTS` を追加。
  - **model 一覧は `grok models` サブコマンドをパースして動的取得**（`parse_grok_models` 純関数＝`*`/`-` マーカー行の先頭トークンだけ採り、`You are logged in…`/`Default model:`/`Available models:` ヘッダや `(default)` 注記を落とす。ピッカーを開く時だけローカル実行、要 auth）。未ログイン/取得失敗/空は `MODEL_DEFAULTS`（`grok-4.6`/`grok-4.5`、grok.com で実在確認した best-effort スナップショット）に fallback。config の static list / ユーザ `models_command` は従来通り最優先。
  - **構造化出力（`--json-schema`）を採用（2026-09）**。当初は gemini/qwen と同じ lossy 抽出だったが、公式 CLI が claude 同様 `--json-schema`（`--output-format json` を含意）で出力を schema 準拠に強制できると実測。**claude と同一の `AI_RESPONSE_SCHEMA`（`common.rs` に集約し両者で共有 = schema description の毎ターンルールが二重管理にならない）を渡す**。grok の封筒は `{ "text": "<schema 準拠 JSON 文字列>", "stopReason":…, "usage":… }` で、`parse_grok_response` が `text` を取り出し `AiResponse` にパース。**grok は従来 lossy backend だったので hard error にせず段階フォールバック**（text→AiResponse / text を lossy / 封筒直下 / stdout 全体を lossy）。system prompt（`build_system_prompt`）は read-only posture のツール禁止指示に必須なので据え置き（schema と同形の JSON 指示なので矛盾しない）。
  - resume は CLI に `-r/--resume`・`-c/--continue` が存在するが**使わず内部 history で代替**（backend 横断の統一方針。`resume_command` は None のまま）。**この CLI は `--permission-mode plan`/`--sandbox`/`--deny` で read-only 強制も可能だが、native は system-prompt-only 許容の既存合意（下記）に従い採用しない**（plan モードは headless でハングせず書き込みを実弾拒否することは実測済み。将来 read-only 強化する場合の候補）。
  - read-only 非強制の姿勢・`--always-approve` 禁止は Antigravity と同じ理由（上記）。**`grok` はコミュニティ製 `@vibe-kit/grok-cli`（npm、別ツール、read-only モード無し）とバイナリ名が衝突しうる**ため `auto_detect_order` からは除外し（誤検出防止）、明示 `--ai grok` 指定に限定。ユーザには `which -a grok` で公式 CLI か確認を促す。config は `[ai.grok]`（extra_args + models）。以前は `config.toml.example` のコメントアウト generic recipe 例だったが native 化に伴い削除（`[ai.grok]` を参照）。
- **claude headless の失敗 stderr は `[claude-code:<tag>] {json}` マーカーを含む**（例: `[claude-code:unrecognized_model] {"model":"Opus 5","query_source":"sdk"}`）。aish が `--model` を渡していなくても `~/.claude/settings.json` の `"model"` に表示名（"Opus 5" 等）が保存されていると headless (query_source=sdk) は slug 解決できず失敗する — 対話 UI とは解決経路が違う（2026-08 実障害。「limit では」と誤解された）。`conversation::format_ai_error` が `claude_error_tag`（純関数。tag は英数字+`_` のみ受理し引用文での誤検出を防ぐ）で抽出し、`Claude Error: <tag>` 見出し + stderr 原文 + `claude_error_hint` の種類別ヒント（`model` 系 → `/model`・settings.json 確認 / `auth`・`login`・`oauth`・`api_key`・`credential`・`billing` 系 → 再ログイン / `limit`・`quota`・`overloaded` 系 → limit 待ち）で表示。**未知 tag はヒント無しで原文のみ**（的外れな誘導をしない）。マーカー無しのエラーは従来の汎用文言（login or usage limit）を維持。いずれも golden test 対象。
- **claude headless は認証系の失敗理由を stderr でなく stdout の結果 JSON に出す**（`-p --output-format json`、exit 1・stderr 空・`"is_error":true`。実測 2026-12: 未ログイン = `"result":"Not logged in · Please run /login"` + `"api_error":"no_credential"`、ログイン期限切れ = `"result":"Failed to authenticate: this login reached its time limit and cannot be renewed. Run `claude auth login` to sign in again, ..."`（こちらは `api_error` フィールド無し））。従来は非ゼロ終了で stdout を捨てて stderr だけ表示していたため、`[claude] AI CLI failed:` の後ろが空 + 汎用文言だけになり原因が分からなかった（2026-12 実障害。WSL2 でログイン期限切れ → ユーザが aish で `/login` を試して同じ表示）。対策: `AiError::NonZeroExit` に `stdout` を持たせ（Display は stderr のみで不変）、claude backend が **stderr 空のときだけ** `cli_error_result`（純関数: `is_error` が true かつ `result` が非空文字列のときその文面）で `AiError::CliReported` に読み替える。`format_ai_error` は `CliReported` を `[claude] AI CLI failed: <result>` とだけ表示し、**汎用文言は足さない**（文面が原因と対処を既に含む。`api_error` は期限切れで欠落するので分岐に使わない）。`result` は JSON 文字列を復号した物なので行ごとに `visualize_control_line` で caret 可視化する。**stderr が非空の失敗は従来経路のまま**（不正モデルは stderr にマーカー・stdout に別の `result` が同時に出ることを実測。マーカー経路の種類別ヒント / `backend_name_confusion_hint` を壊さないため stdout を混ぜない）。exit 0 の応答（`/login isn't available in this environment.` 等、`is_error:false`）は対象外で従来どおり message 表示。なお aish の `/login` は slash command でなく通常プロンプトとして AI に送られる（未知の `/xxx` は素通し = `main::try_handle_slash_command`）。**そのため未ログイン時の文面 `Please run /login` は aish 利用者を「aish プロンプトで `/login` を打つ」方向へ誤誘導する**（今回の実障害の入力そのもの）ので、`CliReported` の文面が `/login` に言及しているときだけ補足 `LOGIN_COMMAND_HINT`（英語固定 `/login does not work at the aish prompt. Run `claude` in a local terminal and log in there.`）を次行に添える（claude backend 限定）。「local terminal」としているのは、SSH 接続中はシェルプロンプトが接続先サーバで、そこで `claude` を起動しても無意味なため（claude はクライアント側で動く）。判定 `mentions_login_command` は純関数で、直前が「先頭 / 空白 / 引用符・括弧」・直後が「末尾 / 英数字・`/`・`-`・`_` 以外」の `/login` だけを拾う（`https://…/login` の URL、`/login-status` 等の別コマンド、`claude auth login` は対象外 = 期限切れの文面は対処が既に正しいので補足しない）。golden test 対象。
  - **backend 名取り違えヒント（`backend_name_confusion_hint`、2026-09）**: `aish --model grok` のように **backend 名を `--model` に渡す**と、backend は既定 claude のままモデル名だけ `grok` になり claude が `unrecognized_model` を返す（`--ai` と `--model` の混同。実ユーザが遭遇）。対策として model エラー本文の `{"model":"<v>"}` を parse し、`<v>` が `BackendKind::all_native()` の名前と一致（大小無視）したら見出し・種類別ヒントに加えて `Hint: "<v>" is an AI backend name, not a model. Use \`aish --ai <v>\` instead of \`--model <v>\`.` を追記する純関数。**generic backend 名（opencode 等）は registry init 前で列挙できないため native 名のみ対象**。golden test `backend_name_confusion_hint_detects_model_as_backend`。

### 15.11 セルフアップデート 2 チャネル

- **`--update` は `--stable`（既定）= `/releases/latest`（prerelease 除外の最新）/ `--prerelease` = `/releases` 先頭 `[0]`（prerelease 含む絶対最新）**（`src/update.rs` の `UpdateChannel`）。命名の罠: GitHub API では「安定版」側が "latest" を含むエンドポイントなので、ユーザ向け flag はあえて `--prerelease`（`--latest` だと逆に見える）。**この向きを逆にしない**。
- チャネル区別は `release.yml` の `prerelease: ${{ contains(tag, '-') }}` 依存（prerelease=true は `Latest` バッジが付かず `/releases/latest` から除外）。**prerelease リリース時は Cargo.toml の `version` にも識別子を含める**（`0.9.0-rc.1`）。タグだけ `-rc.1` だと `latest == current` 比較が一致せず常に「更新あり」と誤判定。target 解決 / DL / SHA256 / 置換はチャネル非依存。
- **更新バイナリの tmp はインストール先（`current_exe()` の親）に置き `rename()` で原子置換。`/tmp` 経由 + copy fallback にしない**。過去バグ: `/tmp` は別 FS のため `rename()` が EXDEV → copy fallback が実行中バイナリの inode へ直接書き込み `Text file busy`(ETXTBSY) で死んだ。`rename()` は同一 FS ならエントリ差し替えだけで旧 inode に触れず、実行中でも必ず成功する。tmp 名は `.aish-update-{pid}`（エラー時 `remove_file` クリーンアップ）。

### 15.12 `/model` `/effort` 対話ピッカー

- **`ui::show_picker` は confirm と同型: main スレッドが fd0 を直接読む同期ブロッキング関数**。`/model` `/effort` は main loop の `AiPrompt` arm 内（入力スレッドが `rearm_on_drop` guard で parked 中）で処理するので、`InputEvent`/`InputRequest` チャネル経由にしない。**termios は触らない**（raw はセッション維持）。stdout 専用で PTY に書かない。表示中は同スレッドが drain しないので PTY の上書きは起きず、専用抑制フラグも不要。
- **描画モデル**: 先に `\n`×`total_lines` で領域確保（最下行なら scroll を先に発生）→ `\x1b[<total_lines>A` で原点へ。`render_picker` は原点開始・**最終行末で止まる**（末尾改行を出さない = 予約超え scroll を起こさない）。再描画は `picker_move_to_origin`（`\x1b[<L-1>A\r`）。終了時は原点 + `\x1b[0J` 消去（後続の `print_slash_result` が原点から出す）。**DECSTBM 不使用**（minibuffer と同じ理由）。長い候補は簡易ビューポート（可視 = 端末高 − 2）。
- **`/ai` 引数なしも同じピッカーを使う（2026-11）**: 候補は `main::ai_picker_kinds`（`all_native()` → `all_generics()` を `AI_PICKER_PRIORITY` = claude → codex → antigravity → gemini → opencode の順で先頭に寄せ、残りは `--list-providers` と同順。並べ替えは純関数 `prioritize_by_name`、優先名が候補に無ければ飛ばす）、現 backend を初期選択、取消は `ai: (unchanged)`。**この並びは `/ai` ピッカーだけ**で、`--list-providers` の表示順と自動検出順（`auto_detect_order`）は変えていない（2026-12 ユーザ指示。Gemini CLI は 2026-06-18 に個人向け提供が終了し Antigravity CLI へ移行したため antigravity を上に置くが、有料 API キー / 企業ライセンスでは使えるので gemini も候補に残す）。**候補はインストール有無で絞らない**（全候補の `--version` 実行は Node 製 CLI が多く秒単位で遅いため。確認は選択後の 1 件だけ = `/ai <NAME>` と同じ経路で、未インストールなら従来のエラー文言）。`(default)` 疑似エントリは無い（backend にクリアの概念が無い）。
- **キー**: ↑↓=移動（クランプ、wrap なし）、Home/End=端、Enter=確定、**Esc / Ctrl+C / Ctrl+D=取消**（confirm と揃える）。他は無視。**ナビは純関数 `picker_step` に分離し golden test**（`picker_step_navigation`）。
- **候補解決**: trait `available_models` / `available_efforts` → `common::resolve_option_list`。優先順位・実行シェル・失敗時挙動は §11.4。取得コマンドは**ピッカーを開く時だけローカル実行**（起動時に走らせない。サーバ書き込み・承認フローと無関係）。
- **model 組み込み既定（`MODEL_DEFAULTS`、§11.4）**: 動的取得は断念して静的リストを同梱（codex/copilot/cursor/gemini/qwen いずれも「stdout 1 行 1 モデル」の非対話一覧コマンドを持たない。copilot は未解決 Issue #700。**claude も同様で `--list-models` 相当が無い** — `--model` help は `fable`/`opus`/`sonnet` 等のエイリアスか `claude-fable-5` 等の正式名を渡せと言うだけ）。best-effort で**更新にはリリースが必要**。ユーザは `[ai.<backend>].models` で上書き可。**陳腐化対策として、CLI 側に「最新へ解決するエイリアス」がある backend は先頭にそれを並べる**（2026-08 導入）。適用状況:
  - **claude**: 先頭に `default`/`opus`/`sonnet`/`haiku`/`fable`（claude が常に最新世代へ解決）。後半は `claude-opus-5-6` 等の best-effort スナップショット（現行世代 4 種 + 1 つ前の世代）。
  - **copilot**: 先頭の `auto` が「copilot が最適なモデルを自動選択」= 実質エイリアス（**2026-12 採用**）。根拠は公式 CLI リファレンス（`--model=MODEL … Pass auto as the value to let Copilot pick the best available model automatically`）と copilot-cli changelog（「Prompt mode now honors managed Auto model selection for -p and piped stdin runs」）。以前は「headless での `--model auto` 可否が未実測」として見送っていたが、公式ドキュメントに明記されたため採用した。**copilot 未インストールのため実機では未検証**（誤りの実害は CLI 起動エラー程度、`(default)` エントリで回避可能）。後半は best-effort スナップショット。
  - **grok**: **`grok models` の動的取得を既定にしたのでスナップショット陳腐化の影響は最小（2026-09）**。`available_models` は要 auth の `grok models` を実行して実在モデルをパースし、未ログイン/失敗時のみ `MODEL_DEFAULTS` に fallback（§15.10）。**エイリアスは撤回済み（2026-08）**: xAI の `<name>-latest` は modelname 単位でしか解決せず、`grok-4.5`/`grok-4.6` への改番で `grok-4-latest` が陳腐化回避に効かなくなったため。`MODEL_DEFAULTS` は fallback 専用に絞り、実在確認できた `grok-4.6`/`grok-4.5` の 2 種のみに縮小（旧 `grok-4.3`/`grok-4.20-0309-reasoning`/`grok-build-0.1` は当該アカウントの `grok models` に出ないため除去。更新はリリース対象だが動的取得が主）。
  - **cursor**: 先頭の `auto` が「cursor が最新を自動選択」= 実質エイリアスなので既に非陳腐化。**なお 2026-08 版 `cursor-agent` は `cursor-agent models`（一覧取得サブコマンド）を持つが要 auth かつ出力形式未実測**のため組み込みの自動取得（`available_models` の取得コマンド）には採用せず、`config.toml.example` の `models_command` コメント例として提示するに留める（実測後に組み込み化を検討）。slug は dash 形式（`--help` 実例 `claude-opus-4-8`）。composer-2.5 は要実測。
  - **qwen**: `qwen3-coder-plus`/`flash` が Alibaba のローリング tier 名 = 実質エイリアス（追加対応不要）。
  - **codex / gemini / antigravity / cloudflare / nvidia**: **最新解決エイリアスが存在しない**（codex は公式推奨が「model 未指定＝CLI の現行 default に任せる」＝ピッカーの `(default)` 疑似エントリで代替。2026-08-31 に `gpt-5.4`/`gpt-5.4-mini` が Codex から廃止されたためスナップショットを 5.6 系へ更新済み。gemini の `-latest` は experimental で本番非推奨のため既定にしない。copilot は 2026-12 に `auto` をエイリアスとして採用済み（上の copilot 項。以下の copilot に関する記述は後半スナップショットの更新履歴）。REST 2 種はモデル ID をそのまま API へ渡すのでエイリアス概念なし）。よってこれらの `MODEL_DEFAULTS` は best-effort スナップショットで、陳腐化回避は `(default)` エントリ / `models_command`（REST は `GET /v1/models`）/ リリース更新に委ねる。**cloudflare の `DEFAULT_MODEL` は旧既定 `@cf/meta/llama-3.1-8b-instruct` が Cloudflare で Deprecated になったため `@cf/zai-org/glm-4.7-flash` へ更新**（2026-08）、**さらに 2026-09 に GLM-5.3 系へ更新し `DEFAULT_MODEL` を `@cf/zai-org/glm-5.3-flash` へ（glm-4.7-flash は Deprecated ではないが上位版に置換）**。**codex の reasoning effort は 2026-09 に `xhigh` を追加**（`minimal/low/medium/high/xhigh`。非レイテンシ重視の高品質タスク向け）。**copilot の `MODEL_DEFAULTS` は changelog 未確認だった `gpt-5.6-terra`/`gpt-5.5` を確認済みの `gpt-5.6` に統一**（2026-09）。**gemini/antigravity は `gemini-3.8-flash`（2026-09-02 GA）を先頭に更新**。**nvidia は 2026-09 時点も nemotron slug 据え置き**（第三者最新モデル（deepseek-v4/kimi 等）は "Public API Endpoints" 権限が無いアカウントで 404/hang しうるため既定に採用しない）。**2026-11 スナップショット更新**: claude は `claude-fable-5-2/opus-5-5/sonnet-5-5/haiku-5-5` を追加し 4.x 系を除去、codex は `gpt-6.2-sol/astra` + `gpt-6.1-sol/terra` へ更新（gpt-5.5 は 2026-10-14 廃止）し effort に `max`/`ultra` を追加（codex-cli 0.160.0 バイナリの enum で確認、model 依存）、gemini は `gemini-3.7-flash`→`gemini-3.6-flash`（API docs の Stable 一覧準拠）、antigravity は Gemini 4 (`gemini-4-argon`/`gemini-4-hydrogen`) を先頭に置き effort を `low..max` の 5 段へ、copilot は Opus 5 を除き `claude-sonnet-5.5/haiku-5.5`・`gpt-6.2-sol` へ、cursor は配布物 (2026.11.19) で `claude-sonnet-5-5` slug を確認して追加し gpt-6 系（Cursor 未提供）を `gpt-5.6-sol` に戻し、qwen は `qwen3.8-max`（Coding Plan 向け）を追加、grok は `grok-4.7` を先頭に追加、cloudflare は `deepseek-v4.1-flash-1017`/`qwen3.8-27b`/`kimi-k2.7-code` を追加、**nvidia は公開 `GET /v1/models` から `meta/llama-3.3-70b-instruct`・`llama-3.3-nemotron-super-49b-v1.5`・`nemotron-3-super-120b-a12b` が消えたため `DEFAULT_MODEL` を `nvidia/nemotron-3.5-lightning-30b-a3b` に変更し一覧を nemotron 4 種（lightning/super-vl/ultra/nano-omni）に総入れ替え**。copilot/antigravity の slug はバイナリ実行検証ができず（ダウンロード済みバイナリの実行が本セッションで許可されなかった）ドキュメント準拠の best-effort のまま。**2026-12-22 スナップショット更新**（認証が要る `agy models` / `grok models` / `cursor-agent models` は実行せず、配布物の文字列・同梱カタログ・公開ドキュメント・公開 API だけで確認）: claude は `claude-opus-5-6`/`claude-sonnet-5-6` を追加し `claude-opus-5`/`claude-fable-5-1` を除去（platform.claude.com の models overview + claude 2.1.355 バイナリ内 slug。effort は `--help` 実測で変更なし）、codex は `gpt-6.3-astra`（要 Codex CLI 0.177.0+）を先頭に追加して `gpt-6-sol` も載せ、並びを同梱カタログの priority 順に揃え、effort から `minimal` を外して `persistent`（gpt-6.3-astra のみ）を追加（codex-cli 0.179.0 バイナリ同梱モデルカタログの `visibility`/`supported_reasoning_levels`）、copilot は `auto` を先頭に置き Opus 5.6 / Sonnet 5.6 / Fable 5.2 / GPT-6.3 Astra / Gemini 4 Neon へ更新（Gemini 3.8 Flash は 2026-12-14 に Copilot から廃止。github/docs の supported-models データ準拠、slug は表示名からの組み立て）、cursor は `grok-4.7`・`claude-opus-5-6`・`claude-sonnet-5-6`・`gpt-6.3-astra`・`gpt-6.2-sol`・`gemini-4-carbon` へ更新（**Cursor の docs は docs.grok.com＝Grok Build 配下へ移設済み**で、各モデルページの `Model ID:` 行に準拠。cursor-agent 2026.12.15 配布物は一覧をサーバ取得するためバイナリでは裏取り不可）、antigravity は `gemini-helium` を追加し effort に `none` を追加（§15.10）、qwen は `qwen3.7-max`（qwen-code 0.31.0 の `MAINLINE_CODER_MODEL`）と `qwen3.8-flash` を追加、cloudflare は `deepseek-v4.1-flash-1017` を `-1214`（2026-12-14 公開、1017 は 2026-12-28 に 1214 へ自動エイリアス）へ差し替え、**gemini（gemini-cli 0.74.1 同梱定義）・grok（docs.grok.com、最新は引き続き grok-4.7）・nvidia（公開 `GET /v1/models` で 5 種現存）は変更なし**。**未対応の注意点（次回の実機検証対象）**: xAI が旧 Grok CLI と Cursor の `agent` CLI を統合した「新 Grok Build CLI」を公開している（`grok update --channel unified` / `cursor-agent update --channel grok` で移行、headless は `-p, --single <PROMPT>`・`-m`・`--effort`・`--output-format plain|json|streaming-json`）。aish の grok backend（`--prompt-file`・`--reasoning-effort`・`--json-schema`）と cursor backend（`cursor-agent`）は旧 CLI のフラグ前提のままで、新 CLI での動作は未検証。
- **`/model` `/effort` ハンドラ（`run_option_picker`）は常に `Some(...)` を返す**（None だと通常 AI プロンプト扱いになる）。引数なし=候補解決 → 空なら hint / 非空ならピッカー（末尾に `(default)` 疑似エントリ = 選べばクリア）、`-`/`clear`=クリア、その他=**検証せず set**（一覧外の値も許可）。取消時は変更しない。

### 15.13 Windows ネイティブ対応（platform 層 / term）

- **アーキテクチャ**: 低レベル端末操作（raw mode 設定/復元・poll 付き 1byte 読み・端末サイズ・DSR・リサイズ検出・Ctrl+C 検出・PID 生存確認・TZ オフセット）を `src/term/`（mod.rs + unix.rs + windows.rs）に集約（2026-07）。ui.rs は `pub use crate::term::{...}` で従来名を維持し、confirm/picker/minibuffer/passthrough は `input::StdinSource`（unix=`Fd0Source` / windows=`ConsoleSource` の型エイリアス）経由で cfg フリー化した。**term/unix.rs は ui.rs/main.rs/ai/common.rs からの純移動で、termios フラグ・poll timeout・DSR 80ms/10ms・EINTR 処理は 1 バイトも変えていない**（golden test 210 件の無変更通過で担保）。旧 Windows フォールバック（`read_line_cooked` / `read_confirm_key_cooked` / `show_picker_cooked` / `InputEvent::Line`）は本実装に置き換えて撤去（死蔵コード防止。非コンソール環境は `term::console_ok()` が起動時に拒否）。
- **Windows コンソールモード**（`save_terminal_settings`）: stdin は `ENABLE_LINE_INPUT|ECHO_INPUT|PROCESSED_INPUT|QUICK_EDIT_MODE|MOUSE_INPUT` を落とし `ENABLE_VIRTUAL_TERMINAL_INPUT|WINDOW_INPUT|EXTENDED_FLAGS` を立てる。PROCESSED off で **Ctrl+C が生 0x03** になり Unix と同一経路（confirm キャンセル・実行中転送・`check_stdin_cancel`）で動く。**ただしこれは素の conhost 限定**: Windows Terminal + PSReadLine の win32-input-mode 下では Ctrl+C も他キー同様マルチバイトシーケンスで届くため、`check_stdin_cancel`/実行中転送の Ctrl+C 検出は `input::bytes_contain_ctrl_c` を介す必要がある（詳細は本節後半の落とし穴参照）。**`ENABLE_MOUSE_INPUT` を明示的に落とすのが重要**: 既定コンソールモードには通常マウス入力が立っており、`QUICK_EDIT_MODE` を off にしただけではマウスイベントがアプリへ配送され続ける。しかも `ENABLE_VIRTUAL_TERMINAL_INPUT` 有効下ではマウス移動が **VK=0 の KEY_EVENT レコード（VT マウスシーケンス `\x1b[<...M`）** として届くため、pump の KEY_EVENT アームで `unit != 0` のバイト列がそのまま入力キューへ **injection** され（マウス操作で偽入力が混入）、`AISH_DEBUG_KEYS` ダンプが埋め尽くされ、`WaitForSingleObject` がマウス毎にシグナルして `read_stdin_byte` ループが空回りする。aish はマウスを一切使わない（Unix でも `ESC[?1000h` 等を出さずマウスが来ない）ので、その挙動に揃えてマウス入力自体を無効化する（`_ => {}` の MOUSE 破棄は保険として残す）。stdout は `ENABLE_VIRTUAL_TERMINAL_PROCESSING` のみ追加し、**`DISABLE_NEWLINE_AUTO_RETURN` は設定しない**（aish は `writeln!` の `\n`→CRLF 端末変換に依存 = Unix の OPOST 不可触と同義）。CP は入出力とも 65001 (UTF-8)。元モード/CP は OnceLock 保存で終了時復元。
- **入力ポンプ**（term/windows.rs）: `WaitForSingleObject` + `GetNumberOfConsoleInputEvents` + `ReadConsoleInputW` の 1 本に統一。ReadFile/ReadConsoleW は使わない（コンソールハンドルの Wait は key-up・マウス・フォーカスでもシグナルが立つため「Wait→record 読み→フィルタ→空なら再 Wait」のループが必須。ReadFile はコードページ依存で非 ASCII が壊れる既知問題）。KEY_EVENT の UTF-16 `uChar` をサロゲート処理付きで UTF-8 化し `wRepeatCount` 回キューへ。**Ctrl+/（aish のエントリキー）は経路によって `uChar` が揺れる — native conhost=0x1f / 一部 VT 端末=0 / RDP・Remmina 等のレイアウト変換=0x2f（実測: KVM+Windows 11 ゲストへ Remmina(RDP) 接続で Ctrl+/ を押すと `/` がそのまま入力された。他 Ctrl 系（Ctrl+C/Ctrl+L）は届くのに OEM キーだけスキャンコード変換でズレる）。そのため `if unit==0` ガードより前で、`ctrl` 押下下に **`wVirtualKeyCode==VK_OEM_2(0xBF)` または `uChar ∈ {0x1f, 0x2f}`** を 0x1f に正規化する**（エントリキーの生命線。Shift は見ないので Ctrl+Shift+/=Ctrl+? も同経路で拾う。`dwControlKeyState` に CTRL が立つ前提 = 立たない環境は Remmina 側キーボード設定の問題）。**VK だけでなく uChar でも拾うのは、`ENABLE_VIRTUAL_TERMINAL_INPUT` 有効下では KEY_EVENT が VK=0・uChar のみで届くことがあり、その uChar が US では 0x1f、JIS 実機では `/`=0x2f になる（VK_OEM_2 条件だけだと JIS の Ctrl+/ を取りこぼす。2026-07 実測: `[Console]::ReadKey` は VT モード OFF なので `Oem2+Control` に見えるが、VT モード ON の aish 実受信は別物だった）**ため。**受信不明時は `AISH_DEBUG_KEYS=1` で pump が生 KEY_EVENT(`vk`/`char`/`ctrl`)を stderr にダンプ**（既定無効、`debug_keys_enabled()` で env を 1 度キャッシュ）。**ただし Windows Terminal + PowerShell では PSReadLine が win32-input-mode を有効化し、キーが KEY_EVENT でなく `ESC[Vk;Sc;Uc;Kd;Cs;Rc_` のバイト列で届く（pump ダンプは全行 `vk=0 ctrl=0` になり、この pump 正規化では Ctrl+/ を拾えない）。その経路は `input.rs` の `classify_win32_input_mode` がデコードする（§ 15.1 参照）。この pump 正規化は win32-input-mode 非対応の素の conhost 用に残す（両経路が共存）。** `WINDOW_BUFFER_SIZE_EVENT` → `record_resize()`（SIGWINCH 代替。`check_and_clear_resize` はイベント + サイズ差分ポーリングの OR で取りこぼしを保険）。
- **kill_line / refresh_prompt**（pty_handler.rs）: Windows は `0x01,0x0b` でなく **ESC(0x1b)** を送る。PSReadLine の Windows edit mode では Ctrl+A=SelectAll 等で kill-line にならず、**打ちかけ未消去のまま改行 = 未承認 submit（信頼の根幹違反）** になり得るため。ESC は cmd.exe / PSReadLine 共通の入力行クリア。バイト列は `KILL_LINE_BYTES` 定数として pty_handler.rs 内に維持（リテラルを外に出さないルール続行）。**落とし穴（2026-07 実機報告 + `AISH_DEBUG_PTY` ログで確認）**: `confirm_and_execute`（conversation.rs）が最初の AI 提案コマンド実行直前に送っていた `kill_line()` の単独 ESC の**直後にコマンド文字列を送信すると**、コマンドが `[` で始まり 2 文字目が CSI の終端バイトとして解釈できる場合（`[System.Environment]::OSVersion.Version` の `[S` = `ESC` `[` `S` = SU=Scroll Up 等）、PowerShell 側の VT 入力パーサが `ESC`+続く数バイトを**完成した CSI シーケンスとして即座に消費**してしまい、**承認したコマンド文字列の先頭 1-2 文字が欠落したまま実行される**（実測: `[System.Environment]::...` → `ystem.Environment]::...` が実行され `CommandNotFoundException`）。ユーザが画面で承認した文字列と実際に PowerShell が解釈する文字列が食い違う trust 上の問題。**当初 `kill_line()` 送信後に 150ms 待ってから送る対策を試したが効果が無かった**（実機再現ログで確認）: `ESC[S` は待っても待たなくても届いた瞬間に完成した合法シーケンスとして解釈される（曖昧さ解消のタイムアウトが要る半端なシーケンスではない）ため、遅延では原理的に直らない。**正しい対策**: 単独 `kill_line()` でなく `refresh_prompt()`（ESC + Enter バイト）を使う。Enter バイトは CSI の継続バイトになり得ないため、ESC の直後に挟むと ESC はそこで打ち切られて単独キー扱いになり、後続のコマンド文字列は新しい行から送られるので `[` が衝突しない。Unix は kill_line が `0x01,0x0b` でこの衝突自体が起きないが、分岐を増やさず両 OS で同じ `refresh_prompt()` を使う（**Enter バイト自体は Unix=`\n` / Windows=`\r` で異なる。理由は次項参照**）。
- **落とし穴（2026-07 実機報告 + `portable_pty` での直接検証で確認）: Windows で bare `\n` は Enter として機能せず PSReadLine が `>> ` 継続プロンプトのまま固まる**。`refresh_prompt()`/`send_approved_command()` は元々 Enter に `\n`(LF) を使っていたが、Windows Terminal + PSReadLine (win32-input-mode) 環境では **`\n` 単体を送ると「行確定 (Enter)」でなく「複数行入力の改行」として扱われ、`PS ...>` でなく `>> ` の継続プロンプトが表示されたまま次の入力を待ち続ける**（ユーザ報告: AI応答をCtrl+Cでキャンセルした後 `refresh_prompt()` を呼んでも自動でプロンプトが戻らず、手動で Enter を押すまで固まる）。`AISH_DEBUG_PTY` 越しの再現ログだけでは PTY 側で何が起きているか切り分けにくかったため、`portable_pty` で PowerShell を直接起動し `kill_line()`→Enter 相当のバイトだけを送る最小再現プログラムを作って検証した: **`\n` 単体（空行でもコマンド文字列付きでも）は `>> ` のまま何秒待っても自然には解消しない**一方、**`\r`(CR) を送ると即座に `PS ...>` へ戻り、コマンド文字列 + `\r` も即座に実行される**（実機の対話セッションでは `send_approved_command` の `\n` 終端コマンドがなぜか実行されていたが、その正確なメカニズムは特定できていない — おそらく後続のコマンド確認フローや PTY 出力ドレインのタイミングに依存した偶発的な回復であり、頼るべきではない）。**対策**: `pty_handler.rs` に `ENTER_BYTE` 定数（Windows=`\r` / Unix=`\n`、`KILL_LINE_BYTES` と同じ `cfg!(windows)` パターン）を追加し、`refresh_prompt()` と `send_approved_command()` の両方をこれに統一した。Unix の `\n` は元々問題なく動いていたため変更しない。
- **落とし穴（2026-07 実機報告 + `AISH_DEBUG_KEYS` ログで確認）: Thinking 中 / コマンド実行中の Ctrl+C が win32-input-mode 下で無反応になる**。`ai/common.rs` の `run_cli_capture_stdout`（AI CLI 応答待ち）と `conversation.rs` の `wait_for_command_completion`（コマンド完了待ち）は、どちらも Ctrl+C 検出を素の `byte == 0x03` 比較（`check_stdin_cancel` / `stdin_bytes.contains(&0x03)`）に頼っていた。Windows Terminal + PSReadLine の win32-input-mode が有効な間（§ 15.1 参照、`\e[?9001h` を子シェルが送った時点でセッション全体が対象になる）、Ctrl+C は生の `0x03` でなく `ESC[67;46;3;1;8;1_`（Vk=67='C', Uc=3, Cs に LEFT_CTRL）のようなマルチバイトシーケンスで届くため、素の比較では一致せず**キー入力自体は `AISH_DEBUG_KEYS` の pump ダンプに残るのに Ctrl+C として検出されない**（実測: 1 セッション中 1988 件のキーイベントすべてで `ctrl=0x00000000`、つまり全キーが win32-input-mode 経由で ctrl フラグがネイティブ `dwControlKeyState` でなくシーケンス内の数値パラメータに埋まっていた）。コマンド実行中の Ctrl+C が「見た目は効いている」ように見えるのは、aish がバイト列を素通しで PTY へ転送し、**PowerShell 側の conpty がそのシーケンスを自前でデコードして Ctrl+C として処理している**ためであり、aish 自身の `interrupted` フラグ（follow-up 抑制の判定に使う）は実際には立っていなかった。**対策**: `input.rs` に `bytes_contain_ctrl_c(&[u8]) -> bool` を追加し、`next_event`（win32-input-mode デコード込みの唯一のデコーダ）にバッファを再生させて `Tok::Ctrl(0x03)` の有無で判定する。`check_stdin_cancel`（term/windows.rs）と `wait_for_command_completion` の `interrupted` 判定の両方をこれに置き換えた。Unix は元々 `Tok` 相当のデコード不要 (`next_event` の `b if b < 0x20 => Ctrl(b)` がそのまま同じ結果になる) なので挙動は変わらない。
- **ConPTY の内部仮想スクリーンと実端末のズレによる表示崩れ → ConPTY 再同期（`conpty_sync`）で解決（2026-08、詳細は § 15.14）**。aish は AI メッセージ/提案コマンド/`Exec?` 確認行を PTY を経由せず直接 stdout に書く設計だが、Windows ConPTY は子プロセス (PowerShell) 向けに実端末とは別の内部仮想スクリーンバッファを保持しており、**aish が直接書いた分だけ実画面がスクロールしても ConPTY はそれを一切知らない**。その状態で PSReadLine のコマンドエコー再描画（絶対座標 CUP）や打ちかけ消去（`\x1b[行;列H\x1b[nX`）が届くと、ずれた行に描画され aish の出力（AI 応答等）を上書きする。2026-07 時点では「根本修正には自前の画面モデルが必要」として見送っていたが、2026-08 に**境目での再同期方式**（aish が描いた行を anchor 行より上へ退避して cursor を ConPTY モデルに合わせ直す）で解決した。残存する劣化モード: 端末リサイズ / `cls` 等で ConPTY が全面再描画すると、画面上に見えている aish 出力は上書きされる（scrollback 分は残る）。
- **落とし穴（2026-08 実測、`portable_pty` プローブで確定。同月に根因を更新）: 子 ConPTY への合成キー（kill_line の ESC / refresh_prompt・空 Enter 注入の Enter）は「素のバイト」では確実に届かない**。当初は「ESC と `\r` が 1 バーストで届くと Alt+Enter に解釈される」race として 50ms 分離で対処したが（probe 実測: 分離で `\r\nPS...>` 再表示が安定 / 1 write の `\x1b\r` は何も出ない）、その後さらに **パススルーが win32-input-mode のキーイベント列を 1 つでも子 ConPTY に転送すると、以後は素の単独 ESC / 単独 `\r` がタイミングに関係なく全て無視される**ことが判明した（probe 実測: 確認キー 'y' の key-up `\x1b[89;21;121;0;0;1_` の転送有無だけで再現/消失。down+up ペアでも同様に毒になる。テキスト + 末尾 `\r` のコマンド送信は影響を受けない）。aish では `read_confirm_key` が 'y'/'A' の key-down を消費した後、対応する key-up が `wait_for_command_completion` の生 stdin 転送で必ず PTY へ流れるため、**2 回目以降の refresh_prompt が全て空振り → ConPTY モデルのプロンプト行が進まず、次のコマンドエコー（絶対座標 CUP）が実画面のプロンプトの 1 行上の空行に「` > コマンド`」だけ浮いて描かれる 1 行ズレ**（2026-08 ユーザ報告の実体）になっていた。**対策**: 子が `\x1b[?9001h`（win32-input-mode）を要求した後は、aish の合成キーも win32-input-mode シーケンス（ESC=`\x1b[27;1;27;Kd;0;1_`、Enter=`\x1b[13;28;13;Kd;0;1_`、各 down+up）でエンコードして送る（probe 実測: 毒状態でも常に届く）。検出は `pty_drain::drain_pty`（全 PTY 出力の choke point）→ `pty_handler::note_pty_output` が `\x1b[?9001h/l` をチャンク境界の持ち越し (8 byte) 付きで走査し `WIN32_INPUT_MODE` フラグを更新する。**`\x1b[?9001h` を出さない conhost（旧環境）向けに素の ESC + 50ms 分離 + `\r` の旧経路を fallback として維持**（`refresh_prompt` の sleep は fallback 側のみ）。`send_approved_command` のコマンド文字列 + 末尾 `\r` は素のままで問題ない（実測。変える場合は再実測してから）。
- **落とし穴（2026-08 実測、E2E ハーネスで根因特定）: win32-input-mode の修飾キー単体イベントを PTY へ転送すると子シェルが「Ctrl 押しっぱなし」になる**。Windows Terminal / conhost は win32-input-mode で修飾キー自体の down/up（`\x1b[17;29;0;1;…_` = VK_CONTROL down 等、uChar=0）もシーケンスとして送る。従来 aish はこれを `Tok::EscSeq` として **raw のまま子へ転送**していたが、Ctrl+/ エントリでは **Ctrl-down だけが転送され、対応する Ctrl-up は minibuffer の読み取りループに飲まれて転送されない**。子 ConPTY は Ctrl 押下状態のままになり、以後 aish が送る plain な ESC / `\r`（kill_line / refresh_prompt / send_approved_command の Enter）が **Ctrl 修飾扱いで無視される**（probe 実測: Ctrl-down シーケンス注入後は ESC+50ms+CR でもプロンプト再表示が出ない）。対策: `classify_win32_input_mode` が修飾キー単体イベント（VK 0x10-0x12/0x14/0x5B/0x5C/0x90/0x91/0xA0-0xA5、down/up とも）を `Tok::Win32Modifier` に分類し、**passthrough が破棄して転送しない**。文字キーのシーケンスは自身の Cs フィールドで修飾状態を運ぶため、修飾キー単体イベントを落としても子の Ctrl+C 等の解釈は壊れない（劣化モード: 子内の TUI が「修飾キー単体の押下」を追跡する稀なケースでは届かなくなる）。
- **実端末 cursor 位置は Windows では Console API（`term::cursor_position`、`GetConsoleScreenBufferInfo`）で取る**。DSR（`\x1b[6n`）は応答が stdin 経由で届くため、win32-input-mode 環境で応答断片が minibuffer 入力に混入・タイムアウトで fallback に落ちる事故があった（2026-08 E2E 実測: minibuffer 入力欄に `;1_` が混入 + fallback 座標で conpty_sync の anchor が不正確になり再同期が空振り）。`show_minibuffer` は `cursor_position()` を優先し、None（Unix）のとき DSR に fallback する。Unix 実装は追加せず（`term/mod.rs` の cfg スタブが None を返す = conpty_sync が Unix で自然に no-op になる意図的な設計）。
- **既定シェル**: Windows は `$SHELL` 未設定時 cmd.exe でなく **powershell.exe**（`PS C:\> ` は末尾空白があり sniffer の通常規則で検出可能 — ただし次項の ConPTY 落とし穴あり）。cmd.exe の `C:\path>`（末尾空白なし）は `is_cmd_style_prompt`（ドライブレター始まり + `>` 終端の純関数）で **Windows 実行時のみ** 特例判定（`cfg!(windows)` 実行時分岐なので Unix は挙動不変）。誤学習防止のため `record_match` の学習対象にしない。
- **落とし穴（2026-10 実機報告: Windows 11 + PowerShell で AI 提案コマンド実行後に aish へ戻らず、Enter 連打も Ctrl+/ も効かない）: ConPTY は行末の空白を文字として出さないことがある**。ConPTY の VT レンダラは、スクロールで最下行に新しく現れた行（内部モデル上は空行既知）を描く際に末尾空白を trim し、cursor 位置はカーソル移動シーケンス（CUF `ESC[nC` / CUP 等）で合わせる。aish の `PromptSniffer` は ANSI 除去後の最終行が `[終端文字][空白]+` で終わるかを見るため、PowerShell 既定プロンプトが `PS C:\Users\foo>`（空白なし）で届くと `ends_with(' ')` が偽、cmd 特例 `is_cmd_style_prompt` も 2 文字目 `S` ≠ `:` で偽となり完了検出が成立しない。画面がまだ埋まっていない（スクロールしていない）うちは空白が文字として届くので検出でき、出力が画面下端に達した後は新しいプロンプトが毎回最下行に出て毎回 trim される = 「ときどき起きる」「Enter を押しても戻らない」症状の実体。**対策**: `is_powershell_style_prompt`（`PS ` 接頭辞を剥がした残りが cmd 形）を `matches_prompt` の末尾空白なし分岐に追加（Windows 実行時限定、`record_match` の学習対象外）。UNC/プロバイダ形（`PS Microsoft.PowerShell.Core\FileSystem::\\srv\share>`）や oh-my-posh 等のカスタムプロンプトは依然未対応（既知の制約）。実測は `$env:AISH_DEBUG_PTY=1; aish 2> pty.log` で画面を埋めてからコマンドを実行し、ログ末尾の `PS C:\\...>` 直後が空白でなく `\x1b[...C` 等になっていることで確認する。
- **同じ落とし穴が WSL/SSH の Unix 系プロンプトでも起きる（2026-10 実機報告: `wsl -d Ubuntu-26.04-Offline` で複数コマンドを `a` で承認したとき、画面が埋まった後は「Enter を押さないと次コマンドに進まない」）**: ConPTY 経由だと bash/zsh プロンプトもスクロール時に末尾空白が trim される。portable-pty で WSL を ConPTY 起動して採取した実バイトでは、スクロールで最下行に出たプロンプトは `\x1b[32m\x1b[1mtryandhappy@next\x1b[m:\x1b[34m\x1b[1m~\x1b[m$\x1b[K\x1b[1C`（終端文字 `$` の直後が `\x1b[K`=行末消去 + `\x1b[1C`=CUF）で届き、ANSI 除去後は `tryandhappy@next:~$`（末尾空白なし）になる。スクロールしていないプロンプトは従来どおり `…~$ `（末尾空白あり）で届くので、「画面が埋まるまでは自動で流れ、埋まると止まる」症状になる。cmd/PowerShell 形特例では救えない（Unix プロンプトは `C:\…>` 形でない）。**対策**: `ends_with_cursor_forward`（生末尾が `ESC [ {digits}? C` = CUF で終わるか。`\x1b[K` 等が間にあっても末尾の CUF だけ見る純関数）を `matches_prompt` の末尾空白なし分岐に追加し、CUF 終端なら「代替された末尾空白」とみなして ANSI 除去後の終端文字（学習セット照合）で完了判定する（Windows 実行時限定、`cfg!(windows)` 実行時分岐で Unix は挙動不変）。`PromptSniffer` は ANSI 除去後の `tail_stripped` に加え生末尾 `tail_raw`（`RAW_TAIL_BUFFER_BYTES`=512）も保持する。通常の出力行は末尾に CUF を持たない（末尾空白は文字で来る or 改行で終わる）ので cmd/PS 形特例と同程度に誤検出しにくい。採取には repo 外の使い捨て portable-pty プローブで `wsl.exe -d <distro>` を ConPTY 起動し、画面を埋める出力（`seq 60` 等）の後のプロンプト生バイトをダンプした。golden test はこの実バイトで固定（`matches_wsl_bash_prompt_with_cuf_substituted_space_on_windows`）。
- **救済路: コマンド実行完了待ち中の Ctrl+/ は待機打ち切り（`CommandWait::WaitAborted`、2026-10）**。`wait_for_command_completion` の脱出条件は従来「sniffer のプロンプト検出」か「子プロセス死亡」だけで、stdin は素通し転送（Ctrl+C も `interrupted` フラグ + 転送のみ）だったため、上記のように sniffer が見失うと PowerShell に `exit` を打って子を殺す以外に抜ける手段が無かった。`input::bytes_contain_ctrl_slash`（`bytes_contain_ctrl_c` と同じ `next_event` 再生で生 0x1f / win32-input-mode の VK_OEM_2・uChar 0x1f/0x2f を拾う）で検出したら、そのチャンクは PTY へ転送せず（0x1f は PowerShell では無意味、子 TUI には誤入力）ループを抜け、`confirm_and_execute` は実行済み扱いで残りを中止・follow-up なし（`ExecOutcome::Abort`）とし、淡グレーで `[aish] command wait aborted (Ctrl+/); the command may still be running` を 1 行出す。anchor は更新しない（ConPTY と同期しているか不明）。未承認 submit は一切しない（信頼の根幹は不変）。
- **スコープ外（既知の制約）**: `--update` 自己更新は Windows では実行しない（実行中 exe の rename 不可・sha256sum 不在など独立課題）。**ただし bare error でなく、`run_update` 冒頭の `cfg!(windows)` 分岐で `windows_update_hint()` を表示して `Ok(())` 終了する**（`detect_target()` の `Unsupported platform` Err より前に分岐）。hint は同梱インストーラ `install.ps1`（repo 直下）を使う one-liner。**Windows は自己更新非対応でユーザが選ぶため、`--update`/`--prerelease` の指定に関わらず両チャネルのコマンドを併記する（`windows_update_hint()` は引数なし = channel を見ない）**: prerelease 含む最新=`irm …/main/install.ps1 | iex`（install.ps1 の既定 `/releases[0]`）、stable=`& ([scriptblock]::Create((irm …))) -Stable`（`| iex` は引数を渡せないので scriptblock 化）。当初は channel 追従だったが、stable 版から `aish --update`（既定 stable）すると `-Stable` コマンドしか出ず prerelease へ更新する導線が無かったため併記に変更（2026-07）。手打ちの `$tag` 展開コマンドを案内しない理由: 変数設定行を飛ばして `Invoke-WebRequest` だけ実行すると空 `$tag`/`$arch` で URL が壊れ GitHub の HTML ページが `aish.exe` として保存される事故があったため（2026-07 実測）。純関数なので `windows_update_hint_lists_both_channels` で内容固定。**インストーラ本体は `install.ps1`（+ cmd ラッパ `install.cmd`）**: arch 判定（`PROCESSOR_ARCHITEW6432` 優先）→ チャネル別にタグ取得（既定 `/releases[0]`、`-Stable` で `/releases/latest`）→ exe DL → `Get-FileHash`（PowerShell 標準、追加ツール不要）で `.sha256` 照合 → `%LOCALAPPDATA%\Programs\aish` 配置 → user PATH 追加。**落とし穴**: GitHub は `.sha256` を `application/octet-stream` で返すため `Invoke-WebRequest ... .Content` が **`Byte[]` になり `.Trim()` が落ちる**（2026-07 実測）。`-is [byte[]]` を見て `[Text.Encoding]::UTF8.GetString(...)` でデコードしてから hash を切り出す（string 前提で書かない）。`install.cmd` は sibling の `install.ps1` を `-ExecutionPolicy Bypass` で実行、無ければ raw URL から取得。リリースへの Windows バイナリ（x86_64/aarch64 の生 exe + zip）は `release.yml` の matrix に同梱済み（2026-07 実機検証完了後に追加）。**落とし穴 2**: 既存 `aish.exe` を上書きする最後の `Move-Item -Path $tmp -Destination $dest -Force` が **`ERROR_ALREADY_EXISTS`（「既に存在するファイルを作成することはできません」）で落ちる**（2026-07 実測、Windows 11 で v1.0.5→再インストール時）。`-Force` でも既存ファイルの上書きが不安定な上、実行中の `aish.exe` は上書き自体が不可。Windows ではロック中の exe でも **rename は可能**なので、退避 → `Move-Item` で新 exe 配置 → 残存 `*.old` を best-effort 削除の順にする。**退避名は一意（`aish.exe.<GetRandomFileName>.old`）にすること**（2026-07 実測: 固定名 `aish.exe.old` にしたら、前回失敗で残った `aish.exe.old` がロックされていて `Remove-Item -EA SilentlyContinue` が黙って失敗 → `Rename-Item -Force` は既存ターゲットを上書きしないため `RenameItemIOError`（ERROR_ALREADY_EXISTS）で落ちた。一意名なら残存 `.old` と衝突しない）。**プレリリースの rpm 落とし穴**: `cargo generate-rpm` は RPM version 規約で `-` を許さない（`invalid version "1.0.6-beta.1": contains invalid character`）ため、`-` 付きタグでは `release.yml` の rpm step が version の `-`→`~`（RPM の prerelease 慣習、安定版より小さくソート）に変換してから呼ぶ。deb は `-` を許容するので変換しない。**変換は `tr '-' '~'` で行う**: bash の `${var//-/~}` は replacement の `~` が tilde 展開されて `$HOME`（`/home/runner`）に化け、slash が混入して sed の `s///` デリミタを壊す（2026-07 実測、beta.1 再ビルドで `sed: unknown option to 's'`）。この変換を怠ると Linux ジョブが落ち release ジョブ全体が失敗し **GitHub Release 自体が作られない**（2026-07 実測、v1.0.6-beta.1）。Ctrl+Break は console ctrl event として aish を即殺し得る（必要なら SetConsoleCtrlHandler で無視、初期は文書化のみ）。legacy conhost / mintty は対象外（`console_ok()` が拒否）。
- **実機検証チェックリスト（2026-07 実機検証完了）**:
  1. **trust 最優先**: 打ちかけ入力 → Ctrl+/ → AI 承認 → 打ちかけが実行されない（ESC 方式の実効性。PSReadLine / cmd 両方）
  2. Ctrl+/ で minibuffer が開く（US/JIS 配列）、**Remmina/RDP 経由でも開く（`uChar=0x2f` 正規化の実効性）**、矢印・Alt+Enter・IME 日本語確定（サロゲート含む）・ペースト
  3. Y/n/a/q 1 キー確認、Ctrl+C（生 0x03）での確認キャンセル・実行中コマンド中断
  4. minibuffer/picker の描画（DSR 座標復元が ConPTY の再レンダリング下で正しいか）、ウィンドウリサイズ追従
  5. vim/top 等 TUI パススルー、SSH 接続（Windows OpenSSH）、cmd.exe プロンプト検出特例

### 15.14 ConPTY 再同期（conpty_sync）と Windows ローカル起動バースト

Windows で「aish が直接 stdout に描いた行が、後続のコマンドエコー・プロンプト再表示・コマンド出力に上書きされる」問題（旧 § 15.8 Bug 2 + 起動バナー消失）の解決機構（2026-08）。実測データは `portable_pty` で PowerShell / aish 本体を ConPTY 配下に起動するプローブ / E2E ハーネスで採取した。

- **前提（実測で確定した ConPTY の挙動）**: 子シェルの出力は一旦 ConPTY 内部のスクリーンバッファに描画され、ConPTY がそれを再合成した VT が aish に届く。通常のシーケンシャル出力・空 Enter のプロンプト再表示は**相対**（`\r\n` + テキスト）だが、**PSReadLine のコマンドエコー再描画は絶対座標 CUP**（`\x1b[6;26H...`）、**打ちかけ消去は絶対座標 CUP + ECH**（`\x1b[24;26H\x1b[13X`）で届く。また **spawn 直後に全画面クリア + 初回プロンプト**（`\x1b[?25l\x1b[2J\x1b[m\x1b[H` + `PS ...>`）を必ず emit する。
- **問題の構造**: aish の直接描画（minibuffer スクロール・`[aish]` エコー・AI 応答・`Exec?` 行）は ConPTY の関知外なので、実画面だけがスクロールして ConPTY 内部モデルと行ズレする。ズレたまま PTY 表示を再開すると、上記の絶対座標描画が「モデル基準の行」= aish の出力の上に当たる。Unix は bash の redisplay が相対シーケンスなので起きない。
- **解決 = 境目での再同期（`src/conpty_sync.rs`）**: PTY と実画面が同期している瞬間（minibuffer 入口 / AI 提案コマンド完了時）の cursor 位置を **anchor** として記録し（`set_anchor` / `capture_anchor`、Windows は Console API で取得）、aish 直接描画 → PTY 表示再開の境目で `resync(pty, pty_rx, ring_buffer)` を呼ぶ。合わせ方は 2 方式（2026-08 に注入方式へ変更。ユーザ要件「スクロール位置を変えない」）:
  - **空 Enter 注入（ローカルシェル、既定）**: N = 実 cursor 行 − anchor 行 個の空 Enter を子シェルへ送り、そのプロンプト再表示出力を非表示で吸収（記録は ring_buffer へ）して **ConPTY モデル側の cursor を実画面の行まで進める**（起動バナー整合と同じ手法）。実画面へは何も書かないため**ユーザの見ているスクロール位置は一切動かない**（旧方式の全画面 LF 退避は resync のたびに画面がジャンプした）。直後の `refresh_prompt` の表示（`\r\n`+プロンプト）が実画面では cur+1 行目・モデルでは anchor+N+1 行目に描かれ、N = cur − anchor で一致する。**画面下端の飽和も同式のまま**（実画面が自然スクロールした分だけ cur が頭打ちになり、注入側もモデル下端で内部スクロールして双方同じだけ動く。E2E 4 ターン目で検証済み）。cur ≤ anchor（minibuffer キャンセルで cursor が上に復元された等）は注入では戻せないため cursor を anchor へ絶対復帰するだけ。注入の許可は `set_empty_enter_injection(mode == Local)`（main::run が spawn 時に 1 度設定）。
  - **全画面 LF スクロール退避（リモート = SSH の fallback、`resync_scroll`）**: リモートにはサーバへ入力を注入しない原則のため従来方式を維持: aish が描いた行を anchor 行より上へ退避（scrollback に残る）→ cursor を anchor へ絶対復帰（この方式は画面がスクロールする）。
  以降 ConPTY の絶対座標と実画面が行単位で一致するのでパススルーは無加工のまま。**コマンド変形はしない。空 Enter は入力行が空の状態でのみ送られ、何も実行せず履歴にも残らない（信頼の根幹は不変）**。Unix では `term::cursor_position()` が None を返すため全て no-op。
- **呼び出し箇所**: ① `confirm_and_execute` の各コマンド送信前（`resync()` が true = aish が何か描いた場合は初回以外でも `refresh_prompt` + 150ms 待ち + drain 表示でプロンプトを描かせてからコマンドを送る — エコーが「プロンプトの無い行」に浮くのを防ぐ + 完了 sniffer が refresh のプロンプトを誤検出しない）② `run()` 末尾の終了 refresh 前 ③ main loop の MinibufferCancelled ④ slash command 表示後。anchor 更新は minibuffer 入口 + `wait_for_command_completion` のプロンプト復帰時。リサイズ時は `clear_anchor()`（ConPTY が全面再描画して対応が変わるため。次の minibuffer で再記録）。
- **`run()` 末尾 drain の `skip_leading_newline` は `cfg!(unix)` 限定**: Windows で先頭 `\r\n` を表示から畳むと、resync 後の実画面だけが 1 行上にずれて以降の絶対座標描画が全て 1 行ずれる（off-by-one）。
- **トレードオフ（許容済み）**: 注入した空 Enter のぶん ConPTY モデル側にはプロンプト行が並ぶ（実画面には出ない）ため、リサイズ等の全面再描画で画面上の aish 出力がそれに置き換わる劣化モードは従来同等。注入のプロンプト再表示は ring_buffer に記録されるので AI コンテキストに空プロンプト行が数行混ざる（無害・起動注入と同じ）。resync に静音待ち（quiet 120ms / 上限 1s）のレイテンシが加わる。リモート fallback は旧挙動どおり resync 時に画面がスクロールする。
- **Windows ローカル起動バースト（`main::windows_local_startup`）**: ConPTY の初期全画面クリアで spawn 前バナーが必ず消えるため、Windows + ローカルシェルではバナーを後から描く。初期バーストを表示せず吸収（`DrainOpts::capture` で生バイトも捕獲）→ `conpty_sync::startup_burst_is_clean`（全画面クリア + プロンプト 1 行だけか）を判定 → クリーンなら: 端末状態シーケンスだけ転送（`filter_terminal_state`: `\x1b[?...h/l` と OSC を通しテキスト/CUP/ED 等を捨てる。win32-input-mode 要求 `\x1b[?9001h` を捨てると入力経路が変わるため）→ **バナーを現在の cursor 位置へインライン描画**（2026-08 変更。旧実装の「実画面を全画面 LF スクロールで退避して原点から描画」は起動のたびに画面全体がジャンプし scrollback に空白帯が残った — ユーザ要件「スクロール位置を変えない」で廃止）→ **実 cursor 行 − 1 個の空 Enter を子シェルへ注入**して ConPTY frame のプロンプト行（2J 後の 1 行目）を実画面のバナー下端まで進め（出力は非表示・記録のみ。空 Enter は入力行が空のときの無害な入力で、履歴にも残らない。**ローカルシェル限定 — リモートには送らない**）→ 最後にもう 1 回空 Enter を送りそのプロンプト再表示だけを表示する。これで初回プロンプトから ConPTY 座標と実画面が一致する。profile 出力等でバーストがクリーンでない場合はバナー描画 → バーストそのまま表示（従来動作 = バナーはクリアで消える）にフォールバック。バーストが 4 秒来ない場合もバナーだけ描いて通常フローへ。
- **E2E 検証（2026-08）**: `portable_pty` で aish.exe を ConPTY 配下に起動し、fake generic backend（`cmd /c type fake.json`）で Ctrl+/ → 質問 → Y 承認 → コマンド実行 → 通常コマンドを駆動、出力を VT スクリーンモデルで再構成して修正前後を比較した。修正前: 対話終了後の通常コマンドのエコーが画面上部（ConPTY モデルの旧プロンプト行）に飛ぶ / バナー消失。修正後: 全要素が正しい行に描画され、会話履歴も scrollback に完全保存。**注入方式への変更時（2026-08）も同型のハーネス**（fake backend = stdin を読んで固定 JSON を返す自前 exe、`AISH_DEBUG_PTY` の read/write 両方向ダンプ併用）**で 4 ターン再検証**: 起動バナーはインライン描画で画面ジャンプなし、全ターンでコマンドエコー（絶対座標 CUP）が refresh のプロンプト行に一致、コンテンツが画面下端を超えて自然スクロールする飽和ケース（4 ターン目）でも一致。

### 15.15 確認プロンプトの `e`=編集（`show_command_editor`）

AI 提案コマンドを実行前にその場で編集する機能（2026-09）。提案が惜しい（パスやオプションを 1 つ直したい）ときに手打ちし直さず済ませたい、という要望への対応。確認プロンプト `[y/n/A/q/e]` で `e` を押すと提案コマンドをプレフィルした行エディタが開き、編集後に**再確認**して実行する。

- **入力ソースは picker 方式（§15.12 前例）**: `ui::show_command_editor(initial, display) -> Option<String>` は **main スレッドが fd0 を直接読む同期ブロッキング関数**。`InputRequest` は拡張しない。安全な根拠: 確認キー読みは入力スレッドが `read_confirm_key` で行い `InputEvent::Confirm` を返して**直後に `prompt_rx.recv()` へ戻り park する**。`confirm_and_execute`（main スレッド）が `Confirm(Edit)` を受け取った瞬間、入力スレッドは必ず parked（次の `InputRequest` まで fd0 に触らない）＝ `show_picker` が main スレッド直読みを許される条件とまったく同じ。`InputRequest::ReadCommandEdit` 拡張案は edited `String` のスレッド間往復・新 `InputEvent` variant・`wait_confirm_decision` の多段状態機械が要り、§15.12 が確立した前例に反するので却下。
- **承認は常に confirm prompt 再表示で取る（信頼の根幹）**: 編集結果は必ず再 `VettedCommand::vet` → `print_single_confirm_prompt` 再表示 → 再度 `InputRequest::ReadConfirmKey` で y/n を取り直す。**エディタ画面を承認画面にしない**（エディタは vet 前の下書き UI）。`confirm_and_execute` の per-command 部を内側 `loop` にし、`Cow<str>` で編集置換を保持（未編集は borrow のまま無コピー）。decision 確定後は `current` 不変（Edit は必ず `continue`）なので「confirm prompt で表示した文字列 == 送信直前に再 vet する文字列」が成立。vet は同一スライス恒等なので二重 vet でも承認 = 実行は保たれる。
- **`show_command_editor` は `show_minibuffer` の cursor 退避 / DSR fallback / 絶対座標復元の骨格を踏襲するが、以下を呼ばない/しない**: ① **`conpty_sync::set_anchor` を呼ばない** — anchor は「実 cursor == ConPTY 内部 cursor」の瞬間にしか記録してはならない（§15.14）が、確認プロンプト時点では aish が AI 応答 + `Exec?` を直接描画済みで既にズレており、ここで記録すると既存 anchor を壊し resync が狂う。② `MINIBUFFER_ACTIVE` を立てない（main スレッドが drain 中でない。ring 記録は pty_reader スレッドで継続）。③ 履歴 push しない。④ `"exit"` キャンセル特例なし（`exit` コマンドへ編集して実行できる）。⑤ 確定テキストの echo なし（再表示は confirm prompt が担う）。stdout 専用・PTY 非書き込み・termios 不可触は picker と同じ。
- **行エディタの共通化**: `read_minibuffer_line` に `LineEditOpts { initial, use_history, exit_word_cancels }` を追加。minibuffer は `{"", true, true}`、編集モードは `{initial, false, false}`。`"exit"`/空の分類は純関数 `classify_line_submit`（golden test）に切り出し。`redraw_minibuffer` / `compute_visual_layout` / grow-shrink は無変更（既存 golden test が温存）。
- **semantics**: 空 / 空白のみの編集結果 = Skip（n 相当）。編集キャンセル（ESC/Ctrl+C/Ctrl+//空 Ctrl+D）= **元コマンドの再確認に戻す**（abort にしない。エディタ内の Ctrl+C は minibuffer 準拠でキャンセル＝確認画面での Ctrl+C の abort とは非対称）。複数行編集は vet が `\n` を許可し全行再表示 → 承認。制御文字混入（paste 等）は再 vet が拒否 → Skip。`[a]` 自動承認中は confirm prompt が出ないので e は存在しない（仕様）。
- **既知の劣化**: 元コマンドに TAB を含む場合、エディタ内 cursor 桁が `char_width('\t')=0` のためズレうる（cosmetic。承認は confirm prompt 再表示なので信頼には無影響）。
- **手動検証チェックリスト**: 単一/複数コマンドで e→編集→再確認→実行 / 編集→Enter=Yes（1 件実行）/ 編集→ESC 取消（元コマンド再確認）/ 空編集 skip / `exit` へ編集して実行 / 複数行（Alt+Enter）編集 / Windows Terminal + PowerShell で編集→実行（set_anchor 非呼出により送信前 resync が編集分の描画も吸収、崩れなし）。

### 15.16 minibuffer プロンプト履歴の永続化（`history.rs`）

minibuffer（Ctrl+/ の AI プロンプト入力）の ↑↓ 履歴を `~/.aish/history` に保存し、再起動後も復元する（2026-09）。従来はプロセス内 `PROMPT_HISTORY`（`OnceLock<Mutex<Vec<String>>>`、ui.rs）のみでセッションごとに消えていた。

- **信頼の根幹には非関与**: PTY への書き込みはゼロ、stdout 描画も変更なし、ローカルファイル IO だけ。サーバ側には一切触れない。
- **フォーマット不変条件**: 1 行 1 エントリのプレーンテキスト（bash HISTFILE 風で人間可読・grep 可）。プロンプトは複数行（Alt+Enter / bracketed paste）を含みうるので `encode_entry` で `\` → `\\` / 改行 → `\n`(2 文字) / `\r` → `\r` にエスケープしてから 1 行に畳む。`decode_entry` は逆変換で**決して失敗しない**（未知のエスケープは裸バックスラッシュごと文字どおり残す）。このエンコード規則は `history.rs` の純関数（`encode_entry`/`decode_entry`/`parse_history`/`serialize_history`/`needs_compaction`）だけが持ち、他所で書き換えない（golden test 対象）。将来メタデータが要れば JSONL 移行余地あり（serde_json は既存依存）だが現状は不要。
- **書き込み**: 送信成功 & 隣接重複でない（既存の `history.last() != Some(&text)` 判定）ときだけ `append` で追記。行全体（エンコード + `\n`）を **1 回の `write` で書く**ことで複数 aish プロセスの追記が行内で混ざるのを防ぐ（`O_APPEND`）。**mutex を保持したままファイル IO しない**（ui.rs は lock 内で is_new 判定 → lock 外で `history::append`）。
- **読み込み**: 起動時に一度だけ（`init`）。末尾 `max_entries` 件を返す。ファイル行数 > 2×max なら起動時に一度だけ末尾 max 件へ **同一ディレクトリ tmp + rename の原子置換で圧縮**（`update.rs` と同パターン）。**tmp 名は PID 付き（`history.<pid>.tmp`）で一意化**し、複数 aish の同時圧縮が固定名 `history.tmp` で衝突して破損ファイルに置換される事故を防ぐ（rename 失敗時は `remove_file` で tmp を掃除。2026-12 Neon/Codex 指摘）。read → rename の窓で他プロセスの追記 1 件が落ちうるが、履歴の best-effort 性質上許容する。セッション中の超過は放置（メモリはセッション寿命で有界）。**他プロセスの追記はライブ反映しない**（bash 同様、起動時読み込みのみ）。
- **パーミッション**: Unix は**新規作成時のみ** 0600（`OpenOptionsExt::mode`）。プロンプトにパスワード等が入りうるため。既存ファイルの perms は触らない（bash 同様）。Windows はプロファイル ACL 任せ。
- **失敗は全て silent**（`let _ =`。読めない・書けない・パーミッション）。best-effort 機能なので警告も出さない（`ai::common::write_log` と同方針）。`[history].enabled = false` でメモリ内のみ（従来動作）に戻せる。
- **`--config <path>` に非連動**: 履歴パスは `[history].path` で独立指定（`[log].path` と同方針）。config ファイルの場所と履歴の場所は別概念のため。
- **呼び出し点**: `main::run` の `Config::load` 直後、**入力スレッド spawn より前**に `ui::init_prompt_history(history::init(&config.history))` を一度だけ。`HISTORY_PATH`（`OnceLock<Option<PathBuf>>`）が None のとき `append` は no-op。

### 15.17 AI レビュー起因の修正（2026-12、Gemini Neon / Codex）

aish 自身を `agy`(Gemini 4 Neon) と `codex` の 2 エージェントに全体レビューさせ、両者の指摘を実コードで検証して本物と確定した分のうち、**局所かつ低リスクなもの**を修正した（設計変更が要る 1.2=kill/enter バイトの接続先依存化 / 継続行の未承認結合 / 連続出力での入力 starvation 等は別途方針決めの上で対応）。

信頼の根幹（trust core）:
- **resync 前の打ちかけ消去**: `conpty_sync::resync` を呼ぶ 3 経路（slash 結果表示後 / minibuffer キャンセル / AI 対話終了）で、resync の**前**に `kill_line()` を呼ぶ。Windows ローカルの resync は「実 cursor − anchor 行」ぶんの空 Enter 注入なので、打ちかけ（Ctrl+/ 前に打った未確定入力）が残っていると**最初の空 Enter がそれを submit**してしまう（`conpty_sync` 冒頭コメントの「空 Enter は入力行が空のときだけ」前提が破れる）。`kill_line` は改行を送らないので単体では何も実行しない＝安全。
- **`ExecOutcome::AbortNoRefresh`**: Ctrl+/ の `WaitAborted` は従来 `ExecOutcome::Abort` に畳まれ `run()` 末尾の `resync`/`refresh_prompt` に到達していた。コマンドがまだ実行中かもしれない（対話確認で止まっている等）ため、ここで行消去キー + Enter を送ると**実行中コマンドの stdin を勝手に確定**させる。`AbortNoRefresh` を新設し、この経路では終了時の resync/refresh/drain を**一切行わず**即 `Finished` を返す（残り出力は main loop の drain が表示）。`Abort`(Ctrl+C=中断済みでプロンプト復帰済み) とは区別する。
- **確認プロンプトの bracketed paste 破棄**: `read_confirm_key_impl` が `PasteStart`〜`PasteEnd` を丸ごと捨てる。貼り付け本文の空白は Space=Yes、先頭 `a` は All になり、未意図の実行/一括承認が起きるため（Codex 発見、Neon は見落とし）。
- **win32-input-mode の Alt/Ctrl 付き印字を `Char` にしない**: `classify_win32_input_mode` の印字文字分岐で、`alt`/`ctrl` 修飾が立っていれば `None`→EscSeq に落とす（Unix の ESC 前置と等価）。さもないと確認プロンプトで `Alt+y`/`Alt+a`/`Ctrl+Space` が承認キーとして届く。**AltGr（RIGHT_ALT + LEFT_CTRL 同時）は欧州配列の正当な印字入力なので許可**（golden test: `win32_alt_ctrl_printable_is_not_char`）。

認証情報 / 堅牢性:
- **ログのトークンマスク + 0600**: `ai::common::write_log` は新規作成時 Unix 0600。CLI 引数ログは `redact_secrets`（`Bearer <token>`→`Bearer ***`）を通してから書く。`[log] enabled` 時に Cloudflare/NVIDIA の `Authorization: Bearer <SECRET>` が curl 引数として平文でログに残るのを防ぐ。
- **`parse_ai_response_lossy` の複数候補試行**: `json_object_candidates` で釣り合う JSON オブジェクトを出現順に列挙し、最初に `AiResponse` へ parse できた物を採る。前置き文中の `{host}` 等でコマンド抽出が失敗するのを防ぐ。`extract_json`（最初の 1 個だけ）の契約は claude/cursor/grok/generic が依存するため**変えない**（別関数として追加）。
- **`read_stdin_byte` の `WAIT_FAILED` で EOF 復帰**（Windows）: ブロッキング待ちで `WaitForSingleObject` が `WAIT_FAILED` を返したら `None`(EOF)。親コンソール切断時に `continue` で CPU 100% 無限スピンになるのを防ぐ。
- **履歴圧縮 tmp の PID 一意化**（§15.16 参照）。
- **`pid_alive(0)` は false**: `kill(0, 0)` は自プロセスグループ宛てで常に成功するため、`AISH_PID=0` で nested 検出が誤爆するのを防ぐ。
- **`scan_win32_input_mode` の carry は `SET.len()-1`**: トークン長は 8 byte。末尾 7 byte を残せば境界跨ぎを検出でき、完全一致トークンの二重検出も避けられる（旧コメントの「9 byte」は誤記だった。挙動は冪等なので従来も実害は無かったが正しい値に修正）。

第 2 弾（同月、方針決定後）:
- **入力スレッド再開の静音待ちに上限**（`InputGate`、`PASSTHROUGH_MAX_WAIT` = 500ms）: 再 arm 後は「PTY 50ms 静音」を待って Passthrough を発行するが、出力が 50ms 以上途切れないコマンド（`yes`、連続するビルドログ等）の間は永遠に発行されず、Ctrl+C も Ctrl+/ も効かなかった（Ctrl+/ で完了待ちを打ち切った直後などに到達）。**arm から 500ms 経てば静音でなくても発行する**。上限の基準 `armed_at` は PTY 出力では更新しない（`note_pty_output` は静音タイマだけ）。50ms 静音待ち自体は残す: 元は「出力が落ち着いてから aish が自前プロンプトを描く」旧設計の名残だが、`passthrough_read` が毎回末尾で送る `PassthroughEnded` を main loop が先に消費するための緩衝として今も効いているため。
- **AI CLI への stdin 書き込みを専用スレッド化**（`run_cli_capture_stdout_env`）: 読み取りスレッド起動前に同期 `write_all` していたため、子が stdin を読み切る前に stdout/stderr へ大量に書くと親子が互いのパイプ満杯で止まり、Ctrl+C 判定ループにも到達しなかった。書き込みスレッドは **join しない**（孫プロセスが stdin を握ったまま残ると戻らない）。子が読み切らずに終了した場合の BrokenPipe は無視し、原因は終了コードと stderr で報告する（旧実装は `AiError::Spawn` で早期 return し stderr を捨てていた）。回帰テストは stderr 8MB で再現させる: 環境によっては `head` が `F_SETPIPE_SZ` でパイプを上限（Linux 既定 1MB）まで拡張するため、数百 KB では子が詰まらずテストが素通りする（実測）。
- **`parse_dsr_response` は最後の `[` を起点にする**（`term/mod.rs`）: 応答より先に届いた矢印キー / フォーカス通知の `[` に引っかかってパース失敗 → カーソル復元が最下行へ飛ぶのを防ぐ。

**修正しない判断をしたもの**（§14 既知の制約に記載）: 継続行 `> ` での未完コマンド結合、passive 完了検出の REPL 偽完了、確認待ち中の無制限 channel 蓄積。**実機確認待ち**: kill/enter バイトのクライアント OS 固定（Windows → Unix シェル接続時。再現すれば SSH 起動時だけ Unix 用バイトを使う変更を検討）。**未着手**: ピッカーの折り返し、`vk=0` の Enter、終了時のタイトル・色リセットの無条件実行、codex セッション UUID の取り違え、`PromptSniffer` の ANSI チャンク分断と終端学習、実行待ち中の `Win32Modifier` 転送。

### 15.18 AI からの選択式の質問（`question`）

AI が方針を決めるためにユーザへ確認したいとき、従来は `message` に文章で書くしかなく、ユーザは `Ctrl+/` で aishプロンプトを開いて答えを打ち直す必要があった。応答 JSON に任意項目 `question` を足し、**ラジオボタン相当（1 つ選択）とチェックボックス相当（複数選択）** をピッカーで選べるようにした（2026-12 ユーザ要望）。

- **型**: `ai::Question { text, options: Vec<String>, multiple: bool }`、`AiResponse.question: Option<Question>`。1 応答に質問は 1 つ（複数聞きたければ AI が次ターンでまた聞く。画面も単純に保てる）。
- **信頼の根幹: 選択は実行ではない**。`ui::ask_question` の戻り値（`QuestionOutcome::Answered { selected, other }`）は「何を選んだか」だけで、`conversation` はそれを `build_question_answer_text`（純関数）で `質問「…」への回答: …` という文章にして次ターンの user prompt として送るだけ。選択肢に「削除する」とあっても選んだ時点では何も実行されず、コマンドは必ず次の応答の `commands` → `VettedCommand` → confirm prompt を通る。**質問ピッカーを承認画面にしない**ため、確定は Enter のみ（`y` 等の文字キーは無視、単一選択では Space も無視）。
- **`question` がある応答の `commands` は無視**（ユーザ決定）: 答えによって提案が変わるはずなので、表示・`record_ai_exchange` への記録・実行のいずれにも出さない（実行しない側に倒す）。AI への指示でも「question を付けた応答の commands は空配列にする」と明記。
- **寛容パース**: `Question::from_value` が object でない / `text` 空 / 有効な選択肢 0 個 を `None` にし、`deserialize_question_lenient` はどんな JSON 値でもエラーを返さない。JSON Schema を強制できない backend（claude / grok 以外）が崩れた `question` を返しても、`message` / `commands` は従来どおり使える（`None` = 質問なし = 従来動作）。選択肢は文字列だけ採用し前後空白を除いた空要素を捨てる。`multiple` の欠落・非 bool は false。
- **AI への指示**: `AI_RESPONSE_SCHEMA` の `question` description と `system_prompt_rules` の応答ルールに同一文言で記述（drift ガードテスト `schema_and_prompt_share_question_rules`）。乱発防止として「答えによって提案コマンドが変わる場合に限って使い、自分で妥当に判断できることは聞かない」「options は 2〜6 個、各 1 行の短い文」を指示。schema の `required` には入れない（質問が無い通常応答で省略できるようにする）。
- **UI の流れ**: `print_ai_message` → `print_ai_question`（`? 質問文`、AI 応答色。ピッカーは消えるので質問文は通常出力としてスクロールバックに残す）→ `ask_question`（ピッカー）→ `print_question_answer`（`[aish] 選んだ内容`。aishプロンプトのエコーと同じ見た目 = ユーザの発言として残す）→ `send_with_spinner`。
  - 単一選択: ↑↓/Home/End で移動、Enter で確定。複数選択: Space（全角空白も可）でチェック切り替え、Enter で確定。Esc / Ctrl+C / Ctrl+D で取消。
  - **「その他（自由入力）」**: 選択肢の末尾に `QUESTION_OTHER_LABEL`（英語固定 `Other (type your answer)`。UI 文言は英語固定の方針）を自動追加（ユーザ決定）。選ぶ（複数選択ではチェックして Enter）と行エディタ（ラベル `answer>`）が開き、入力した自由文を回答に含める。エディタの取消・空入力は**選択状態を保ったままピッカーへ戻る**（`sel` / `checked` は `ask_question` が保持）。行エディタは `show_command_editor` の本体を `show_line_editor(label, initial, display)` に切り出して共用（制約は同じ: anchor を記録しない / `MINIBUFFER_ACTIVE` を立てない / 履歴に push しない / echo しない）。
  - **複数選択で何も選ばず Enter = 「該当なし」**（ユーザ決定。キャンセルではない）。AI へは `該当なし(どの選択肢も選ばれませんでした)`、画面エコーは `(none)`。
  - **取消 = 対話終了**（AI に問わない）。`run()` のループを `break` して通常の終了 refresh（`kill_line` → `resync` → `refresh_prompt`）に入る。
- **ピッカー実装**（`show_choice_picker` / `render_choices` / `choice_step`）: `/model` の `show_picker`（§ 15.12）と同じ方式で、main スレッドが fd0 を直読みする同期関数（入力スレッドは対話中 parked）、領域は `\n`×N で確保 → 原点へ戻る相対描画、DECSTBM 不使用、終了時に領域を消去、stdout 専用。既存 `show_picker` には手を入れず別関数にした（`/model` 系の回帰を避けるため）。
  - **各行を `truncate_to_width` で端末幅未満に切り詰める**: 相対描画は「1 項目 = 画面 1 行」前提だが、選択肢は AI 由来で長さ不定・全角混在のため、折り返すと行数がずれて描画が崩れる。最終桁に書くと自動折り返しする端末があるので 1 桁余らせる。
  - **bracketed paste の本文は選択キーとして解釈しない**（確認プロンプトと同じ扱い）。貼り付けに含まれる改行が Enter になり、意図しない回答が AI に送られるのを防ぐ。
  - `Tok::Eof`（入力が閉じた）は取消扱いで抜ける（無限ループ防止）。
- **記録**: `record_ai_exchange` に `question: Option<&Question>` を追加し、`[ai/<kind> asks (single|multiple)] 質問文 [options: a | b]` の注釈を残す（他 backend へ切り替えたときの文脈用）。回答は次ターンの `[aish→<kind>]> 質問「…」への回答: …` として記録される。
- **検証**: 純関数のテスト（`choice_step` / `truncate_to_width` / `render_choices` / `Question::from_value` / 回答文言）に加え、偽 generic backend を PTY で駆動する E2E（2026-12、Linux）で 単一選択 / 複数選択 / 該当なし / その他 / その他取消→選び直し / 貼り付け無視 / Esc 取消 を確認。いずれも「質問付き応答の commands は実行されない」「選択だけでは何も実行されない」「次ターンのコマンドは通常どおり確認が出る」を満たす。**Windows 実機は未確認**。
- **既知の制約**: claude / grok 以外は指示文頼みなので、`question` を出さない・形式を崩すことがある（その場合は従来どおり文章での質問になる）。選択肢が端末の高さを超える場合はスクロール表示（`show_picker` と同じ）。
