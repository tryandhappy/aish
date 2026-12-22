use super::common::{
    build_full_prompt, build_system_prompt, expand_tilde, extract_model_from_args,
    parse_ai_response_lossy, resolve_option_list, run_cli_capture_stdout, trim_history,
};
use super::types::{AiBackend, AiError, AiRequest, AiResponse};
use crate::config::{AiConfig, LogConfig, OptionLists};

const MAX_HISTORY_TURNS: usize = 8;

/// `/model` ピッカーの組み込み既定 (config 未設定時)。値は流動的なので best-effort。更新はリリース必要。
/// plus/flash は date-stamped 実体へ解決するローリング tier エイリアス (陳腐化しにくい)。
/// 2026-11-29 現況: coder 系は plus (1M ctx) / next (262k) / flash を維持。汎用は Alibaba Model Studio
/// の現行推奨 (2026-11-27 更新) に合わせ、フラッグシップ `qwen4-max` と標準 `qwen3.7-plus`
/// (Qwen Code docs の Coding Plan 一覧にも掲載) に入れ替え。旧 `qwen3.8-max` は Model Studio で
/// 「Older models」扱いになったため落とした (廃止ではない)。汎用系は API key 利用時のみ。
/// 2026-12-22 現況 (qwen-code 0.31.0 npm 配布物のモデル定義): `MAINLINE_CODER_MODEL` = `qwen3.7-max`
/// (Qwen OAuth の `coder-model` もこれに解決) と、Token Plan / QwenCloud 一覧にある高速 tier
/// `qwen3.8-flash` を追加。coder 系 3 種・`qwen4-max`・`qwen3.7-plus` は同配布物の一覧に現存。
const MODEL_DEFAULTS: &[&str] = &[
    "qwen3-coder-plus",
    "qwen3-coder-next",
    "qwen3-coder-flash",
    "qwen4-max",
    "qwen3.7-max",
    "qwen3.7-plus",
    "qwen3.8-flash",
];

/// Qwen Code CLI backend。
///
/// Qwen Code は Gemini CLI のフォークが基になっており、CLI インタフェースは概ね Gemini と同形と想定。
/// 詳細フラグは未確認だが、stdin プロンプトの素朴な使い方で動く前提。
/// 実機で問題があれば `[ai.qwen].extra_args` で調整できる。
///
/// 戦略:
/// - stdin から prompt を流す (ARG_MAX 回避)。
/// - JSON 強制機能は無いので system prompt で `{message, commands}` 出力を指示。
/// - session resume は使わず、内部で履歴 (user_prompt, ai_message) を保持して毎回再送。
pub struct QwenBackend {
    system_prompt: String,
    log_path: Option<String>,
    base_extra_args: Vec<String>,
    /// runtime モデル指定 (`/model`)。`Some` のとき send() 時に `--model <m>` を追加。
    model: Option<String>,
    /// runtime effort 指定 (`/effort`)。Qwen CLI には該当フラグが無いので保存のみで適用しない。
    effort: Option<String>,
    /// `/model` `/effort` ピッカーの候補リスト設定 (effort は組み込み既定なし)。
    options: OptionLists,
    history: Vec<(String, String)>,
}

impl QwenBackend {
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
            base_extra_args: cfg.qwen.extra_args.clone(),
            model: (!cfg.model.is_empty()).then(|| cfg.model.clone()),
            effort: (!cfg.effort.is_empty()).then(|| cfg.effort.clone()),
            options: cfg.qwen.options.clone(),
            history: Vec::new(),
        }
    }
}

impl AiBackend for QwenBackend {
    fn name(&self) -> &'static str {
        "qwen"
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
        // qwen CLI には reasoning effort フラグが無いので保存のみ (実リクエストには反映されない)。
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
            &[],
            &self.log_path,
        )
    }

    fn clear_history(&mut self) {
        self.history.clear();
    }

    fn resume_command(&self) -> Option<String> {
        // qwen CLI は非対話起動でも session 保存することがあるが仕様が不安定。
        // `--continue` (= `-c`) で最新セッションを呼ぶ best-effort 案内を返す。
        // 1 ターンも会話していない場合は None。
        if self.history.is_empty() {
            None
        } else {
            Some("qwen --continue".to_string())
        }
    }

    fn send(&mut self, req: &AiRequest) -> Result<AiResponse, AiError> {
        let prompt = build_full_prompt(
            &self.system_prompt,
            &self.history,
            req.terminal_context,
            req.user_prompt,
        );

        let mut args: Vec<String> = self.base_extra_args.clone();
        if let Some(m) = &self.model {
            args.push("--model".to_string());
            args.push(m.clone());
        }

        let stdout = run_cli_capture_stdout("qwen", &args, &prompt, &self.log_path)?;
        let response = parse_ai_response_lossy(&stdout);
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
        let backend = QwenBackend::new(&AiConfig::default(), &LogConfig::default());
        assert!(!backend.available_models().is_empty());
    }
}
