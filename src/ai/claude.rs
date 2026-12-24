use super::common::{
    build_system_prompt_claude, expand_tilde, extract_json, extract_model_from_args,
    resolve_option_list, run_cli_capture_stdout, AI_RESPONSE_SCHEMA,
};
use super::types::{AiBackend, AiError, AiRequest, AiResponse};
use crate::config::{AiConfig, LogConfig, OptionLists};

/// `/effort` ピッカーの組み込み既定 (config 未設定時)。claude CLI の `--effort`
/// (claude 2.1.355 `--help` 実測 (2026-12-22 再確認): low/medium/high/xhigh/max。`ultracode` は effort 値でなく
/// ultracode モードの有効化トグルなので列挙しない)。
const EFFORT_DEFAULTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// `/model` ピッカーの組み込み既定 (config 未設定時)。値は流動的なので best-effort
/// (検証せず `--model <値>` に渡すだけ。誤りの実害は CLI 起動エラー程度)。
/// claude CLI には「モデル一覧」コマンドが無い (`--model` help も alias か正式名を渡せと言うだけ) ため
/// 動的取得はできない。代わりに先頭へ **エイリアス** を並べる: claude 側が `opus`→常に最新 Opus のように
/// 解決するので、新モデルが出てもこの配列を更新せず陳腐化しない。後半の正式名は「今どの世代か」を
/// 具体的に選びたい人向けの best-effort スナップショット (これだけは更新にリリースが要る)。
const MODEL_DEFAULTS: &[&str] = &[
    // エイリアス (claude が常に最新へ解決 — 陳腐化しない)
    "default",
    "opus",
    "sonnet",
    "haiku",
    "fable",
    // 現状把握しているフルネーム (2026-12-22 時点の best-effort スナップショット)。
    // 前半 4 つ = platform.claude.com の models overview が「最新」に挙げる現行世代
    // (Opus 5.6 / Sonnet 5.6 は 2026-12 追加。claude 2.1.355 のバイナリにも slug あり)。
    // 後半 = 1 つ前の世代 (pin したい人向け)。Opus 5 / Fable 5.1 は 2 世代前になったので除去。
    "claude-fable-5-2",
    "claude-opus-5-6",
    "claude-sonnet-5-6",
    "claude-haiku-5-5",
    "claude-opus-5-5",
    "claude-sonnet-5-5",
];

pub struct ClaudeBackend {
    session_id: Option<String>,
    system_prompt: String,
    disallowed_tools: String,
    /// ユーザの `[ai.claude].extra_args` をそのまま保持。`-m` 等が含まれていてもここでは触らない。
    /// 最終的な model / effort 指定は `model` / `effort` フィールド経由で send() 時に追記する。
    base_extra_args: Vec<String>,
    /// runtime モデル指定 (`/model` で書き換え可能)。`Some` のとき send() 時に `--model <m>` を追加。
    model: Option<String>,
    /// runtime effort 指定 (`/effort` で書き換え可能)。`Some` のとき send() 時に `--effort <e>` を追加。
    effort: Option<String>,
    /// `/model` `/effort` ピッカーの候補リスト設定。
    options: OptionLists,
    log_path: Option<String>,
}

/// AI 自身が直接握ると「提案→確認→PTY 送信」の信頼境界を迂回できてしまうツール。
/// `allow_unsafe_tools=false` の間は、ユーザの `disallowed_tools` 設定に関わらず常に deny する。
/// (Read はファイル読み取りのみで相対的に低リスクなので baseline に含めず、default 値で deny する。)
const MANDATORY_DENY: &[&str] = &["Bash", "Edit", "Write"];

/// claude に渡す実効 `--disallowedTools` 値を計算する。
/// - `allow_unsafe == false` (既定): `configured` に [`MANDATORY_DENY`] を union する
///   (baseline を先頭に、重複排除)。`configured` が空でも Bash/Edit/Write は必ず残る。
/// - `allow_unsafe == true`: `configured` を verbatim で返す (上級者が完全制御)。
fn effective_disallowed_tools(configured: &str, allow_unsafe: bool) -> String {
    if allow_unsafe {
        return configured.to_string();
    }
    let mut tools: Vec<String> = MANDATORY_DENY.iter().map(|s| s.to_string()).collect();
    for t in configured.split(',') {
        let t = t.trim();
        if !t.is_empty() && !tools.iter().any(|x| x == t) {
            tools.push(t.to_string());
        }
    }
    tools.join(",")
}

/// claude headless (`-p --output-format json`) が非ゼロ終了時に stdout へ出す結果 JSON から、
/// CLI 自身の失敗理由 (`result`) を取り出す (純関数)。
/// 実測 (2026-12): 未ログイン = `"Not logged in · Please run /login"`、ログイン期限切れ =
/// `"Failed to authenticate: this login reached its time limit ... Run `claude auth login` ..."`。
/// どちらも exit 1・stderr 空・`"is_error":true`。`is_error` が true でない / `result` が
/// 文字列でない / 空のときは None (= 従来の stderr 表示に任せる)。
fn cli_error_result(stdout: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(extract_json(stdout.trim())?).ok()?;
    if value["is_error"].as_bool() != Some(true) {
        return None;
    }
    let message = value["result"].as_str()?.trim();
    (!message.is_empty()).then(|| message.to_string())
}

impl ClaudeBackend {
    pub fn new(cfg: &AiConfig, log: &LogConfig) -> Self {
        let log_path = if log.enabled {
            Some(expand_tilde(&log.path))
        } else {
            None
        };
        let system_prompt = build_system_prompt_claude(&cfg.system_prompt, &cfg.language);
        Self {
            session_id: None,
            system_prompt,
            disallowed_tools: effective_disallowed_tools(
                &cfg.claude.disallowed_tools,
                cfg.claude.allow_unsafe_tools,
            ),
            base_extra_args: cfg.claude.extra_args.clone(),
            model: (!cfg.model.is_empty()).then(|| cfg.model.clone()),
            effort: (!cfg.effort.is_empty()).then(|| cfg.effort.clone()),
            options: cfg.claude.options.clone(),
            log_path,
        }
    }

    /// claude CLI の引数を組み立てる (send から機械抽出した純関数。golden test 対象)。
    /// 共通フラグ + 初回 vs resume の差分。安全制約 (--disallowedTools) と出力形式は毎回明示。
    /// --append-system-prompt は append 動作のため初回のみ（resume でも付けると二重に追加される）。
    fn build_args(&self) -> Vec<String> {
        let mut args: Vec<String> = vec!["-p".to_string()];

        if let Some(ref sid) = self.session_id {
            args.push("--resume".to_string());
            args.push(sid.clone());
        } else {
            // `self.system_prompt` (= build_system_prompt_claude) に役割・安全制約・応答ルールが
            // 含まれている。出力形式は下の `--json-schema` が強制する。
            // `--append-system-prompt` は append 動作なので初回のみ (resume では二重追加になる)。
            args.push("--append-system-prompt".to_string());
            args.push(self.system_prompt.clone());
        }

        args.push("--output-format".to_string());
        args.push("json".to_string());
        args.push("--json-schema".to_string());
        args.push(AI_RESPONSE_SCHEMA.to_string());
        args.extend(self.base_extra_args.iter().cloned());
        // runtime model / effort は base_extra_args の後に追加 (CLI は通常後勝ち)。
        if let Some(m) = &self.model {
            args.push("--model".to_string());
            args.push(m.clone());
        }
        if let Some(e) = &self.effort {
            args.push("--effort".to_string());
            args.push(e.clone());
        }
        // 安全制約 (--disallowedTools) は args の末尾で付与する。extra_args に
        // `--disallowedTools ""` 等を後置きされても CLI 後勝ちでこちらが勝ち、
        // baseline (Bash/Edit/Write) を non-removable に保つため。値は new() で
        // effective_disallowed_tools により MANDATORY_DENY を union 済み。
        args.push("--disallowedTools".to_string());
        args.push(self.disallowed_tools.clone());
        args
    }
}

impl AiBackend for ClaudeBackend {
    fn name(&self) -> &'static str {
        "claude"
    }

    fn model(&self) -> Option<String> {
        self.model
            .clone()
            .or_else(|| extract_model_from_args(&self.base_extra_args))
    }

    fn effort(&self) -> Option<String> {
        self.effort.clone()
    }

    fn set_model(&mut self, model: Option<&str>) {
        self.model = model.map(str::to_string);
    }

    fn set_effort(&mut self, effort: Option<&str>) {
        self.effort = effort.map(str::to_string);
    }

    fn available_models(&self) -> Vec<String> {
        resolve_option_list(
            &self.options.models,
            &self.options.models_command,
            MODEL_DEFAULTS,
            &self.log_path,
        )
    }

    fn available_efforts(&self) -> Vec<String> {
        resolve_option_list(
            &self.options.efforts,
            &self.options.efforts_command,
            EFFORT_DEFAULTS,
            &self.log_path,
        )
    }

    fn clear_history(&mut self) {
        // claude は CLI 側 session で履歴を持つため、resume を切るだけで新規セッションになる。
        self.session_id = None;
    }

    fn resume_command(&self) -> Option<String> {
        self.session_id
            .as_ref()
            .map(|sid| format!("claude --resume {sid}"))
    }

    fn send(&mut self, req: &AiRequest) -> Result<AiResponse, AiError> {
        let prompt = if req.terminal_context.is_empty() {
            req.user_prompt.to_string()
        } else {
            format!(
                "```terminal\n{}\n```\n\n{}",
                req.terminal_context, req.user_prompt
            )
        };

        let args = self.build_args();
        // prompt は引数ではなく stdin で渡す。
        // ターミナルコンテキストを含む prompt が ARG_MAX (~2MB) を超えると
        // execve() が E2BIG (`Argument list too long`, os error 7) で失敗するため。

        let stdout = match run_cli_capture_stdout("claude", &args, &prompt, &self.log_path) {
            Ok(stdout) => stdout,
            // claude headless は認証切れ等の失敗理由を stderr でなく stdout の結果 JSON
            // (`is_error` + `result`) に出して exit 1 で終わる。stderr が空のときだけそれを拾う
            // (さもないと `AI CLI failed:` の後ろが空で原因不明になる)。stderr に何か出ている
            // 失敗 (`[claude-code:<tag>]` マーカー等) は従来経路のまま変えない。
            Err(AiError::NonZeroExit { stderr, stdout }) => {
                let reported = stderr
                    .trim()
                    .is_empty()
                    .then(|| cli_error_result(&stdout))
                    .flatten();
                return Err(match reported {
                    Some(message) => AiError::CliReported { message },
                    None => AiError::NonZeroExit { stderr, stdout },
                });
            }
            Err(e) => return Err(e),
        };
        let stdout_trimmed = stdout.trim();

        // claude CLIの出力にJSON以外のテキストが含まれる場合があるため、
        // JSON部分を抽出する
        let json_str = extract_json(stdout_trimmed).ok_or_else(|| AiError::NoJson {
            raw: stdout_trimmed.to_string(),
        })?;

        let claude_output: serde_json::Value =
            serde_json::from_str(json_str).map_err(|e| AiError::ParseFailure {
                raw: stdout_trimmed.to_string(),
                source: e,
            })?;

        if let Some(sid) = claude_output["session_id"].as_str() {
            if self.session_id.is_none() {
                self.session_id = Some(sid.to_string());
            }
        }

        // --json-schema使用時はstructured_outputにレスポンスが入る
        // structured_outputがなければresultにフォールバック
        let result_value = if claude_output["structured_output"].is_object() {
            &claude_output["structured_output"]
        } else {
            &claude_output["result"]
        };

        let ai_response = match result_value {
            serde_json::Value::Object(_) => {
                serde_json::from_value::<AiResponse>(result_value.clone()).unwrap_or_else(|_| {
                    AiResponse {
                        message: result_value.to_string(),
                        commands: vec![],
                        command_result_followup: true,
                        question: None,
                    }
                })
            }
            serde_json::Value::String(s) => {
                let s = s.trim();
                if s.is_empty() {
                    return Err(AiError::Other(format!(
                        "claude returned empty result.\nFull output: {stdout_trimmed}"
                    )));
                }
                serde_json::from_str::<AiResponse>(s).unwrap_or_else(|_| AiResponse {
                    message: s.to_string(),
                    commands: vec![],
                    command_result_followup: true,
                    question: None,
                })
            }
            _ => {
                return Err(AiError::Other(format!(
                    "Unexpected result from claude.\nFull output: {stdout_trimmed}"
                )));
            }
        };
        Ok(ai_response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_error_result_extracts_reported_failure() {
        // 実測 (2026-12、WSL2): ログイン期限切れ。exit 1・stderr 空で stdout にだけ理由が出る。
        let expired = r#"{"terminal_reason":"api_error","is_error":true,"num_turns":1,"subtype":"success","api_error_status":null,"result":"Failed to authenticate: this login reached its time limit and cannot be renewed. Run `claude auth login` to sign in again, or use `claude setup-token` and set CLAUDE_CODE_OAUTH_TOKEN for unattended jobs","type":"result"}"#;
        assert_eq!(
            cli_error_result(expired).as_deref(),
            Some(
                "Failed to authenticate: this login reached its time limit and cannot be renewed. \
                 Run `claude auth login` to sign in again, or use `claude setup-token` and set \
                 CLAUDE_CODE_OAUTH_TOKEN for unattended jobs"
            )
        );
        // 実測: 未ログイン (前後の空白・改行は無視)。
        let not_logged_in = "\n{\"is_error\":true,\"api_error\":\"no_credential\",\"result\":\"Not logged in · Please run /login\",\"type\":\"result\"}\n";
        assert_eq!(
            cli_error_result(not_logged_in).as_deref(),
            Some("Not logged in · Please run /login")
        );
    }

    #[test]
    fn cli_error_result_ignores_non_error_output() {
        // is_error が true でない (成功 / 欠落) は拾わない。
        assert_eq!(
            cli_error_result(r#"{"is_error":false,"result":"hello"}"#),
            None
        );
        assert_eq!(cli_error_result(r#"{"result":"hello"}"#), None);
        // result が無い / 文字列でない / 空白のみは None (従来の stderr 表示に任せる)。
        assert_eq!(cli_error_result(r#"{"is_error":true}"#), None);
        assert_eq!(
            cli_error_result(r#"{"is_error":true,"result":{"a":1}}"#),
            None
        );
        assert_eq!(cli_error_result(r#"{"is_error":true,"result":"  "}"#), None);
        // JSON でない / 空の stdout も None。
        assert_eq!(cli_error_result("404 page not found"), None);
        assert_eq!(cli_error_result(""), None);
    }

    fn contains_tool(value: &str, tool: &str) -> bool {
        value.split(',').any(|t| t.trim() == tool)
    }

    #[test]
    fn empty_config_still_denies_baseline() {
        // disallowed_tools="" でも Bash/Edit/Write は必ず残る (footgun 防止)。
        let v = effective_disallowed_tools("", false);
        assert!(contains_tool(&v, "Bash"));
        assert!(contains_tool(&v, "Edit"));
        assert!(contains_tool(&v, "Write"));
    }

    #[test]
    fn config_extras_are_unioned() {
        // default 値はそのまま全部含む。
        let v = effective_disallowed_tools("Bash,Edit,Write,Read", false);
        for t in ["Bash", "Edit", "Write", "Read"] {
            assert!(contains_tool(&v, t), "missing {t} in {v}");
        }
        // Read のみ指定 → baseline と union され Read も Bash/Edit/Write も含む。
        let v = effective_disallowed_tools("Read", false);
        for t in ["Bash", "Edit", "Write", "Read"] {
            assert!(contains_tool(&v, t), "missing {t} in {v}");
        }
    }

    #[test]
    fn no_duplicate_baseline_entries() {
        // configured が baseline と重複しても二重に出さない。
        let v = effective_disallowed_tools("Bash,Bash,Edit", false);
        let count = v.split(',').filter(|t| t.trim() == "Bash").count();
        assert_eq!(count, 1, "Bash duplicated in {v}");
    }

    #[test]
    fn allow_unsafe_is_verbatim() {
        // opt-in 時は baseline を強制せず verbatim。
        assert_eq!(effective_disallowed_tools("", true), "");
        assert_eq!(effective_disallowed_tools("Read", true), "Read");
    }

    #[test]
    fn disallowed_tools_is_last_arg_even_with_extra_args() {
        // 信頼の根幹: extra_args に `--disallowedTools ""` を後置きされても、
        // aish の baseline union 済み値が args 末尾に来て CLI 後勝ちで有効になる。
        let mut cfg = AiConfig::default();
        cfg.claude.extra_args = vec!["--disallowedTools".to_string(), "".to_string()];
        let backend = ClaudeBackend::new(&cfg, &LogConfig::default());
        let args = backend.build_args();
        let last_flag_pos = args
            .iter()
            .rposition(|a| a == "--disallowedTools")
            .expect("--disallowedTools");
        assert_eq!(last_flag_pos, args.len() - 2, "末尾 (値の直前) にあること");
        let value = &args[last_flag_pos + 1];
        for t in ["Bash", "Edit", "Write"] {
            assert!(
                value.split(',').any(|x| x.trim() == t),
                "baseline {t} missing in {value}"
            );
        }
    }

    #[test]
    fn first_turn_appends_system_prompt_but_resume_does_not() {
        // --append-system-prompt は初回のみ (resume で付けると二重追加)。
        let mut backend = ClaudeBackend::new(&AiConfig::default(), &LogConfig::default());
        assert!(backend
            .build_args()
            .iter()
            .any(|a| a == "--append-system-prompt"));
        backend.session_id = Some("sid".to_string());
        let args = backend.build_args();
        assert!(!args.iter().any(|a| a == "--append-system-prompt"));
        assert!(args.iter().any(|a| a == "--resume"));
        // schema と deny は resume でも毎回付く。
        assert!(args.iter().any(|a| a == "--json-schema"));
        assert!(args.iter().any(|a| a == "--disallowedTools"));
    }

    #[test]
    fn args_never_contain_permission_bypass() {
        let backend = ClaudeBackend::new(&AiConfig::default(), &LogConfig::default());
        let args = backend.build_args();
        assert!(!args
            .iter()
            .any(|a| a == "--dangerously-skip-permissions" || a == "--yolo"));
    }

    #[test]
    fn response_schema_is_valid_json_and_requires_followup_flag() {
        // schema が valid JSON で、command_result_followup を required に含む
        // (Claude には毎ターン明示判定させる)。
        let v: serde_json::Value = serde_json::from_str(AI_RESPONSE_SCHEMA).unwrap();
        assert!(v["properties"]["command_result_followup"].is_object());
        let required: Vec<&str> = v["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap())
            .collect();
        assert_eq!(required, ["message", "commands", "command_result_followup"]);
        // commands の各要素は command/explanation/risk を持つ object で risk は enum。
        let items = &v["properties"]["commands"]["items"];
        assert_eq!(items["type"], "object");
        let item_required: Vec<&str> = items["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap())
            .collect();
        assert_eq!(item_required, ["command", "risk"]);
        let risk_enum: Vec<&str> = items["properties"]["risk"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap())
            .collect();
        assert_eq!(risk_enum, ["Green", "Yellow", "Orange", "Red"]);
    }

    #[test]
    fn model_defaults_present_without_config() {
        // config 空でも組み込み既定で `/model` ピッカーの候補が出る (既定消失の回帰防止)。
        let backend = ClaudeBackend::new(&AiConfig::default(), &LogConfig::default());
        assert!(!backend.available_models().is_empty());
    }
}
