# aish

CLI SSH + AI (Claude Code)。ローカルシェル / SSH 接続先サーバを、クライアント側 Claude Code から調査・操作する対話型ツール。

## 開発環境
- Rust。ビルド: `export PATH="$HOME/.cargo/bin:$PATH" && cargo build`
- 対応 OS: Linux (Ubuntu) / macOS / Windows 10 1809+ native（Windows Terminal 推奨。**Windows 実機検証済み (2026-07)** — チェックリストは SPEC.md § 15.13）
- CI (`ci.yml`): 全 push で `cargo fmt --all -- --check` / `cargo clippy --all-targets -- -D warnings` (ubuntu) / `cargo test` (ubuntu + macOS)。**push 前に 3 つともローカルで通す**（`release.yml`=タグ push リリースとは独立）。
  - **テストは `cargo test`、`--lib` を付けない**（bin-only crate なので 0 件になる）。
  - **clippy の構造的 lint は一部 `#[allow(clippy::...)]` で意図的に抑制**（`utf8_char_len` の `if_same_then_else`、minibuffer/echo の `write_with_newline`、`compute_visual_layout` の `needless_range_loop`、minibuffer 関数群の `too_many_arguments`、入力スレッドの `while_let_loop`、grok テスト `model_defaults_present` の `const_is_empty`=const 配列を空にする回帰を弾く意図的アサート）。trust-critical / 意図的コード温存のため、**安易に外して writeln! 化やリファクタしない**。

## 仕様

アーキテクチャ・UI・キー入力・AI 連携・設定・エラー挙動・既知の制約・**実装ノート/落とし穴**の詳細は **[SPEC.md](./SPEC.md)** を参照。

## 信頼の根幹

SSH でサーバを管理する道具なので、**ユーザが画面で承認したコマンド = サーバで実行されるコマンド**を保ち、**サーバ側に勝手な書き込みをしない**ことが大原則。

避けるべき行為: AI 提案コマンドのラップ・変形（マーカーラッパ等）/ `PROMPT_COMMAND`・`precmd`・`set +o history` 等での黙った shell 書き換え / `HISTCONTROL=ignorespace` 依存等の履歴抑制 / shell 統合シーケンスの自動セットアップ。

完了判定や exit code 取得が必要でも **passive 検出**（PTY 出力を観察するだけ）の範囲で実現し、取れない情報は諦める。

## 実装上の注意

コードから直ちに読み取れず間違えやすいルール。背景・理由・過去バグ経緯・エッジケースは [SPEC.md](./SPEC.md) § 15 を参照（CLAUDE.md=ルール、SPEC.md § 15=詳細）。trust-critical な「〜しない」は根拠が § 15 にあるので必ず守る。

端末入力 / termios（§ 15.1）:
- raw モードはセッション全体で維持（`save_terminal_settings`）。個別関数での再設定・復元をしない。
- 低レベル入力の framing は `src/input.rs` に集約。fd 0 直読みを増やさない。passthrough は `ev.raw` をそのまま PTY へ送り、`Tok::Char` を再エンコードしない。byte→Tok は golden test で固定。
- termios は `c_lflag`(ICANON|ECHO|ISIG|IEXTEN) + `c_iflag` raw 化群を落とす。`c_oflag`(OPOST) は触らない。
- パススルーの ESC/CSI/SS3 は完全な形まで読み切ってからまとめて送る。追加 byte 読みは poll(50ms) 付き（blocking にしない）。
- win32-input-mode（`ESC[Vk;Sc;Uc;Kd;Cs;Rc_`）は `input.rs` の `classify_win32_input_mode` でデコード（`classify_csi` が final byte `_` で呼ぶ純関数。`#[cfg]` を付けず golden test 対象）。Windows Terminal + PowerShell では PSReadLine がこのモードを有効化し、Ctrl+/ 等が KEY_EVENT でなくこのシーケンスで届くため（付けないと Ctrl+/ が PowerShell に素通りしミニバッファが開かない）。key-down のみ Tok 化、key-up/解釈不能は None→EscSeq に握りつぶす（二重入力防止）。**Alt/Ctrl 付きの印字文字は `Tok::Char` にせず None→EscSeq に落とす**（Unix の ESC 前置と等価。さもないと確認プロンプトで `Alt+y`/`Alt+a`/`Ctrl+Space` が承認キーとして届き未意図の実行/一括承認になる — 2026-12 Neon 指摘）。**例外: AltGr（RIGHT_ALT + LEFT_CTRL 同時）は欧州配列の正当な印字入力なので `Tok::Char` を通す**。raw は保持したままなので passthrough は生バイトを PowerShell/子 TUI へ転送し復号させる（透明性維持）。**win32-input-mode の Alt 修飾は ESC 前置でなく Cs（修飾状態）ビットで届くため、`VK_RETURN`(0x0D) は Cs に Alt（LEFT 0x02 / RIGHT 0x01）があれば `Tok::Enter` でなく `Tok::AltEnter`（改行挿入）にする**（さもないと Windows で Alt+Enter が送信になる — § 15.13。実測 `ESC[13;28;13;1;34;1_`=Alt+Enter / `ESC[13;28;13;1;32;1_`=素の Enter。golden test 対象）。例外: 修飾キー単体イベント（Ctrl/Shift/Alt 等、down/up とも）は `Tok::Win32Modifier` にして passthrough が破棄・転送しない（転送すると Ctrl+/ エントリで down だけ子へ届き「子シェルが Ctrl 押しっぱなし」になり、以後の kill_line/refresh_prompt の ESC/`\r` が Ctrl 修飾扱いで無視される — § 15.13。文字キーは自身の Cs フィールドで修飾を運ぶので破棄しても壊れない）。

確認プロンプト y/n/A/q/e（§ 15.2）:
- **1 キー即確定**（`read_confirm_key(enter_all)`）。Space=このコマンド 1 件だけ実行(Yes)、`y`=同じく 1 件実行、`n`=1 回スキップ、`a`/`A`=残り自動承認、`q`=残り中止(follow-up あり)、Ctrl+C/Ctrl+D=残り中止(AI に問わない)、**ESC=`n`**。未知キーは無視して再読み取り。**ESC を Ctrl+C 系 abort に戻さない**。
- **確認プロンプトの Ctrl+/ は「残りコマンド中止（AI に問わない = Ctrl+C と同じ後始末）→ シェルプロンプト復帰 → aishプロンプトを開く」**（`ConfirmChoice::OpenPrompt` → `ExecOutcome::AbortOpenPrompt` → `ConversationEnd::OpenPrompt` → `InputGate` が次の発行を 1 回だけ `InputRequest::OpenMinibuffer` に差し替え。2026-12 ユーザ要望）。**入力スレッドが確認キー読み取りの場で直接 `show_minibuffer` を開かない**（main スレッドの終了 refresh/drain と描画が競合し、ConPTY anchor も未同期の位置で記録される）。**`open_minibuffer` フラグは再 arm で倒さない**（発行前に `PassthroughEnded` 由来の再 arm が必ず挟まる）。実行待ち中の Ctrl+/（`WaitAborted`）・エディタ内の Ctrl+/（編集キャンセル）とは別物で、そちらの挙動は変えない。
- **確認プロンプトは bracketed paste 本文を承認キーに使わない**（`read_confirm_key_impl` は `PasteStart`〜`PasteEnd` を丸ごと破棄）。貼り付けた空白=Space=Yes、先頭 `a`=All になり**未意図の実行/一括承認**になるため（信頼の根幹。2026-12 Codex レビュー指摘）。
- **Enter は残コマンド有無で意味が変わる**（2026-11 ユーザ要望で再変更）: 残コマンドあり → **All（残り全部を自動承認）**、最後／単一 → **Yes（このコマンド 1 件だけ実行）**。残コマンドあり = プロンプト `[y/n/A/q/e]`（A 大文字=デフォルト=Enter、y 小文字=1 件実行、**e=編集はキー列挙の末尾**）、最後／単一 = `[y/n/e]`（Enter=1 件実行、e は既に末尾）。echo は Enter 残あり=`A`／最後=`y`、Space=`y`（`echo_confirm` 自体は分岐を持たず、呼び出し側が渡す文字を変える）。**Space は文脈に依らず常に Yes（1 件だけ）**。Enter=All かどうかは `InputRequest::ReadConfirmKey { enter_all }` で `ui::enter_runs_all(i+1, total, skipped)` の結果を渡す（2026-09 の「Enter=常に Yes・フィールド無し」は撤回）。
- **一度でもスキップしたら、その提案の残りでは Enter=Yes（1 件だけ）に落とす**（`ui::enter_runs_all` 純関数 = 残あり かつ 未スキップ のときだけ All。2026-12 ユーザ指示）。後続コマンドがスキップしたコマンドを前提にしていることがあり（`cd` → `rm` 等）、スキップ直後の Enter で残りを一括実行させない保険。スキップ = `n`/ESC/空編集/制御文字拒否のすべて。プロンプトは `[y/n/a/q/e]`（**a 小文字 = デフォルトではない**、`a` キーの明示 All は有効）。**表示（`build_confirm_prompt`）とキー読み取りは必ず同じ `enter_all` 値を使う**（表示と挙動をずらさない）。`skipped` は `confirm_and_execute` のローカル変数で AI ターンごとにリセット。**この保険を外して「残あり = 常に Enter=All」へ戻さない**。`match_confirm_char` は Enter/Space を扱わない（`read_confirm_key_impl` の `Tok::Enter`／`Tok::Char(' ')` 分岐で判定）。
- **キー説明行はプロセス起動後「最初に確認プロンプトを出す 1 回だけ」淡グレーで Exec? の上に出す**（英語、残コマンドあり `Enter=run all  Space=run  n=skip  q=abort  e=edit`、最後／単一 `Enter=run  n=skip  e=edit`、スキップ後で残あり `Enter=run  a=run all  n=skip  q=abort  e=edit`）。**揮発（`ui::CONFIRM_HELP_PENDING` の `swap`。プロセスごとに再表示、ファイル保存しない）**。**プロンプトの上に置く**のはカーソルが `[options] ` 直後でキー入力を待ち echo するため（下に置くとカーソル移動が必要 = ConPTY 対策の原則に反する）。`build_confirm_prompt` に `show_help: bool` / `enter_all: bool` 引数（golden test 対象）。
- **Enter は `b < 0x20` 判定より先に `Tok::Enter` に分類**（golden test で固定）。
- **`echo_confirm` は `match` を持たず `write!("{c}\x1b[0m\n")` だけ。大小区別の分岐を足さない**。キャンセル(Ctrl+C/Ctrl+D)時は抜ける前に stdout へ `\n` を 1 つ出す。
- **`e`=編集は `ConfirmChoice::Edit` → main スレッド同期の `ui::show_command_editor`（picker 方式 fd0 直読み、§ 15.15）。編集結果は必ず再 `VettedCommand::vet` → `print_single_confirm_prompt` 再表示 → 再度 `ReadConfirmKey`。エディタ画面を承認画面にしない**（承認は常に confirm prompt で取る = 信頼の根幹）。`confirm_and_execute` の per-command は内側 loop + `Cow` で編集を保持。
- `show_command_editor` は `conpty_sync::set_anchor` を呼ばない / `MINIBUFFER_ACTIVE` を立てない / 履歴 push しない / `"exit"` キャンセル特例なし（`exit` へ編集して実行できる）。行編集は `read_minibuffer_line` + `LineEditOpts` を共用（`redraw_minibuffer`/grow-shrink は無変更、`classify_line_submit` は純関数）。
- 空/空白のみの編集結果は Skip（n 相当）。編集キャンセル（ESC/Ctrl+C 等）は元コマンドの再確認に戻す（abort にしない）。`[a]` 自動承認中は confirm prompt が出ないので e は存在しない。

AI コマンド実行（§ 15.3, 15.7）:
- **実行中の Ctrl+C(0x03) は実行中コマンドへ転送して中断 + 残りコマンド中止**（`ExecOutcome::Abort`、follow-up なし、両承認モードで一様）。**Ctrl+D(0x04) は対象外**（転送のみ）。
- **Ctrl+/ 完了待ち打ち切り(`WaitAborted`)は `ExecOutcome::AbortNoRefresh`**。コマンドが実行中かもしれないため、**対話終了後の `resync`/`refresh_prompt`/drain を一切行わない**（実行中コマンドの stdin へ行消去キーや Enter を送ると対話確認を勝手に Yes 確定させる — 信頼の根幹。`Abort`=Ctrl+C は中断済み=refresh する、と区別。2026-12 Neon/Codex 指摘）。`Abort` に畳み直さないこと。
- **AI 応答の `command_result_followup: false` は実行後の AI 自動問い合わせを抑制**（`q` でも抑制、欠落時 true = 従来動作）。判定基準は Claude schema description と `build_system_prompt` の**両方に同一文言**で記述（片方だけ直さない）。
- **制御文字ガードは `VettedCommand` 型**。表示・送信が `&VettedCommand` のみ受理し「**承認した物 = 実行する物**」を型で保証（撤去・迂回は型エラー）。
- **AI 応答の `commands` は `ProposedCommand{command,risk}` の配列**（`ai::types`）。**後方互換で裸文字列も受理**（custom `Deserialize`。裸文字列/risk 欠落/不明値/未知キー(旧 explanation 等)は無視 or `Risk::Yellow` 既定 = 安全側）。**`risk` は表示専用 metadata で `VettedCommand`・PTY 送信バイトには一切入れない**（信頼境界。loop index で並走、`e=編集`後も元の色を維持）。risk 4 分類（Green/Yellow/Orange/Red）は AI 由来で、**判定基準を `AI_RESPONSE_SCHEMA` の risk description と `build_system_prompt` の応答ルールに同一文言で記述**（片方だけ直さない = §15.10。drift ガードテスト `schema_and_prompt_share_risk_taxonomy` あり）。確認プロンプトは**コマンド本文だけを危険度色**（`ui::risk_color`=green108/yellow178/orange208/red196、ハードコード。ネオン原色を避けトーンダウン、緑はさらに彩度を落としたセージ 108。**aish ブランド色は紫 141**（`[aish]` プロンプト=141+暗紫背景 `48;2;35;28;50`・スピナー・`edit>`・終了メッセージ、AI 応答=淡紫 183、カーソル=`#af87ff`。2026-12 ユーザ指示でオレンジ 208 から変更し、橙 208 は警告色専用にした。**ブランド色を暖色に戻さない／橙 208 をブランド用途に使わない**。起動バナーのロゴと claude の backend 識別色 208 は据え置き — § 15.7）で描画、`Exec?` ラベルは明黄+灰背景（`38;5;228;48;5;239`。aish プロンプトの紫+暗紫背景とは前景・背景色で、confirm ブラケットの淡青とは前景色で区別）・`[y/n/A/q/e]` ブラケットは confirm_color（既定 `38;5;153` 淡青+灰背景）を維持（`build_confirm_prompt` 純関数、golden test）。`print_ai_commands` の一覧も危険度色。**コマンドごとの説明文は付けない**（表示が煩雑になるためユーザ指示で撤去 2026-09。schema/prompt からも explanation を削除）。
- **AI 由来 `message`/`commands` は描画前に制御文字を caret 可視化**（`visualize_control_line`）。**生 `println!` に戻さない**。
- **完了判定は `PromptSniffer` の passive 検出**（プロンプト形 + 200ms 静音）。

minibuffer / 打ちかけ（§ 15.4, 15.5）:
- aishプロンプト表示中は PTY 描画を抑制（`MINIBUFFER_ACTIVE`。リングバッファ記録は継続）。
- **aishプロンプトの空 Enter（空白のみ含む）は `continue`（英語固定）とみなして AI に問い合わせる**（`show_minibuffer` の `text.trim().is_empty()` アームで `AiPrompt("continue")` を送る。2026-11 ユーザ要望。§ 4.2）。**エコーは出すが ↑↓ プロンプト履歴には追加しない**（空入力のため）。無操作に戻さない。
- **`show_minibuffer` の scroll は cursor を実画面最下行に置いた全画面 LF scroll。DECSTBM region は使わない**。cursor 復元は絶対座標。**shrink branch の行クリアは撤去しない**。
- **minibuffer キャンセルは `InputEvent::MinibufferCancelled` → main loop の `refresh_prompt`**（打ちかけは消えるが未承認 submit はしない）。`show_minibuffer` 側は stdout に `\n` を出さない。
- minibuffer は bracketed paste マーカーを honor。aish 自身は `ESC[?2004h` を出さない（端末状態を変えない原則）。
- **`0x01,0x0b`(Ctrl+A+Ctrl+K) リテラルは `pty_handler.rs` 以外に書かない**（`kill_line`/`refresh_prompt` にカプセル化）。プロンプトリフレッシュ改行は必ず `refresh_prompt()`、素の `pty.write(b"\n")` を書かない（未承認 submit 防止 = 信頼の根幹）。
- AI 対話直前（`run` 冒頭）に打ちかけを消去してから drain（撤去時は pyte で再検証）。
- **`conpty_sync::resync` を呼ぶ前に必ず `kill_line()` で打ちかけを消す**（slash 結果表示後 / minibuffer キャンセル / AI 対話終了の 3 経路）。Windows ローカルの resync は空 Enter 注入なので、先に消さないと最初の空 Enter が**未承認の打ちかけを submit**する（信頼の根幹。2026-12 Neon/Codex 指摘。`kill_line` は改行を送らないので単体では何も実行しない）。
- minibuffer 履歴は `~/.aish/history` に永続化（`[history]`、既定 on、Unix は新規作成時 0600、`\n`/`\\`/`\r` エスケープの 1 行 1 エントリ、追記は単一 write、失敗は silent、`--config` 非連動）。エンコードは `src/history.rs` の純関数のみが持つ（他所で書き換えない）。追記は lock 外（mutex 保持中に IO しない）。`init` は入力スレッド spawn より前に 1 度（§ 15.16）。

`/model` `/effort` ピッカー（§ 15.12）:
- `ui::show_picker` は confirm と同じく main スレッドが fd0 直読みの同期ブロッキング関数（`InputEvent`/`InputRequest` 経由にしない）。termios 再設定はしない。stdout 専用で PTY に書かない。
- 領域は先に `\n`×N で確保→原点へ戻る相対描画（末尾改行を出さない）。DECSTBM 不使用。終了時 `\x1b[<L-1>A\r\x1b[0J` で消去。ナビは純関数 `picker_step` に分離し golden test。
- 候補解決は backend ごと `available_models`/`available_efforts` = static list > 取得コマンド > 組み込み既定（`common::resolve_option_list`）。取得コマンドはピッカーを開く時だけローカル実行。effort 既定は claude/codex/copilot のみ、model 既定は全 native backend（generic は recipe 由来のみ）。
- モデル一覧コマンドはほぼ無いので動的取得は原則不可（例外: cursor は `cursor-agent models` を持つが要 auth・出力形式未実測のため組み込み自動取得はせず `models_command` 例に留める — § 15.12）。CLI 側に「最新へ解決するエイリアス」がある backend だけ `MODEL_DEFAULTS` 先頭にそれを並べて陳腐化を防ぐ（§ 15.12）。適用済み: claude(`default`/`opus`/`sonnet`/`haiku`/`fable`) / cursor(`auto`) / copilot(`auto` — 公式 CLI リファレンス準拠で 2026-12 に採用、実機未検証) / qwen(`qwen3-coder-plus`/`flash` ローリング tier)。これら先頭のエイリアスは消さない。grok の `MODEL_DEFAULTS` に `-latest` エイリアスを置かない（xAI の `-latest` は modelname 単位でしか解決せず、改番で陳腐化回避に効かないため）。codex/gemini/antigravity/REST 2 種も最新解決エイリアスが無く（codex は `(default)` 未指定で代替、gemini `-latest` は experimental で不採用、REST はモデル ID 直渡し）、`MODEL_DEFAULTS` は best-effort スナップショットのまま = 陳腐化回避は `(default)` エントリ / `models_command` / リリース更新に委ねる。スナップショットの更新内容は git log、backend ごとの据え置き理由は SPEC.md § 15.12。
- `/model` `/effort` は常に `Some(...)` を返す。引数なし=ピッカー、`-`/`clear`=クリア、その他=検証せず set。
- `/ai` も引数なし=ピッカー（候補は `main::ai_picker_kinds`=native 全種 + generic、現 backend を初期選択）。**並びは `AI_PICKER_PRIORITY`（claude → codex → antigravity → gemini → opencode）を先頭に寄せ、残りは `--list-providers` と同順**（ユーザ指示 2026-12。`--list-providers` の並び・`auto_detect_order` とは独立で、そちらは変えていない。gemini は個人向け提供終了のため antigravity の下、API キー/企業ライセンス用に候補には残す）。候補をインストール有無で絞らない（全候補の `--version` は遅い。確認は選択後の 1 件だけ）。

platform 層 / Windows（§ 15.13）:
- 低レベル端末操作（raw mode・poll 付き 1byte 読み・端末サイズ・DSR・リサイズ・Ctrl+C 検出・PID 生存確認）は `src/term/` に集約。ui.rs 等で libc / Console API を直接叩かない。term/unix.rs は ui.rs からの純移動でロジック変更禁止（§ 15.1 の termios ルール準拠）。
- Windows 入力は `ReadConsoleInputW` ポンプ 1 本（term/windows.rs。ReadFile/ReadConsoleW 併用禁止）。raw モードで `ENABLE_MOUSE_INPUT` も落とす（aish はマウス未使用。落とさないと `ENABLE_QUICK_EDIT_MODE` off + VT 入力モード下でマウス移動が VK=0 の KEY_EVENT/VT マウスシーケンスとして届き、入力キューへ injection され `AISH_DEBUG_KEYS` ダンプも汚す）。Ctrl+/（エントリキー）は `ctrl` 押下下で `VK_OEM_2(0xBF)` または `uChar ∈ {0x1f, 0x2f}` を 0x1f に正規化（`if unit==0` ガードより前で判定、Shift は見ない）。VK 経路=従来レコード、uChar 経路=VT 入力モードで VK=0 で届くケース(US=0x1f / JIS 等=`/`=0x2f)。native/VT 端末/RDP・Remmina・JIS 配列すべてに対応する生命線。受信不明時は `AISH_DEBUG_KEYS=1` で pump の生 KEY_EVENT(vk/char/ctrl)を stderr にダンプして実測できる。stdout の `DISABLE_NEWLINE_AUTO_RETURN` は設定しない（Unix の OPOST 不可触と同義）。**`read_stdin_byte` のブロッキング待ちで `WaitForSingleObject` が `WAIT_FAILED` を返したら `None`(EOF) を返す**（親コンソール切断時に `continue` で CPU 100% 無限スピンになるのを防ぐ — 2026-12 Neon 指摘）。
- **Windows の kill_line/refresh_prompt は ESC(0x1b)**（PSReadLine に 0x01,0x0b は効かず未承認 submit リスク）。**子が `\x1b[?9001h`（win32-input-mode）を要求した後は、合成キー（kill_line の ESC / refresh・空 Enter 注入の Enter）を win32-input-mode シーケンスにエンコードして送る**（パススルーがキーイベント列を 1 つでも転送した後は素の単独 ESC/`\r` が全て無視される — § 15.13。検出は `drain_pty` → `pty_handler::note_pty_output` の 1 点）。**非対応 conhost 向け fallback（素の ESC + Enter）は 50ms 分離を外さない**（`ESC \r` の Alt+Enter 解釈 — § 15.13）。コマンド文字列 + 末尾 `\r` は素のまま（変えるなら実測してから）。既定シェルは powershell.exe。cmd の末尾空白なしプロンプトは sniffer の `is_cmd_style_prompt` 特例（**学習させない**）。**ConPTY は最下行へスクロールで新規出現した行の末尾空白を文字で出さずカーソル移動（CUF 等）で代替する**ため、PowerShell 既定形 `PS X:\...> ` も ANSI 除去後は末尾空白なし `PS X:\...>` で届くことがある → `is_powershell_style_prompt`（`PS ` 接頭辞 + cmd 形、Windows 実行時限定、**学習させない**）で検出する（2026-10 実機報告「画面が埋まった後コマンド実行から戻らない」の実体。UNC/プロバイダ形・oh-my-posh 等カスタムプロンプトは未対応）。**WSL/SSH の Unix 系プロンプト（`user@host:~$` / `root@host:~#`）も同じくスクロール時に末尾空白が `\x1b[K\x1b[1C` に代替され ANSI 除去後は終端文字止まりで届く → 生末尾が CUF（`\x1b[{n}C`）で終わっていれば末尾空白ありと同じ扱いにして終端文字で判定する**（`ends_with_cursor_forward`、`matches_prompt` が Windows 実行時限定で併用、`PromptSniffer` は raw 末尾も保持。2026-10 実機報告「WSL で `a` 承認後 Enter を押さないと次コマンドへ進まない」の実体。通常の出力行は末尾 CUF を持たないので誤検出しにくい。golden test はプローブ採取の実バイトで固定）。**コマンド実行完了待ち中の Ctrl+/ は待機打ち切り**（`CommandWait::WaitAborted`: 0x1f は PTY へ転送せず、残りコマンド中止・follow-up なし・anchor 更新なし、1 行通知のみ）= sniffer がプロンプトを見失った時の唯一の救済路なので撤去しない。
- 実端末 cursor 位置は Windows では `term::cursor_position()`（Console API）。DSR は win32-input-mode 下で応答が入力に混入するため使わない（minibuffer は cursor_position → DSR の順で fallback、Unix は従来どおり DSR。§ 15.13）。
- **ConPTY 再同期（`src/conpty_sync.rs`、§ 15.14）**: Windows では aish の直接描画で実画面と ConPTY 内部モデルが行ズレし、PSReadLine の絶対座標描画が AI 応答等を上書きする。対策として「同期している瞬間」の cursor を anchor に記録（minibuffer 入口 + コマンド完了時）し、**PTY 表示再開の境目（コマンド送信前 / 対話終了 refresh 前 / minibuffer キャンセル / slash 表示後）で `conpty_sync::resync(pty, pty_rx, ring_buffer)`** を呼ぶ。**ローカルシェルは空 Enter 注入（実 cursor 行 − anchor 行 個）で ConPTY モデル側を実画面まで進める — 実画面には書かない = スクロール位置を動かさない（出力は非表示・記録のみ）。リモート (SSH) は入力を注入しない原則のため従来の全画面 LF 退避に fallback**（許可は `set_empty_enter_injection`、main が spawn 時に設定）。**resync 呼び出しと anchor 記録点を撤去しない / Unix は `cursor_position()`=None で自動 no-op（cfg 分岐を足さない）**。`resync()` が true（= aish が何か描いた）ならコマンド送信前に refresh_prompt + 150ms 待ち + drain 表示でプロンプトを描かせる。**`run()` 末尾 drain の `skip_leading_newline` は `cfg!(unix)` 限定**（Windows で畳むと off-by-one 再発）。リサイズ時は `clear_anchor()`。
- Windows の自己更新（`--update`）は Unsupported を維持。ただしエラーで落とさず、同梱インストーラ `install.ps1` を使う PowerShell one-liner を表示して `Ok(())` で終える（`run_update` 冒頭で `cfg!(windows)` 分岐 → `windows_update_hint()`。Windows は `--update`/`--prerelease` の指定を見ず両チャネルのコマンドを併記（ユーザが選ぶ）: prerelease 含む最新=`irm … | iex`、stable=`& ([scriptblock]::Create((irm …))) -Stable`）。Windows インストーラは repo 直下の `install.ps1`（+ ラッパ `install.cmd`）に集約（raw URL `…/main/install.ps1` で常に最新。arch 判定→最新リリース取得→`Get-FileHash` で sha256 検証→`%LOCALAPPDATA%\Programs\aish` 配置→PATH 追加。既定=`/releases[0]`、`-Stable` で `/releases/latest`）。手打ちの `$tag` 展開コマンドを README/hint に散らさない（空変数で HTML が落ちる事故防止）。既存 `aish.exe` の置換は「old を一意名で rename 退避 → 新 exe を Move → 残存 `*.old` を best-effort 削除」（`Move-Item -Force` は既存ファイルで `ERROR_ALREADY_EXISTS` を投げ、実行中 exe は上書き不可。ロック中 exe でも rename は可能なのを利用）。退避名は必ず一意（`aish.exe.<random>.old`）にする（`Rename-Item -Force` も既存ターゲットは上書きせず、前回の残存 `aish.exe.old` がロック中だと削除も rename も失敗するため。固定名で衝突する事故を防ぐ）。Windows バイナリ（x86_64/aarch64 の生 exe + zip）は release に同梱済み（`release.yml` の matrix）。

drain / 入力スレッド（§ 15.6）:
- PTY 吸い出しは全て `pty_drain::drain_pty` 経由（手書き try_recv ループを再導入しない）。通常動作中は PTY 出力に独自文字列を挿入しない。
- 入力スレッド再開は `InputGate` + `rearm_on_drop()` RAII guard（idle に戻る arm の入口で取得。手書き arm 呼び出しを増やさない）。
- **`InputGate` の発行条件は「50ms 静音 または arm から 500ms 経過（`PASSTHROUGH_MAX_WAIT`）」**。上限を外すと連続出力中に入力スレッドが再開されず Ctrl+C / Ctrl+/ が効かなくなる。**`armed_at` を `note_pty_output` で更新しない**（上限が効かなくなる）。50ms 静音待ちも外さない（直前の `PassthroughEnded` を先に消費させる緩衝 — § 15.17）。
- **AI CLI への stdin 書き込みは専用スレッド**（`run_cli_capture_stdout_env`）。読み取りスレッド起動前の同期 `write_all` に戻さない（大きな prompt + 子の先行出力でパイプが相互に詰まり Ctrl+C も効かなくなる）。書き込みスレッドは join しない（§ 15.17）。

AI からの選択式の質問（§ 15.18）:
- **AI 応答の `question`（任意、`ai::Question{text,options,multiple}`）= ユーザに選択肢から選ばせる**。`multiple=false` はラジオ（↑↓ + Enter）、`true` はチェックボックス（Space で切り替え + Enter）。**選択は実行ではない**: 回答は次ターンの user prompt（`build_question_answer_text`）として AI に送るだけで、選択からコマンドを組み立てて PTY へ送ることは絶対にしない（コマンドは必ず次の応答の `commands` → confirm prompt を通す = 信頼の根幹）。**質問ピッカーを承認画面にしない**（`y` 等の文字キーで確定させない、単一選択の Space は無視）。
- **`question` がある応答の `commands` は無視する**（表示・記録・実行のどこにも出さない。答えで提案が変わるはず = 実行しない側。ユーザ指示 2026-12）。`run()` の `commands` ローカル（question ありなら空スライス）を使い、`response.commands` を直接参照しない。
- **`question` の欠落・不正は `None`（= 従来動作）に倒し、応答全体の parse を失敗させない**（`Question::from_value` + `deserialize_question_lenient`。JSON Schema を強制できない backend 対策）。
- **`question` の使い方は `AI_RESPONSE_SCHEMA` の description と `system_prompt_rules` に同一文言**（片方だけ直さない。drift ガード `schema_and_prompt_share_question_rules`）。schema の `required` には入れない（任意項目）。
- 選択肢の末尾に **「その他（自由入力）」= `QUESTION_OTHER_LABEL`（英語固定 `Other (type your answer)`）を UI が自動追加**（AI には options に含めさせない）。選ぶと行エディタ `show_line_editor`（`show_command_editor` と共用。同じ制約 = anchor 記録なし / `MINIBUFFER_ACTIVE` なし / 履歴 push なし）で自由文を受け、取消・空入力は選択状態を保ってピッカーへ戻る。**複数選択で何も選ばず Enter = 「該当なし」として AI に送る**（キャンセルではない）。Esc / Ctrl+C / Ctrl+D = 取消 = AI に問わず対話終了（通常の終了 refresh）。
- 質問ピッカー `show_choice_picker` は `show_picker` と同じ方式（main スレッド fd0 直読み・`\n`×N で領域確保 → 相対描画・DECSTBM 不使用・stdout 専用）。**各行は必ず `truncate_to_width` で端末幅未満に切り詰める**（1 項目 = 1 行前提の相対描画が、AI 由来の長い選択肢の折り返しで崩れるため）。選択肢・質問文は `visualize_control_line` で可視化。**bracketed paste 本文は選択キーに使わない**（貼り付けの改行で意図しない回答を送らない）。ナビは純関数 `choice_step`（golden test）。

その他 UI（§ 15.8）:
- AI 応答ラベルは `[backend/model/effort]> `（`print_ai_message` → 純関数 `format_backend_label`）。model/effort は明示選択済みの欄だけ `/` 連結し None 欄は省略（スピナー `Spinner::start` と同じ省略方針。CLI 内部デフォルトは取得不能なので表示しない）。ring_buffer 注釈の `[ai/<kind>]>`（`record_ai_exchange`）とは別物で書式を変えない。
- 起動バナーは Unix / SSH では PTY spawn より前、Windows ローカルシェルでは spawn 後の初期バースト処理（`main::windows_local_startup`）内で描画する（ConPTY は spawn 直後に全画面クリア `\x1b[2J\x1b[H` を必ず emit するため spawn 前のバナーは消える — § 15.14。バーストを非表示で吸収 → クリーンならバナーを現在の cursor 位置へインライン描画（実画面の退避・全画面スクロールはしない = スクロール位置を動かさない）+ 実 cursor 行−1 個の空 Enter 注入で ConPTY 座標を整合、混入ありなら従来動作へフォールバック）。空 Enter 注入はローカルシェル限定、リモートには送らない。
- PowerShell 系のローカル子シェル（`powershell`/`pwsh`）は `-NoLogo` を付けて spawn する（`pty_handler::is_powershell_shell` で shell 名を検出）。付けないと子 PowerShell が自分の起動ロゴ（`Windows PowerShell` / Copyright / 更新通知）を再出力し、その行数ぶんビューポートがスクロールして aish 起動バナーが画面外へ押し出される（2026-08 実測。「バナーが消える」の実体は上書きでなくスクロールアウト）。プロンプト形（`PS C:\...> `）は変えないので `PromptSniffer` に影響しない。cmd/他 shell には付けない。
- PTY 出力の実測は `AISH_DEBUG_PTY=1`（`drain_pty` が生チャンクを escape して stderr にダンプ。aish→PTY の書き込み側も `[aish-pty-w]` で対にダンプ（`debug_pty_write`）。`AISH_DEBUG_KEYS` と対で既定無効・stderr 出力。ConPTY のカーソル位置指定シーケンス調査用。`/tmp` ログの `AISH_DEBUG` とは別で Windows でも `2> pty.log` で取れる）。
- TUI(vim/less/top) 終了後は aish から何も出さない。Shift+Enter 非対応（改行は `Alt+Enter`）。IME の未確定文字(preedit) は取得不能。

ring_buffer / backend（§ 15.9）:
- 未送信 cursor は backend ごと独立（`get_unsent_for`/`mark_sent_for`、sent_marks は `HashMap`）。新規 native backend は `all_native()` に追加（enum 名 ≠ 実行ファイル名なら `binary()` に分岐）。
- `BackendKind::parse` は native → generic registry の 2 段。`main::run` は Config::load → `init_generics` → parse の順序を守る。
- 選択 backend が未インストールなら `ai::auto_detect_backend()` で実在する AI CLI にフォールバック（探索順 = `auto_detect_order()`: Claude→Codex→Antigravity→Gemini→copilot→cursor→qwen の固定順。**Antigravity を Gemini より先に試す**（Gemini CLI は 2026-06 に個人向け提供終了 = 両方入っている環境で動かない Gemini を選ばないため。ユーザ指示 2026-12。逆順に戻さない） → generic registry 順。REST backend の Cloudflare/Nvidia は binary=curl で誤検出するため除外。Grok も除外（バイナリ名が `@vibe-kit/grok-cli` と衝突しうるため明示 `--ai grok` 限定））。順序は純関数で golden test 固定。切替時は `println!` で 1 行通知（raw モードでも OPOST/newline-auto-return 前提で桁ズレしない）。1 つも無ければ `ai::install_guide(color)`（先頭 `No AI agent found. Please install one:` + `  ▸ 名前` / 次行 `      URL` の箇条書き、`auto_detect_order` と同じ 7 種を人気順）を Err で返す（他の Err と同じく main が `Error:` プレフィックス付きで出力）。着色は `main::stderr_use_color()`（stderr が端末 かつ `NO_COLOR` 未設定）で決定し、true のとき install_guide が名前太字/URL 淡色、main が `Error:` を赤字にする（非 TTY/NO_COLOR は無装飾）。URL 一覧と layout は `install_guide()` が唯一の定義（golden test `install_guide_lists_all_backends`)。
- AI 応答の注釈記録は `record_ai_exchange` 経由（append → `mark_sent_for(current)` の順序不変条件）。`/clear` は `mark_sent_all()`（AI CLI 内部 session は current のみリセット）。

AI backends（§ 15.10）:
- Claude: 毎ターン守らせるルールは system prompt でなく `--json-schema` の description に書く（system prompt は初回のみ）。Claude の system prompt に JSON 単独出力指示を入れない（`build_system_prompt_claude` = `system_prompt_rules`、出力形式は `--json-schema` が強制。JSON 指示付きの `build_system_prompt` は schema 非対応 backend 用）。schema は `common::AI_RESPONSE_SCHEMA` に集約し grok と共有（description を直すと両方に効く）。独立コマンドは `;` 連結せず `commands` 配列に分割（`&&`/`||`・制御構文内の `;` は維持）。
- Claude `--disallowedTools` は `MANDATORY_DENY`(Bash/Edit/Write) を常に union し args 末尾で push（前方へ戻したり union を外したりしない）。
- **`common::write_log` は新規作成時 0600（Unix）、CLI 引数ログは `redact_secrets` で `Bearer <token>` をマスクしてから書く**（`[log] enabled` 時に Cloudflare/NVIDIA の `Authorization: Bearer` が平文で残るのを防ぐ — 2026-12 Neon/Codex 指摘）。
- **`parse_ai_response_lossy` は釣り合う JSON オブジェクト候補を出現順に試し、最初に AiResponse として parse できた物を採る**（`json_object_candidates`）。前置き文中の `{host}` 等で誤抽出しないため。`extract_json`(最初の 1 個だけ)の契約は他 backend が依存するので変えない。
- **cursor は `--trust` 常時 + `--mode plan`、copilot は `-p` 無し + 四段 deny。`--yolo`/Run Everything 系は絶対に付けない**（固定埋め込み、config 不可）。
- Generic backend（ユーザの新規 `[[ai.providers]]`）は安全フラグを自動付与しない（recipe 著者が明示する）。
- 組み込みデフォルト recipe は `config::builtin_providers()` 1 関数に集約し、安全フラグを `args` に焼き込んで同梱（generic 原則の例外）。read-only/plan 相当を強制できない CLI は同梱しない。ユーザ上書きは同名エントリのフィールド単位マージ（`args`/`env` は丸ごと置換）。registry へ渡すのは `resolved_providers`。
- **OpenCode（`opencode`）は generic recipe として同梱**。read-only は `OPENCODE_CONFIG_CONTENT` env 注入（recipe の `env` フィールド → `run_cli_capture_stdout_env`）+ deny 付き専用 agent `aish`（task/todowrite/skill も無効化）で強制（v1.18.30 で再検証済み。残ツールは glob/grep/read/webfetch/websearch）。**`--auto` は絶対に付けない / `--agent plan` に変えない**（plan agent は ask ベースで headless ハング。経緯は SPEC.md § 15.10）。
- Cloudflare Workers AI は native backend `cloudflare`（`src/ai/cloudflare_workers_ai.rs`）。REST を `curl` 経由で叩き HTTP クレートを足さない。`binary()`="curl"。認証は環境変数のみ（config 不可）。呼び出し名 `cloudflare`、設定セクション/ファイル名は `cloudflare-workers-ai` 系。curl は `-f` を付けず `success` を見る。session 無し（内部 history）。
- NVIDIA NIM は native backend `nvidia`（`src/ai/nvidia_nim.rs`、cloudflare と同方式の curl REST）。認証は環境変数 `NVIDIA_API_KEY` のみ（config 不可）。呼び出し名 `nvidia`、設定セクションは `nvidia-nim`。成功判定は `choices` の有無（NIM のエラーは JSON とは限らない: 存在しない model は素のテキスト "404 page not found"）。
- AI CLI 失敗表示は `conversation::format_ai_error` に集約。claude の `[claude-code:<tag>]` stderr マーカーは `claude_error_tag`/`claude_error_hint`（純関数 + golden test）で `Claude Error: <tag>` 見出し + 種類別ヒントに分岐。未知 tag はヒント無しで原文のみ、マーカー無しは従来の汎用文言（login or usage limit）を維持。**claude が非ゼロ終了かつ stderr 空のときは stdout の結果 JSON（`is_error:true` の `result`）を失敗理由として表示する**（`claude::cli_error_result` 純関数 → `AiError::CliReported`。汎用文言は足さず、制御文字は caret 可視化。認証切れ等は stderr でなく stdout にだけ理由が出るため — § 15.10。stderr が非空の失敗は従来経路のまま変えない。**文面が `/login` を案内しているときだけ補足 1 行 `LOGIN_COMMAND_HINT` を添える**（aish の `/login` は AI への通常プロンプトでログインできないため。判定は純関数 `mentions_login_command`、URL・`claude auth login` は対象外）。）model エラー本文の `{"model":"<v>"}` が native backend 名と一致したら `backend_name_confusion_hint` が `--ai <v>` を追加提案（`--model grok` のように backend 名を `--model` に渡す取り違え対策。generic 名は init 前で列挙不可のため native のみ）。
- **Antigravity (`antigravity`) / Grok (`grok`) は gemini/qwen と同型の system-prompt-only native backend**（`src/ai/antigravity.rs` / `src/ai/grok.rs`）。read-only/plan の permission-layer 強制は headless で無いが、**native backend は歴史的に system-prompt-only 姿勢を許容**（read-only 強制必須は builtin generic recipe の話。信頼の根幹＝サーバ保護はコマンド承認 UI が担保し backend の read-only 有無に非依存、というユーザ合意 2026-08）。prompt は stdin 渡し・lossy parse・内部 history。**`--dangerously-skip-permissions`/`--always-approve`/`--permission-mode bypassPermissions` 等の auto-approve 系は絶対に付けない**。Antigravity（`agy` v1.5.24 で実測、2026-12）: 呼び出し名 `antigravity`・実行ファイル `agy`（`binary()` で分岐）・**headless は stream-json 入出力（`--input-format stream-json --output-format stream-json --disable-slash-commands`）。`-p`/`--print` は使わない**（agy 1.5.24 で `-p` が引数必須化し stdin prompt が壊れる＝旧実装のバグ）・**prompt は stdin に 1 行 NDJSON `{"event":"user","message":{"role":"user","content":...}}`（`build_stream_input`）・応答は stdout NDJSON 末尾の `{"event":"result","result":{status,response}}` を `extract_stream_response` で取り出し SUCCESS の `response` を `parse_ai_response_lossy` へ（ERROR は surface）**・model `--model`（素のファミリ slug `gemini-helium` / `gemini-4-neon/carbon/hydrogen`。`agy models` の slug は effort 焼込形だが素 slug + `--effort` で agy が受理。`gemini-helium` は agy 1.6.2 バイナリ内文字列のみで確認した best-effort）・effort `--effort`（native、`none/low/medium/high/xhigh/max`（agy 1.6.2 `--help` 実測で `none` 追加）。Carbon は low/medium/high のみ）・resume `agy --continue`・auto_detect は Gemini より先（Codex の直後）。Grok（公式 xAI CLI `grok` v1.0.25 で実測、2026-09）: 呼び出し名=実行ファイル `grok`・**prompt は `grok --prompt-file /dev/stdin`（Unix、複数行/ARG_MAX 安全）/ `-p <prompt>` 引数（Windows、`/dev/stdin` 不可のため）。`-p` 単独＋stdin は不可**（公式の `-p/--single` は PROMPT を引数値として要求し stdin を読まない＝旧実装のバグ）・model `-m`・**effort `--reasoning-effort`（別名 `--effort`、値 `low/medium/high/xhigh`、`EFFORT_DEFAULTS`）を send で適用**・**model 一覧は `grok models` を実行してパース（`parse_grok_models`=`*`/`-` 行の先頭トークン抽出、未ログイン/失敗は `MODEL_DEFAULTS` に fallback）**・**出力は claude と同じ `--json-schema`（`common::AI_RESPONSE_SCHEMA` を共有）で構造化強制し封筒 `text` を `parse_grok_response` でパース（失敗時 lossy fallback）。schema description を直すときは claude/grok 両方に効く**・resume は内部履歴で代替（CLI の `-r/--continue` は不使用）・auto_detect 除外（`@vibe-kit/grok-cli` 名衝突、`which -a grok` 確認を促す）。背景は SPEC.md § 15.10。

セルフアップデート（§ 15.11）:
- `aish --update` は `--stable`(既定=`/releases/latest`) / `--prerelease`(`/releases[0]`) の 2 チャネル。この向きを逆にしない。prerelease は Cargo.toml の `version` にも識別子(`0.9.0-rc.1`)を含める。
- 更新バイナリの tmp はインストール先と同一ディレクトリに置き `rename()` で原子置換。`/tmp` 経由 + copy fallback にしない。
- prerelease タグ(`-` 付き)の rpm パッケージは `release.yml` の rpm step で version の `-`→`~` に変換してから `cargo generate-rpm` に渡す（RPM version は `-` 不可。変換しないと Linux ジョブが落ち release 全体が失敗する）。deb は `-` を許容するので変換不要。

## 開発フロー

明示依頼された作業のフロー（「信頼の根幹」を守る運用ルール。デフォルトの「commit は明示要求時のみ」を上書き）:

- **プロンプトが疑問文で終わるなら質問であって作業依頼ではない**。勝手に修正せず、答えて必要なら修正案を提示し指示を待つ。
- **ソース修正前に、仕様・要件の疑問点は全て必ずユーザに確認**。曖昧な前提で進めない。
- **新しい仕様 / 落とし穴 / 不変条件を導入したら同じ作業内でドキュメント追記**: CLAUDE.md に **1 行ルール**、背景・理由・経緯は SPEC.md § 15（住み分けを保つ）。typo・cosmetic refactor・既存仕様内の小修正は対象外。迷ったら追記する側に倒す。
- **完了時、コード変更 + CLAUDE.md / SPEC.md 追記を 1 commit に自動作成してよい**（都度確認不要）。**メッセージは短く自動生成**（`Feat:`/`Fix:`/`Refactor:`/`Docs:`/`Chore:` + 1 行。body は原則なし）。
- **PR は一切作らない**（`gh pr create` 等を提案しない）。
- **push は別途ユーザに確認する**。
- **タグ付け**: `git tag` + `git push origin main "v<version>"` で GitHub Action がリリース。**`git push --tags` は使わない**（未公開のローカルタグまで送られ、そのタグぶんの Release workflow も起動する — 2026-12 に v1.6.0 が巻き込まれた。詳細は `/release` スキル § 5）。`git push` は自動で行わない。
- **リリースの既定チャネルは prerelease**。ユーザが「stable / 安定版」と明確に指示しない限り、新バージョンは prerelease（ハイフン付き識別子 or `gh release edit --prerelease --latest=false`）にする。安定版は明示要求時のみ（詳細は `/release` スキル § 1）。
- **`cargo install --path .`（`~/.cargo/bin/aish` への配置）はしない**。ユーザ環境の実体は `/usr/local/bin/aish` で、`~/.cargo/bin/aish` と二重になるとデバッグでどちらが動いているか紛れて不便なため（ユーザ指示 2026-09）。ローカルに dev ビルドを入れて検証したい場合は `/usr/local/bin/aish` を上書き（`cargo build --release && sudo install -m 755 target/release/aish /usr/local/bin/aish`）する。

## 設定ファイル
- `~/.aish/config.toml` (TOML)。`--config <path>` で変更可能。サンプルは `config.toml.example`。
