use super::types::{AiError, AiResponse};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

// Ctrl+C 検出 (旧 check_stdin_cancel) は crate::term (platform 層) に移動。
use crate::term::check_stdin_cancel;

/// stdout から最外のJSONオブジェクトを抽出する。
/// claude CLIがJSON前後にテキストを出力する場合に対応。
pub(crate) fn extract_json(s: &str) -> Option<&str> {
    let start = s.find('{')?;
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escape_next = false;
    for (i, ch) in s[start..].char_indices() {
        if escape_next {
            escape_next = false;
            continue;
        }
        match ch {
            '\\' if in_string => escape_next = true,
            '"' => in_string = !in_string,
            '{' if !in_string => depth += 1,
            '}' if !in_string => {
                depth -= 1;
                if depth == 0 {
                    return Some(&s[start..start + i + 1]);
                }
            }
            _ => {}
        }
    }
    None
}

/// ~をホームディレクトリに展開する
pub(crate) fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest).to_string_lossy().to_string();
        }
    }
    path.to_string()
}

/// ログエントリをファイルに追記する。log_pathがNoneなら何もしない。
pub(crate) fn write_log(log_path: &Option<String>, entry: &str) {
    let path = match log_path {
        Some(p) => p,
        None => return,
    };
    let path = std::path::Path::new(path);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        // ログに認証トークン等が混ざる可能性があるため所有者のみ読める 0600 で作る
        // (既存ファイルの perm は変えない。新規作成時のみ)。
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut file) = opts.open(path) {
        let now = timestamp_local();
        let _ = writeln!(file, "=== {now} ===");
        let _ = writeln!(file, "{entry}");
        let _ = writeln!(file);
    }
}

/// ログ出力用に機密トークンをマスクする。`Bearer <token>` の直後のトークンを `***` に
/// 置換する (AI ログ有効時に curl 引数等の `Authorization: Bearer <SECRET>` が平文で
/// ファイルに残るのを防ぐ)。純関数、テスト対象。
pub(crate) fn redact_secrets(s: &str) -> String {
    const NEEDLE: &str = "Bearer ";
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find(NEEDLE) {
        out.push_str(&rest[..pos + NEEDLE.len()]);
        let after = &rest[pos + NEEDLE.len()..];
        // トークン本体 = 空白・クォート以外が続く範囲。そこまでを伏せる。
        let end = after
            .find(|c: char| c.is_whitespace() || c == '\'' || c == '"')
            .unwrap_or(after.len());
        out.push_str("***");
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// ローカルタイムのタイムスタンプを返す (YYYY-MM-DD HH:MM:SS)
pub(crate) fn timestamp_local() -> String {
    use std::time::SystemTime;
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // ローカルTZオフセットを取得 (platform 層)
    let offset = crate::term::local_utc_offset_secs(now as i64);
    let local = now as i64 + offset;
    let secs = local % 60;
    let mins = (local / 60) % 60;
    let hrs = (local / 3600) % 24;
    let days = local / 86400;
    let (y, m, d) = days_to_ymd(days);
    format!("{y:04}-{m:02}-{d:02} {hrs:02}:{mins:02}:{secs:02}")
}

fn days_to_ymd(days: i64) -> (i64, i64, i64) {
    // Algorithm from http://howardhinnant.github.io/date_algorithms.html
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

/// 引数をシェル表示用に結合する（スペースを含む引数はクォート）
pub(crate) fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.contains(' ') || a.contains('"') || a.contains('\n') {
                format!("'{}'", a.replace('\'', "'\\''"))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Claude Code 用の system prompt = 役割・安全制約・応答ルール (`system_prompt_rules`)。
/// 安全制約は `--disallowedTools` との二段構え。出力形式は `--json-schema` (`AI_RESPONSE_SCHEMA`)
/// が構造化出力として強制するので、JSON 単独出力指示 (`JSON_OUTPUT_INSTRUCTIONS`) は付けない。
pub(crate) fn build_system_prompt_claude(prompt: &str, language: &str) -> String {
    system_prompt_rules(prompt, language)
}

/// AI 応答の JSON Schema (`--json-schema` 対応 backend が構造化出力を強制するのに使う)。
/// claude と grok が共有する。**schema description の毎ターンルール (特に command_result_followup
/// の判定基準) は `build_system_prompt` の同項と同一文言に保つこと** (片方だけ直さない = CLAUDE.md
/// § 15.10 の不変条件)。トラスト上重要: 「承認した物 = 実行する物」の commands 分割規約もここに書く。
pub(crate) const AI_RESPONSE_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "message": { "type": "string", "description": "ユーザへの説明" },
    "commands": {
      "type": "array",
      "items": {
        "type": "object",
        "properties": {
          "command": { "type": "string", "description": "実行を提案するコマンド本体" },
          "risk": { "type": "string", "enum": ["Green", "Yellow", "Orange", "Red"], "description": "危険度: Green=サーバに影響を与えないReadOnly(軽負荷なログ表示・ファイル検索)、Yellow=再起動等の一時的なサービス停止の可能性、または大量のログ/ファイル検索等の高負荷、Orange=サーバ設定の変更(設定ファイルの書き換え・config変更)、Red=不可逆(ファイル削除・DBレコード削除・設定削除)。迷う場合は安全側(より高いリスク)を選ぶ。" }
        },
        "required": ["command", "risk"]
      },
      "description": "ユーザに実行を提案するコマンドのリスト。各要素は command(コマンド本体)・risk(危険度)を持つオブジェクト。message 本文で実行コマンドを提示したら同じものを必ずここにも入れる(本文だけに書かない)。独立した複数のコマンドは ; で1つに連結せず配列の別要素に分割する(ただし &&・|| や for/while/case 等の制御構文内の ; は1コマンドとして維持)。1つのコマンドが複数行になる場合(heredoc やスクリプト等)は無理に1行へ詰めず改行を保持して1要素にする。提案すべきコマンドが無ければ空配列。"
    },
    "command_result_followup": {
      "type": "boolean",
      "description": "提案コマンドの実行後、その出力を見て分析・調査・操作を続行する必要があるなら true。ユーザにコマンドを教える・提示するだけで出力の確認が不要なら false。"
    },
    "question": {
      "type": "object",
      "properties": {
        "text": { "type": "string", "description": "ユーザへの質問文" },
        "options": { "type": "array", "items": { "type": "string" }, "description": "選択肢。2〜6個、各1行の短い文にする。" },
        "multiple": { "type": "boolean", "description": "複数選択させるなら true、1つだけ選ばせるなら false。" }
      },
      "required": ["text", "options", "multiple"],
      "description": "ユーザに選択肢から選んでもらう必要があるときだけ付ける(不要なら省略する)。答えによって提案コマンドが変わる場合に限って使い、自分で妥当に判断できることは聞かない。question を付けた応答の commands は無視されるので空配列にする。「その他(自由入力)」の選択肢は自動で追加されるので options に含めない。ユーザの選択は次のターンの入力として届く。"
    }
  },
  "required": ["message", "commands", "command_result_followup"]
}"#;

/// JSON 単独出力指示。JSON Schema を強制できない backend だけが使う。
const JSON_OUTPUT_INSTRUCTIONS: &str = "出力フォーマット: 必ず以下の JSON だけを 1 つ出力してください。\
     前後に説明文・コードフェンス・追加テキストを付けないでください。\n\
     {\"message\": \"ユーザへの説明\", \"commands\": [{\"command\": \"提案コマンド\", \"risk\": \"Green\"}], \"command_result_followup\": true}\n\
     追加のコマンド提案が不要な場合は commands を [] にしてください。\n\
     実行したいコマンドがあれば必ず commands 配列に入れてください。\
     message 中にコマンドの説明やコードブロックが出てきても構いませんが、\
     実行を意図したコマンドは必ず commands 配列に含めてください。";

/// 既定の system prompt。JSON Schema / ツール禁止フラグを持たない backend (codex/gemini/qwen)
/// 向けに、安全制約と JSON 単独出力指示を埋め込む。
/// Claude では `build_system_prompt_claude` を使う。
pub(crate) fn build_system_prompt(base: &str, language: &str) -> String {
    format!(
        "{}\n\n{JSON_OUTPUT_INSTRUCTIONS}",
        system_prompt_rules(base, language)
    )
}

/// 全 backend 共通の役割・安全制約・応答ルール。
fn system_prompt_rules(base: &str, language: &str) -> String {
    let lang_part = if language.is_empty() {
        String::new()
    } else {
        format!(" Respond in {language}.")
    };
    format!(
        "{base}{lang_part}\n\n\
         役割:\n\
         - あなたはLinux/ルータ管理の専門家です。ユーザの指示に従い、実行すべきコマンドを考えて commands で提案します。\n\
         - ユーザは提案コマンドを1件ずつ確認してから自分の端末で実行します。\
         この承認を経ずにサーバで何かが実行されることが無い、というのがこの道具の安全性の前提です。\
         そのためあなた自身はツール (shell 実行・ファイル読み書き・検索・コード実行等) を使わず、\
         情報収集が必要なときもそのためのコマンドを提案してください。\n\
         - 現在の端末の内容は ```terminal``` ブロックで渡されます。\n\n\
         応答ルール:\n\
         - commands の各要素は command(コマンド本体)・risk(危険度) を持つオブジェクトにしてください。\n\
         - risk は次の4段階から選びます: Green=サーバに影響を与えないReadOnly(軽負荷なログ表示・ファイル検索)、Yellow=再起動等の一時的なサービス停止の可能性、または大量のログ/ファイル検索等の高負荷、Orange=サーバ設定の変更(設定ファイルの書き換え・config変更)、Red=不可逆(ファイル削除・DBレコード削除・設定削除)。迷う場合は安全側(より高いリスク)を選んでください。\n\
         - 独立した複数のコマンドを ; で1つに連結せず、commands 配列の別々の要素に分割してください。\n\
         - ただし &&・|| による条件付き実行や、for/while/until/case/if 等の制御構文に含まれる ; は1つのコマンドとして維持してください。\n\
         - 1つのコマンドが複数行になる場合 (heredoc やスクリプト等) は、無理に1行へ詰めず改行をそのまま保持して1要素にしてください。\n\
         - command_result_followup: 提案コマンドの実行後、その出力を見て分析・調査・操作を続行する必要があるなら true。\
         ユーザにコマンドを教える・提示するだけで出力の確認が不要なら false。省略時は true として扱われます。\n\
         - question: ユーザに選択肢から選んでもらう必要があるときだけ付ける(不要なら省略する)。\
         形式は {{\"text\": \"質問文\", \"options\": [\"選択肢1\", \"選択肢2\"], \"multiple\": false}} で、\
         options は2〜6個、各1行の短い文にする。multiple は複数選択させるなら true、1つだけ選ばせるなら false。\
         答えによって提案コマンドが変わる場合に限って使い、自分で妥当に判断できることは聞かない。\
         question を付けた応答の commands は無視されるので空配列にする。\
         「その他(自由入力)」の選択肢は自動で追加されるので options に含めない。\
         ユーザの選択は次のターンの入力として届く。"
    )
}

/// system + 過去ターン履歴 + terminal context + user prompt を 1 本のプロンプトに連結する。
/// session resume が無い backend (codex/gemini/qwen) で毎回フルコンテキストを送るための整形。
/// `history` は (user_prompt, ai_message) の時系列リスト。空でも OK。
pub(crate) fn build_full_prompt(
    system: &str,
    history: &[(String, String)],
    terminal_context: &str,
    user_prompt: &str,
) -> String {
    let history_block = if history.is_empty() {
        String::new()
    } else {
        let mut s = String::from("## これまでの会話\n\n");
        for (i, (u, a)) in history.iter().enumerate() {
            s.push_str(&format!("### Turn {}\nユーザ: {u}\nAI: {a}\n\n", i + 1));
        }
        s.push_str("## 現在のターン\n\n");
        s
    };
    let context_block = if terminal_context.is_empty() {
        String::new()
    } else {
        format!("```terminal\n{terminal_context}\n```\n\n")
    };
    format!("{system}\n\n{history_block}{context_block}{user_prompt}")
}

/// 直近 `max_turns` 件だけ残すように履歴をトリムする。
/// 古いターンから捨てる。
pub(crate) fn trim_history(history: &mut Vec<(String, String)>, max_turns: usize) {
    while history.len() > max_turns {
        history.remove(0);
    }
}

/// `extra_args` から `-m <X>` / `--model <X>` / `-m=X` / `--model=X` を検出してモデル名を返す。
/// CLI ごとの差異を気にせず単純に `-m` か `--model` を見るだけの軽量パーサ。
pub(crate) fn extract_model_from_args(args: &[String]) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "-m" || arg == "--model" {
            return iter.next().cloned();
        }
        if let Some(rest) = arg.strip_prefix("--model=") {
            return Some(rest.to_string());
        }
        if let Some(rest) = arg.strip_prefix("-m=") {
            return Some(rest.to_string());
        }
    }
    None
}

/// `/model` `/effort` ピッカーに出す候補リストを解決する。
/// 優先順位: static list 非空 → static / 取得コマンド 非空 → 実行結果 / それ以外 → 組み込み既定。
/// （`config::OptionLists` + backend ごとの組み込み既定をまとめる窓口）
pub(crate) fn resolve_option_list(
    static_list: &[String],
    command: &str,
    builtin: &[&str],
    log_path: &Option<String>,
) -> Vec<String> {
    if !static_list.is_empty() {
        return static_list.to_vec();
    }
    if !command.is_empty() {
        return run_option_command(command, log_path);
    }
    builtin.iter().map(|s| s.to_string()).collect()
}

/// 候補取得コマンドをローカルシェルで実行し stdout を 1 行 1 候補で解釈する。
/// クライアント側でのみ実行され、サーバ書き込みや承認フローには関与しない。
/// 失敗時は空 Vec（候補なし扱い）。
fn run_option_command(command: &str, log_path: &Option<String>) -> Vec<String> {
    #[cfg(unix)]
    let (program, args) = ("sh", vec!["-c".to_string(), command.to_string()]);
    #[cfg(not(unix))]
    let (program, args) = ("cmd", vec!["/C".to_string(), command.to_string()]);
    match run_cli_capture_stdout(program, &args, "", log_path) {
        Ok(out) => out
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// 子プロセスを spawn し stdin に prompt を流して stdout 全体を返す。
/// Ctrl+C でキャンセル、stderr はログに記録。
pub(crate) fn run_cli_capture_stdout(
    program: &str,
    args: &[String],
    stdin_input: &str,
    log_path: &Option<String>,
) -> Result<String, AiError> {
    run_cli_capture_stdout_env(program, args, stdin_input, &BTreeMap::new(), log_path)
}

/// `run_cli_capture_stdout` の環境変数追加版。generic recipe の `env` 用
/// (例: opencode の `OPENCODE_CONFIG_CONTENT`)。透明性のため env もログに記録する。
pub(crate) fn run_cli_capture_stdout_env(
    program: &str,
    args: &[String],
    stdin_input: &str,
    envs: &BTreeMap<String, String>,
    log_path: &Option<String>,
) -> Result<String, AiError> {
    let mut child = Command::new(program)
        .args(args)
        .envs(envs)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    if !envs.is_empty() {
        let joined = envs
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(" ");
        write_log(log_path, &format!("[env] {joined}"));
    }
    write_log(
        log_path,
        &redact_secrets(&format!("{program} {}", shell_join(args))),
    );
    write_log(log_path, &format!("[prompt via stdin]\n{stdin_input}"));

    // stdin への書き込みは専用スレッドで行う。ここで同期 `write_all` すると、子が stdin を
    // 読み切る前に stdout/stderr へ大量に書いた場合 (読み取りスレッドは未起動)、
    // 「親は stdin 書き込みで、子は出力書き込みで」互いにパイプ満杯で止まり、下の
    // Ctrl+C 判定ループにも到達できない (prompt は端末コンテキスト込みで最大 1MB 級)。
    // 子が読み切らずに終了した場合の BrokenPipe は無視する (原因は終了コードと stderr で
    // 報告される)。スレッドは join しない: 孫プロセスが stdin を握ったまま残ると join が
    // 戻らないため、書き込み完了 or エラーで自然終了させる。
    {
        let mut stdin = child.stdin.take().expect("stdin should be piped");
        let input = stdin_input.as_bytes().to_vec();
        thread::spawn(move || {
            let _ = stdin.write_all(&input);
            // drop で close → EOF
        });
    }

    let child_stdout = child.stdout.take().unwrap();
    let child_stderr = child.stderr.take().unwrap();

    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut r = child_stdout;
        let _ = r.read_to_end(&mut buf);
        buf
    });

    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut r = child_stderr;
        let _ = r.read_to_end(&mut buf);
        buf
    });

    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None => {
                if check_stdin_cancel() {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(AiError::Cancelled);
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
    };

    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();

    write_log(log_path, stdout.trim());
    if !stderr.trim().is_empty() {
        write_log(log_path, &format!("[stderr]\n{}", stderr.trim()));
    }

    if !status.success() {
        return Err(AiError::NonZeroExit { stderr, stdout });
    }

    if stdout.trim().is_empty() {
        return Err(AiError::EmptyOutput { stderr });
    }

    Ok(stdout)
}

/// テキスト中の「波括弧が釣り合う最外 JSON オブジェクト」を出現順に列挙する (純関数)。
/// 前置き文に `{...}` (例: `replace {host} with ...`) が紛れても、後続の本命 JSON まで
/// 順に試せるようにする (採用判定は呼び出し側の parse 成否)。`extract_json` の
/// 「最初の 1 個だけ」契約は他 backend が依存しているため変えず、本関数を別途用意する。
fn json_object_candidates(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut search_from = 0usize;
    for (idx, ch) in s.char_indices() {
        if idx < search_from {
            continue;
        }
        if ch == '{' {
            if let Some(obj) = extract_json(&s[idx..]) {
                out.push(obj);
                search_from = idx + obj.len(); // この object 末尾まで飛ばす
            }
        }
    }
    out
}

/// 出力テキストから AiResponse を抽出する。JSON が見つからなければ全文を message としてフォールバック。
/// JSON Schema 強制が無い backend で使う。前置き文中の `{...}` で誤抽出しないよう、
/// 釣り合う JSON オブジェクト候補を出現順に試し、最初に AiResponse として parse できた物を採る。
pub(crate) fn parse_ai_response_lossy(raw: &str) -> AiResponse {
    for cand in json_object_candidates(raw) {
        if let Ok(resp) = serde_json::from_str::<AiResponse>(cand) {
            return resp;
        }
    }
    AiResponse {
        message: raw.trim().to_string(),
        commands: Vec::new(),
        command_result_followup: true,
        question: None,
    }
}

/// JSONL (1 行 1 JSON object) 形式の出力から、指定 type のオブジェクトの指定パスの文字列を抽出する。
///
/// `content_spec` / `session_spec` はいずれも `"<type>:<dot-path>"` 形式:
/// - `"assistant.message:data.content"` → `type` が `"assistant.message"` の行で、`data.content` を取得
/// - `"result:sessionId"` → `type` が `"result"` の行で、`sessionId` を取得
///
/// content は **最後にマッチした** non-empty 値を採用 (multi-turn JSONL に備える)。
/// session は最後にマッチした値を採用。
/// spec が空文字なら該当パスは探さず `None` を返す。
///
/// 行が JSON として parse できなかった / `type` が一致しない / パス先が文字列でない場合はスキップ。
///
/// 戻り値: `(content, session_id)` どちらも `Option<String>`。
pub(crate) fn parse_jsonl_with_paths(
    raw: &str,
    content_spec: &str,
    session_spec: &str,
) -> (Option<String>, Option<String>) {
    let content_split = split_type_path(content_spec);
    let session_split = split_type_path(session_spec);
    let mut content: Option<String> = None;
    let mut session_id: Option<String> = None;
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || !line.starts_with('{') {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let type_str = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if let Some((want_type, path)) = &content_split {
            if type_str == want_type {
                if let Some(s) = get_str_at_dot_path(&obj, path) {
                    if !s.is_empty() {
                        content = Some(s.to_string());
                    }
                }
            }
        }
        if let Some((want_type, path)) = &session_split {
            if type_str == want_type {
                if let Some(s) = get_str_at_dot_path(&obj, path) {
                    if !s.is_empty() {
                        session_id = Some(s.to_string());
                    }
                }
            }
        }
    }
    (content, session_id)
}

/// `"type:dot.path"` を `("type", "dot.path")` に分割。空文字なら None。
fn split_type_path(spec: &str) -> Option<(String, String)> {
    if spec.is_empty() {
        return None;
    }
    let (t, p) = spec.split_once(':')?;
    if t.is_empty() || p.is_empty() {
        return None;
    }
    Some((t.to_string(), p.to_string()))
}

/// `serde_json::Value` から `"a.b.c"` 形式のパスをたどって `&str` を取り出す。
/// 途中でオブジェクトでなくなった / 終端が文字列でない場合は None。
fn get_str_at_dot_path<'a>(obj: &'a serde_json::Value, path: &str) -> Option<&'a str> {
    let mut cur = obj;
    for segment in path.split('.') {
        cur = cur.get(segment)?;
    }
    cur.as_str()
}

/// `~/.aish/tmp/` 以下にユニークな一時ファイルパスを生成する。実ファイルは作らない。
/// codex の `--output-last-message` 用。プロセスID + 単調カウンタで衝突回避。
pub(crate) fn unique_tmp_path(suffix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = if let Some(home) = dirs::home_dir() {
        home.join(".aish").join("tmp")
    } else {
        std::env::temp_dir()
    };
    let _ = std::fs::create_dir_all(&dir);
    dir.join(format!("aish-{pid}-{n}{suffix}"))
        .to_string_lossy()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_json_pure() {
        assert_eq!(extract_json(r#"{"a":1}"#), Some(r#"{"a":1}"#));
    }

    #[test]
    fn extract_json_with_prefix_and_suffix() {
        let s = "noise before {\"a\":1} noise after";
        assert_eq!(extract_json(s), Some(r#"{"a":1}"#));
    }

    #[test]
    fn extract_json_nested_object() {
        let s = r#"{"a":{"b":[1,2]},"c":"d"}"#;
        assert_eq!(extract_json(s), Some(s));
    }

    #[test]
    fn extract_json_brace_inside_string() {
        // 文字列内の { } を depth に算入してはいけない。
        let s = r#"{"msg":"open { close }"}"#;
        assert_eq!(extract_json(s), Some(s));
    }

    #[test]
    fn extract_json_escaped_quote() {
        // 文字列内のエスケープ済み " を文字列終端と誤認しない。
        let s = r#"{"msg":"say \"hi\" {"}"#;
        assert_eq!(extract_json(s), Some(s));
    }

    #[test]
    fn extract_json_returns_none_when_unbalanced() {
        assert_eq!(extract_json(r#"{"a":1"#), None);
    }

    #[test]
    fn extract_json_returns_none_when_no_brace() {
        assert_eq!(extract_json("plain text"), None);
    }

    #[test]
    fn extract_json_picks_first_balanced_object() {
        // 複数の独立オブジェクトが並んでいた場合、最初のバランス済みを返す。
        let s = r#"{"a":1}{"b":2}"#;
        assert_eq!(extract_json(s), Some(r#"{"a":1}"#));
    }

    #[cfg(unix)]
    #[test]
    fn run_cli_does_not_deadlock_on_large_stdin_with_early_stderr() {
        // 子が stdin を読む前に stderr へパイプ容量超を書き、その後 stdin を読み切る。
        // 旧実装 (読み取りスレッド起動前の同期 write_all) は親子が互いのパイプ満杯で
        // 止まり戻らなかった。回帰時にテストがハングしないよう別スレッド + タイムアウトで見る。
        // stderr は 8MB: パイプ既定は 64KB だが、`head` の実装によっては F_SETPIPE_SZ で
        // 上限 (Linux 既定 1MB) まで拡張するため、数百 KB では子が詰まらず再現しない (実測)。
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let input = "x".repeat(1024 * 1024);
            let script = "head -c 8388608 /dev/zero >&2; cat >/dev/null; echo ok";
            let args = vec!["-c".to_string(), script.to_string()];
            let _ = tx.send(run_cli_capture_stdout("sh", &args, &input, &None));
        });
        let result = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("run_cli_capture_stdout がデッドロックした");
        assert_eq!(result.unwrap().trim(), "ok");
    }

    #[test]
    fn redact_secrets_masks_bearer_token() {
        assert_eq!(
            redact_secrets("curl -H 'Authorization: Bearer nvapi-secret123' url"),
            "curl -H 'Authorization: Bearer ***' url"
        );
        // クォート無し (末尾) でもマスクする。
        assert_eq!(
            redact_secrets("Authorization: Bearer abc"),
            "Authorization: Bearer ***"
        );
        // Bearer が無ければ素通り。
        assert_eq!(redact_secrets("curl -X POST url"), "curl -X POST url");
    }

    #[test]
    fn parse_lossy_skips_preamble_braces() {
        // 前置き文中の {host} に惑わされず、後続の本命 JSON を採る (2.7 回帰防止)。
        let raw = r#"Note: replace {host} with your host.
{"message":"確認します","commands":[{"command":"ss -tlnp","risk":"Green"}]}"#;
        let resp = parse_ai_response_lossy(raw);
        assert_eq!(resp.message, "確認します");
        assert_eq!(resp.commands.len(), 1);
    }

    #[test]
    fn json_object_candidates_lists_in_order() {
        let c = json_object_candidates("x {a} y {\"b\":2} z");
        assert_eq!(c, vec!["{a}", r#"{"b":2}"#]);
    }

    #[test]
    fn parse_lossy_followup_flag_roundtrip() {
        // command_result_followup が明示された JSON はその値を保持する。
        let t = parse_ai_response_lossy(
            r#"{"message":"m","commands":["ls"],"command_result_followup":true}"#,
        );
        assert!(t.command_result_followup);
        let f = parse_ai_response_lossy(
            r#"{"message":"m","commands":["ls"],"command_result_followup":false}"#,
        );
        assert!(!f.command_result_followup);
    }

    #[test]
    fn parse_lossy_followup_defaults_true_when_missing() {
        // フラグ欠落時は true (従来動作 = 実行結果を AI に自動問い合わせ)。
        let r = parse_ai_response_lossy(r#"{"message":"m","commands":["ls"]}"#);
        assert!(r.command_result_followup);
    }

    #[test]
    fn parse_lossy_followup_defaults_true_on_fallback() {
        // JSON が無い生テキストのフォールバックでも true (commands 空なので実害なし)。
        let r = parse_ai_response_lossy("plain text without json");
        assert!(r.command_result_followup);
        assert!(r.commands.is_empty());
    }

    #[test]
    fn parse_lossy_object_and_mixed_commands() {
        // lossy 経路で新形式 object・裸文字列・両者混在が全て解釈できる (後方互換の要)。
        let r = parse_ai_response_lossy(
            r#"{"message":"m","commands":[
                "df -h",
                {"command":"rm -rf /tmp/x","explanation":"一時削除","risk":"Red"}
            ]}"#,
        );
        assert_eq!(r.commands.len(), 2);
        assert_eq!(r.commands[0].command, "df -h");
        assert_eq!(r.commands[0].risk, crate::ai::Risk::Yellow); // 裸文字列→既定
        assert_eq!(r.commands[1].command, "rm -rf /tmp/x");
        assert_eq!(r.commands[1].risk, crate::ai::Risk::Red);
    }

    #[test]
    fn build_system_prompt_mentions_followup_flag() {
        // 非 schema backend への指示に command_result_followup の判定基準が含まれる。
        let s = build_system_prompt("base.", "");
        assert!(s.contains("command_result_followup"));
    }

    #[test]
    fn schema_and_prompt_share_risk_taxonomy() {
        // schema description と system prompt の risk 文言が両方に存在すること (drift ガード)。
        // §15.10 の「片方だけ直さない」不変条件の自動検知。
        let prompt = build_system_prompt("base.", "");
        for needle in [
            "risk",
            "Green",
            "Yellow",
            "Orange",
            "Red",
            "不可逆",
            "設定ファイル",
        ] {
            assert!(
                AI_RESPONSE_SCHEMA.contains(needle),
                "schema missing: {needle}"
            );
            assert!(prompt.contains(needle), "system prompt missing: {needle}");
        }
        // commands の各要素が command/explanation/risk を持つ object であることを schema が要求。
        let v: serde_json::Value = serde_json::from_str(AI_RESPONSE_SCHEMA).unwrap();
        assert_eq!(v["properties"]["commands"]["items"]["type"], "object");
    }

    #[test]
    fn schema_and_prompt_share_question_rules() {
        // question の使い方 (schema description と system prompt) の drift ガード。
        // 片方だけ直すと backend によって質問の出し方が変わる (§15.10 と同じ不変条件)。
        let prompt = build_system_prompt("base.", "");
        for needle in [
            "question",
            "multiple",
            "options",
            "ユーザに選択肢から選んでもらう必要があるときだけ付ける(不要なら省略する)",
            "答えによって提案コマンドが変わる場合に限って使い、自分で妥当に判断できることは聞かない。",
            "question を付けた応答の commands は無視されるので空配列にする。",
            "「その他(自由入力)」の選択肢は自動で追加されるので options に含めない。",
            "ユーザの選択は次のターンの入力として届く。",
            "2〜6個、各1行の短い文にする。",
        ] {
            assert!(
                AI_RESPONSE_SCHEMA.contains(needle),
                "schema missing: {needle}"
            );
            assert!(prompt.contains(needle), "system prompt missing: {needle}");
        }
        // question は任意 (required に入れない): 質問が無い通常応答で省略できること。
        let v: serde_json::Value = serde_json::from_str(AI_RESPONSE_SCHEMA).unwrap();
        assert_eq!(v["properties"]["question"]["type"], "object");
        let required = v["required"].as_array().unwrap();
        assert!(!required.iter().any(|r| r == "question"));
    }

    #[test]
    fn lossy_parse_reads_question_and_tolerates_broken_one() {
        // 正しい question は読める。
        let r = parse_ai_response_lossy(
            r#"{"message":"m","commands":[],"question":{"text":"どれ?","options":["a","b"],"multiple":true}}"#,
        );
        let q = r.question.expect("question parsed");
        assert_eq!(q.text, "どれ?");
        assert_eq!(q.options, vec!["a".to_string(), "b".to_string()]);
        assert!(q.multiple);
        // 崩れた question は None に倒し、message / commands はそのまま使える。
        let r = parse_ai_response_lossy(
            r#"{"message":"m","commands":["ls"],"question":"これは object ではない"}"#,
        );
        assert!(r.question.is_none());
        assert_eq!(r.message, "m");
        assert_eq!(r.commands.len(), 1);
        // question 欠落 = None (従来形式)。
        let r = parse_ai_response_lossy(r#"{"message":"m","commands":[]}"#);
        assert!(r.question.is_none());
    }

    #[test]
    fn build_system_prompt_claude_is_generic_minus_json_instructions() {
        // Claude 版は安全制約・応答ルールを共有し、JSON 単独出力指示だけを持たない
        // (出力形式は --json-schema が強制する)。
        for lang in ["Japanese", ""] {
            let claude = build_system_prompt_claude("base.", lang);
            let generic = build_system_prompt("base.", lang);
            assert_eq!(generic, format!("{claude}\n\n{JSON_OUTPUT_INSTRUCTIONS}"));
            assert!(!claude.contains("出力フォーマット"), "got: {claude}");
            assert!(claude.contains("command_result_followup"), "got: {claude}");
        }
    }

    #[test]
    fn build_system_prompt_claude_appends_language() {
        // base + " Respond in {language}." が先頭にあること。
        let s = build_system_prompt_claude("base.", "Japanese");
        assert!(s.starts_with("base. Respond in Japanese.\n\n"), "got: {s}");
    }

    #[test]
    fn build_system_prompt_claude_skips_when_empty_language() {
        // 空 language なら "Respond in ..." 句なし。
        let s = build_system_prompt_claude("base.", "");
        assert!(s.starts_with("base.\n\n"), "got: {s}");
        assert!(!s.contains("Respond in"), "got: {s}");
    }

    #[test]
    fn extract_model_short_separated() {
        let args = vec!["-m".into(), "gpt-4".into()];
        assert_eq!(extract_model_from_args(&args), Some("gpt-4".into()));
    }

    #[test]
    fn extract_model_long_separated() {
        let args = vec!["--model".into(), "claude-sonnet-4-6".into()];
        assert_eq!(
            extract_model_from_args(&args),
            Some("claude-sonnet-4-6".into())
        );
    }

    #[test]
    fn extract_model_short_eq() {
        let args = vec!["-m=gpt-4".into()];
        assert_eq!(extract_model_from_args(&args), Some("gpt-4".into()));
    }

    #[test]
    fn extract_model_long_eq() {
        let args = vec!["--model=gemini-2.5-pro".into()];
        assert_eq!(
            extract_model_from_args(&args),
            Some("gemini-2.5-pro".into())
        );
    }

    #[test]
    fn extract_model_absent() {
        let args = vec!["-s".into(), "read-only".into()];
        assert_eq!(extract_model_from_args(&args), None);
    }

    #[test]
    fn extract_model_dangling_short_returns_none() {
        let args = vec!["-m".into()];
        assert_eq!(extract_model_from_args(&args), None);
    }

    #[test]
    fn jsonl_extracts_content_and_session() {
        let jsonl = concat!(
            r#"{"type":"session.start","data":{}}"#,
            "\n",
            r#"{"type":"user.message","data":{"content":"hi"}}"#,
            "\n",
            r#"{"type":"assistant.message","data":{"content":"hello world"}}"#,
            "\n",
            r#"{"type":"result","sessionId":"abc-123"}"#,
            "\n",
        );
        let (content, sid) =
            parse_jsonl_with_paths(jsonl, "assistant.message:data.content", "result:sessionId");
        assert_eq!(content.as_deref(), Some("hello world"));
        assert_eq!(sid.as_deref(), Some("abc-123"));
    }

    #[test]
    fn jsonl_last_content_wins() {
        let jsonl = concat!(
            r#"{"type":"assistant.message","data":{"content":"first"}}"#,
            "\n",
            r#"{"type":"assistant.message","data":{"content":"second"}}"#,
            "\n",
        );
        let (content, _) = parse_jsonl_with_paths(jsonl, "assistant.message:data.content", "");
        assert_eq!(content.as_deref(), Some("second"));
    }

    #[test]
    fn jsonl_skips_malformed_lines() {
        let jsonl = concat!(
            "garbage\n",
            r#"{"type":"assistant.message","data":{"content":"ok"}}"#,
            "\n",
            "{broken\n",
            r#"{"type":"result","sessionId":"sid"}"#,
            "\n",
        );
        let (content, sid) =
            parse_jsonl_with_paths(jsonl, "assistant.message:data.content", "result:sessionId");
        assert_eq!(content.as_deref(), Some("ok"));
        assert_eq!(sid.as_deref(), Some("sid"));
    }

    #[test]
    fn jsonl_empty_spec_returns_none_for_that_field() {
        let jsonl = r#"{"type":"assistant.message","data":{"content":"ok"}}"#;
        let (content, sid) = parse_jsonl_with_paths(jsonl, "", "result:sessionId");
        assert!(content.is_none());
        assert!(sid.is_none());
    }

    #[test]
    fn jsonl_empty_content_not_adopted() {
        let jsonl = r#"{"type":"assistant.message","data":{"content":""}}"#;
        let (content, _) = parse_jsonl_with_paths(jsonl, "assistant.message:data.content", "");
        assert!(content.is_none());
    }

    #[test]
    fn jsonl_dot_path_traverses_nested() {
        let jsonl = r#"{"type":"x","a":{"b":{"c":"deep"}}}"#;
        let (content, _) = parse_jsonl_with_paths(jsonl, "x:a.b.c", "");
        assert_eq!(content.as_deref(), Some("deep"));
    }

    #[test]
    fn jsonl_path_missing_returns_none() {
        let jsonl = r#"{"type":"x","a":{}}"#;
        let (content, _) = parse_jsonl_with_paths(jsonl, "x:a.missing", "");
        assert!(content.is_none());
    }

    #[test]
    fn jsonl_malformed_spec_silently_ignored() {
        // ":" 無い spec / 片側空 / 全部空 はそれぞれ None 扱い (panic しない)。
        let jsonl = r#"{"type":"x","a":"v"}"#;
        assert_eq!(parse_jsonl_with_paths(jsonl, "no_colon", "").0, None);
        assert_eq!(parse_jsonl_with_paths(jsonl, ":a", "").0, None);
        assert_eq!(parse_jsonl_with_paths(jsonl, "x:", "").0, None);
        assert_eq!(parse_jsonl_with_paths(jsonl, "", "").0, None);
    }
}
