use super::common::{
    build_full_prompt, build_system_prompt, expand_tilde, extract_model_from_args,
    parse_ai_response_lossy, resolve_option_list, run_cli_capture_stdout, trim_history,
};
use super::types::{AiBackend, AiError, AiRequest, AiResponse};
use crate::config::{AiConfig, LogConfig, OptionLists};

const MAX_HISTORY_TURNS: usize = 8;

/// `/effort` ピッカーの組み込み既定 (config 未設定時)。agy CLI の `--effort`。
/// 2026-12-22 現況: `agy --help` (v1.6.2 実測) が `none|low|medium|high|xhigh|max` を列挙
/// (`none` が追加された)。対応段は model 依存で、無効な組み合わせは agy 側がエラーにする。
const EFFORT_DEFAULTS: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];

/// `/model` ピッカーの組み込み既定 (config 未設定時)。agy は Gemini CLI の後継で
/// Gemini 系モデルを使う。値は流動的なので best-effort (`agy models` で最新を確認)。更新はリリース必要。
/// 2026-12-06 現況 (`agy models` v1.5.24 で実測): 現行 slug は effort を焼いた形
/// (`gemini-4-neon-high` 等) だが、**素のファミリ slug + native `--effort` でも agy が受理する**
/// ことを実測確認済み (`agy --model gemini-4-neon --effort low ...` → OK)。よって aish は素の
/// ファミリ slug を既定に並べ、effort は `--effort` で持つ。実測で存在したファミリ: Neon /
/// Carbon / Hydrogen (いずれも gemini-4 系) + orchestrator 系 + Claude 5.5。既定には gemini-4 三種を
/// 載せる (旧 `gemini-3.1-pro-preview` は `agy models` に無く陳腐化のため削除)。orchestrator /
/// claude 系は用途が特殊なので既定に出さず `agy models` / config での明示選択に委ねる。
/// 注: Carbon は実測で effort が low/medium/high のみ (xhigh/max 無し) なので、Carbon + xhigh/max を
/// 選ぶと agy 側がエラーにする (aish は EFFORT_DEFAULTS を共通で持つため — SPEC § 15.10)。
/// 2026-12-22: 2026-12-18 に Antigravity CLI へ追加された Gemini Helium (全プランで利用可、
/// thinking level は Low/Medium/High(既定)/Extra の 4 段) を先頭に追加。slug `gemini-helium` は
/// agy v1.6.2 バイナリ内の文字列 (`gemini-helium` / `gemini-helium-{low,medium,high,xhigh}`) で
/// 確認したが、**`agy models` (要 auth) での実測はしていない** best-effort。
const MODEL_DEFAULTS: &[&str] = &[
    "gemini-helium",
    "gemini-4-neon",
    "gemini-4-carbon",
    "gemini-4-hydrogen",
];

/// Google Antigravity CLI backend (`agy`)。Gemini CLI の後継 (2026、`--ai antigravity`)。
///
/// 戦略 (gemini/qwen と同じ system-prompt-only 方式):
/// - headless は **stream-json 入出力** (`--input-format stream-json --output-format
///   stream-json`)。prompt は stdin に 1 行の NDJSON で流す
///   (`{"event":"user","message":{"role":"user","content":"<prompt>"}}`)。ARG_MAX 回避。
///   応答は stdout の NDJSON から末尾 `{"event":"result","result":{...}}` を拾い、
///   `response` (SUCCESS 時) を取り出して `parse_ai_response_lossy` に渡す。
///   **`-p`/`--print` は使わない**: agy 1.5.24 で `-p` が引数必須 (prompt 添付) に変わり、
///   stdin からは読まなくなったため (`flag needs an argument: -p`)。stream-json 入力が
///   print モードを含意するので `-p` は不要 (§ 15.10)。
/// - `--disable-slash-commands`: prompt 内の `/...` や skill をコマンドとして展開させない
///   (提案のみ posture の一環。端末コンテキスト由来の誤展開を防ぐ)。
/// - read-only / plan の permission-layer 強制は headless では未提供 (Issue #45)。よって
///   claude のようなツール deny フラグは使わず、system prompt で「ツール非使用・提案のみ」
///   を強く指示する (gemini/qwen と同型の安全posture)。`--dangerously-skip-permissions`
///   (auto-approve) は絶対に付けない。
/// - `--effort low|medium|high` は native 対応 (gemini と違い effort が効く)。
/// - session resume 機構が非対話で安定しないため、内部で履歴 (user_prompt, ai_message) を
///   保持して毎回プロンプトに含める。
pub struct AntigravityBackend {
    system_prompt: String,
    log_path: Option<String>,
    base_extra_args: Vec<String>,
    /// runtime モデル指定 (`/model`)。`Some` のとき send() 時に `--model <m>` を追加。
    model: Option<String>,
    /// runtime effort 指定 (`/effort`)。`Some` のとき send() 時に `--effort <e>` を追加 (native 対応)。
    effort: Option<String>,
    /// `/model` `/effort` ピッカーの候補リスト設定。
    options: OptionLists,
    history: Vec<(String, String)>,
}

impl AntigravityBackend {
    pub fn new(cfg: &AiConfig, log: &LogConfig) -> Self {
        let log_path = if log.enabled {
            Some(expand_tilde(&log.path))
        } else {
            None
        };
        let system_prompt = build_system_prompt(&cfg.system_prompt, &cfg.language);
        Self {
            system_prompt,
            log_path,
            base_extra_args: cfg.antigravity.extra_args.clone(),
            model: (!cfg.model.is_empty()).then(|| cfg.model.clone()),
            effort: (!cfg.effort.is_empty()).then(|| cfg.effort.clone()),
            options: cfg.antigravity.options.clone(),
            history: Vec::new(),
        }
    }

    /// agy CLI の引数を組み立てる (send から抽出した純関数。golden test 対象)。
    /// stream-json 入出力を先頭に固定し、model / effort を後置きする。
    /// prompt 本体は引数でなく stdin に NDJSON (`build_stream_input`) で渡す。
    fn build_args(&self) -> Vec<String> {
        // stream-json 入力が headless (print) を含意する。`-p`/`--print` は引数必須に
        // なったので付けない (§ 15.10)。
        let mut args: Vec<String> = vec![
            "--input-format".to_string(),
            "stream-json".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--disable-slash-commands".to_string(),
        ];
        args.extend(self.base_extra_args.iter().cloned());
        if let Some(m) = &self.model {
            args.push("--model".to_string());
            args.push(m.clone());
        }
        if let Some(e) = &self.effort {
            args.push("--effort".to_string());
            args.push(e.clone());
        }
        args
    }
}

/// stdin に流す 1 行の stream-json 入力メッセージを組み立てる (golden test 対象)。
/// 形式は `{"event":"user","message":{"role":"user","content":"<prompt>"}}` + 改行。
/// prompt のエスケープは serde_json に任せる (制御文字・引用符混入でも安全)。
fn build_stream_input(prompt: &str) -> String {
    let mut line = serde_json::json!({
        "event": "user",
        "message": { "role": "user", "content": prompt }
    })
    .to_string();
    line.push('\n');
    line
}

/// agy の stream-json stdout (NDJSON) から最終応答テキストを取り出す (golden test 対象)。
/// 末尾の `{"event":"result","result":{...}}` を探し、SUCCESS なら `response` を返す。
/// ERROR (または result 不在) はエラー化して生出力ごと surface する。
fn extract_stream_response(stdout: &str) -> Result<String, AiError> {
    let mut last_result: Option<serde_json::Value> = None;
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
            continue; // NDJSON でない行 (警告等) は無視
        };
        if val.get("event").and_then(|e| e.as_str()) == Some("result") {
            last_result = val.get("result").cloned();
        }
    }
    let result = last_result.ok_or_else(|| {
        AiError::Other(format!(
            "Antigravity 応答に result イベントが見つかりません。Raw: {}",
            stdout.trim()
        ))
    })?;
    let status = result.get("status").and_then(|s| s.as_str()).unwrap_or("");
    if status != "SUCCESS" {
        let err = result
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or("unknown error");
        return Err(AiError::Other(format!("Antigravity request failed: {err}")));
    }
    Ok(result
        .get("response")
        .and_then(|r| r.as_str())
        .unwrap_or("")
        .to_string())
}

impl AiBackend for AntigravityBackend {
    fn name(&self) -> &'static str {
        "antigravity"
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
        self.history.clear();
    }

    fn resume_command(&self) -> Option<String> {
        // agy は `--continue` / `-c` で直近の会話を継続できる (best-effort)。
        // 1 ターンも会話していなければ資料がないので None。
        if self.history.is_empty() {
            None
        } else {
            Some("agy --continue".to_string())
        }
    }

    fn send(&mut self, req: &AiRequest) -> Result<AiResponse, AiError> {
        let prompt = build_full_prompt(
            &self.system_prompt,
            &self.history,
            req.terminal_context,
            req.user_prompt,
        );

        let args = self.build_args();
        // prompt は引数ではなく stdin に 1 行の stream-json NDJSON で渡す (ARG_MAX 回避)。
        let input = build_stream_input(&prompt);
        let stdout = run_cli_capture_stdout("agy", &args, &input, &self.log_path)?;
        // stdout の NDJSON から result イベントの response を取り出し、lossy パースへ。
        let response_text = extract_stream_response(&stdout)?;
        let response = parse_ai_response_lossy(&response_text);
        self.history
            .push((req.user_prompt.to_string(), response.message.clone()));
        trim_history(&mut self.history, MAX_HISTORY_TURNS);
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_defaults_present_without_config() {
        // config 空でも組み込み既定で `/model` ピッカーの候補が出る (既定消失の回帰防止)。
        let backend = AntigravityBackend::new(&AiConfig::default(), &LogConfig::default());
        assert!(!backend.available_models().is_empty());
    }

    #[test]
    fn effort_defaults_present_without_config() {
        // agy は native `--effort` 対応なので effort ピッカーにも候補が出る (gemini/qwen と違う点)。
        let backend = AntigravityBackend::new(&AiConfig::default(), &LogConfig::default());
        assert_eq!(
            backend.available_efforts(),
            vec!["none", "low", "medium", "high", "xhigh", "max"]
        );
    }

    #[test]
    fn args_use_stream_json_and_never_bypass_permissions() {
        // 信頼の根幹: headless は stream-json 入出力 (prompt は stdin NDJSON)、
        // auto-approve 系フラグは絶対に付けない。`-p` は引数必須化で使わない。
        let cfg = AiConfig {
            model: "gemini-4-neon".to_string(),
            effort: "high".to_string(),
            ..AiConfig::default()
        };
        let backend = AntigravityBackend::new(&cfg, &LogConfig::default());
        let args = backend.build_args();
        assert_eq!(args.first().map(String::as_str), Some("--input-format"));
        // --input-format stream-json / --output-format stream-json がペアで入る。
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--input-format" && w[1] == "stream-json"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--output-format" && w[1] == "stream-json"));
        assert!(args.iter().any(|a| a == "--disable-slash-commands"));
        assert!(args.iter().any(|a| a == "--model"));
        assert!(args.iter().any(|a| a == "--effort"));
        // `-p`/`--print` は使わない (引数必須化で stdin prompt が壊れる)。
        assert!(!args
            .iter()
            .any(|a| a == "-p" || a == "--print" || a == "--prompt"));
        assert!(!args.iter().any(|a| a == "--dangerously-skip-permissions"
            || a == "--sandbox=off"
            || a == "--mode"));
    }

    #[test]
    fn stream_input_is_valid_ndjson_with_escaping() {
        // prompt に引用符・改行が混じっても壊れない NDJSON 1 行を作る。
        let input = build_stream_input("say \"hi\"\nnext");
        assert!(input.ends_with('\n'));
        let val: serde_json::Value = serde_json::from_str(input.trim()).unwrap();
        assert_eq!(val["event"], "user");
        assert_eq!(val["message"]["role"], "user");
        assert_eq!(val["message"]["content"], "say \"hi\"\nnext");
    }

    #[test]
    fn extract_stream_response_reads_result_event() {
        // 実測した agy stream-json 出力形式 (init → step_update* → result) から
        // 最終 result の response を取り出す。
        let stdout = concat!(
            r#"{"event":"init","init":{"model":"gemini-4-neon"}}"#,
            "\n",
            r#"warning: ignoring something"#,
            "\n",
            r#"{"event":"step_update","step_update":{"text_delta":"OK"}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"SUCCESS","response":"OK\n"}}"#,
            "\n",
        );
        assert_eq!(extract_stream_response(stdout).unwrap(), "OK\n");
    }

    #[test]
    fn extract_stream_response_surfaces_error_status() {
        let stdout =
            r#"{"event":"result","result":{"status":"ERROR","response":"","error":"boom"}}"#;
        let err = extract_stream_response(stdout).unwrap_err();
        assert!(err.to_string().contains("boom"));
    }

    #[test]
    fn extract_stream_response_errors_without_result() {
        let stdout = r#"{"event":"init","init":{}}"#;
        assert!(extract_stream_response(stdout).is_err());
    }
}
