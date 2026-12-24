use crate::ai::{BackendKind, ProposedCommand, Question, Risk};
use crate::config::DisplayConfig;
use crate::vetted_command::VettedCommand;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use unicode_width::UnicodeWidthChar;

// 低レベル入力の framing は crate::input に集約。confirm / passthrough / minibuffer は
// next_event を消費する薄い層になる (fd 0 / コンソールの直接読みはここから無くなる)。
use crate::input::{self, StdinSource, Tok};

static PROMPT_HISTORY: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

/// 確認プロンプトのキー説明行を「プロセス起動後、最初に確認プロンプトを出す 1 回だけ」
/// 表示するためのフラグ。永続化しない (プロセスごとに true から始まる)。
static CONFIRM_HELP_PENDING: AtomicBool = AtomicBool::new(true);

fn prompt_history() -> &'static Mutex<Vec<String>> {
    PROMPT_HISTORY.get_or_init(|| Mutex::new(Vec::new()))
}

/// 起動時に永続化された minibuffer 履歴を読み込む (`crate::history::init` の結果を渡す)。
/// 入力スレッド spawn より前に一度だけ呼ぶこと。
pub fn init_prompt_history(entries: Vec<String>) {
    if entries.is_empty() {
        return;
    }
    if let Ok(mut history) = prompt_history().lock() {
        history.extend(entries);
    }
}

pub enum InputEvent {
    PtyData(Vec<u8>),
    AiPrompt(String),
    PassthroughEnded,
    /// minibuffer をキャンセル (ESC / Ctrl+C / Ctrl+/ / "exit" / 空 Ctrl+D) した。
    /// main loop が `refresh_prompt` でシェルプロンプトを再表示する。
    MinibufferCancelled,
    /// `ReadLine` 中にユーザが Ctrl+C を押した (もしくは EOF)。
    /// 確認プロンプト中なら「残りコマンドを全部キャンセル」を意味する。
    ReadLineCancelled,
    /// `ReadConfirmKey` でユーザが Yes/No/All のいずれかを 1 キーで選んだ。
    Confirm(ConfirmChoice),
}

static MINIBUFFER_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn minibuffer_active() -> bool {
    MINIBUFFER_ACTIVE.load(Ordering::Relaxed)
}

// 低レベル端末操作は crate::term (platform 層) に集約。呼び出し側の従来名を維持する
// ための再エクスポート (check_and_clear_sigwinch は歴史的名称)。
pub use crate::term::{
    check_and_clear_resize as check_and_clear_sigwinch, drain_stdin_nonblocking,
    restore_terminal_settings, save_terminal_settings, terminal_size,
};

/// ターミナルの "aish 動作中" 表示を OSC で設定する。
/// - OSC 0/1/2: アイコン名 / ウィンドウタイトル
/// - OSC 10/11/12: 前景 / 背景 / カーソル色 (色指定が空でない場合のみ送る)
///
/// PTY のコンテンツ領域には一切干渉しないため、fullscreen アプリやスクロール領域と衝突しない。
pub fn setup_terminal_indicator(title: &str, fg_color: &str, bg_color: &str, cursor_color: &str) {
    let mut stdout = io::stdout();
    // OSC 0: icon name + window title (両方をまとめてセット)
    let _ = write!(stdout, "\x1b]0;{title}\x07");
    // OSC 1: icon name (タブ名のみのターミナル向け)
    let _ = write!(stdout, "\x1b]1;{title}\x07");
    // OSC 2: window title (タイトルバーのみのターミナル向け)
    let _ = write!(stdout, "\x1b]2;{title}\x07");
    if !fg_color.is_empty() {
        let _ = write!(stdout, "\x1b]10;{fg_color}\x07");
    }
    if !bg_color.is_empty() {
        let _ = write!(stdout, "\x1b]11;{bg_color}\x07");
    }
    if !cursor_color.is_empty() {
        let _ = write!(stdout, "\x1b]12;{cursor_color}\x07");
    }
    let _ = stdout.flush();
}

/// 起動時に OSC 0/1/2 で設定したタイトルと OSC 10/11/12 で設定した色をリセットする。
/// OSC 110/111/112 はそれぞれ前景/背景/カーソル色をターミナルのデフォルトに戻す。
pub fn cleanup_terminal_indicator() {
    let mut stdout = io::stdout();
    // タイトルを空文字でクリア (シェル側のプロンプトが上書きする想定)
    let _ = write!(stdout, "\x1b]0;\x07");
    let _ = write!(stdout, "\x1b]1;\x07");
    let _ = write!(stdout, "\x1b]2;\x07");
    // 色をデフォルトに戻す
    let _ = write!(stdout, "\x1b]110\x07");
    let _ = write!(stdout, "\x1b]111\x07");
    let _ = write!(stdout, "\x1b]112\x07");
    let _ = stdout.flush();
}

pub enum InputRequest {
    Passthrough(String),
    /// y/n/A 確認プロンプト用。1 キー (Enter 不要) で確定する。
    /// IME 経由の全角・ひらがな確定文字 (`ｙ` / `ｎ` / `あ` 等) も受理する。
    /// `enter_all` = Enter を All (残り全部を自動承認) にするか。`enter_runs_all` の結果を
    /// 渡す: 残コマンドがあり、かつこの提案でまだ 1 件もスキップしていないときだけ true。
    /// false なら Enter = Yes (このコマンド 1 件だけ実行)。Space は文脈に依らず常に Yes。
    ReadConfirmKey {
        enter_all: bool,
    },
    /// キー入力を待たずに aishプロンプト (minibuffer) を直接開く。確認プロンプトで
    /// Ctrl+/ が押された後 (残りコマンド中止 → シェルプロンプト復帰後) に `InputGate` が
    /// Passthrough の代わりに 1 回だけ発行する (§ 15.2)。結果は通常の Ctrl+/ と同じ
    /// `AiPrompt` / `MinibufferCancelled` + `PassthroughEnded` で返る。
    OpenMinibuffer,
}

pub fn build_color_start(color: &str) -> String {
    if color.is_empty() {
        return String::new();
    }
    format!("{color}\x1b[K")
}

/// AI 提案コマンドの危険度 (`Risk`) を確認画面の文字色 (256-color) にマップする。
/// ユーザ指定の色分け: Green=緑 / Yellow=黄 / Orange=橙 / Red=赤。
/// ネオン調の原色を避けトーンダウンした値を使う (緑 40→108 / 黄 226→178 / 赤 196 維持)。
/// 緑はさらに彩度を落としたセージ 108。橙は 208: aish ブランド色が紫 141 に移ったので
/// (2026-12)、ブランド色との衝突回避で暗くしていた深橙 166 から警告として目立つ 208 に戻した。
/// ハードコード既定 (config 化はしない)。
pub fn risk_color(risk: Risk) -> &'static str {
    match risk {
        Risk::Green => "\x1b[38;5;108m",
        Risk::Yellow => "\x1b[38;5;178m",
        Risk::Orange => "\x1b[38;5;208m",
        Risk::Red => "\x1b[38;5;196m",
    }
}

/// AI バックエンド種別ごとの識別色 (256-color)。未知名は orange にフォールバック。
/// Generic backend は `name = "generic:<provider-name>"` 形式で渡される想定で、
/// 表からは引かず、呼び出し側 (`backend_color_for_kind`) が
/// `BackendKind::generic_meta()` を直接見て recipe.color を取り出す。
fn backend_color_code(name: &str) -> u8 {
    match name {
        "claude" => 208,     // orange (Anthropic 寄り)
        "codex" => 39,       // cyan-blue
        "gemini" => 135,     // purple
        "qwen" => 198,       // pink-magenta
        "cursor" => 220,     // amber/gold (Cursor brand 寄り)
        "copilot" => 41,     // emerald green (GitHub 寄り)
        "nvidia" => 118,     // bright green (NVIDIA brand 寄り)
        "antigravity" => 33, // azure blue (Google/Antigravity 寄り)
        "grok" => 244,       // neutral gray (xAI/Grok 寄り)
        _ => 208,
    }
}

/// `BackendKind` から 256-color コードを引く。Generic は recipe.color を返す。
fn backend_color_for_kind(kind: BackendKind) -> u8 {
    if let Some(meta) = kind.generic_meta() {
        return meta.recipe.color;
    }
    backend_color_code(kind.as_str())
}

/// 起動時のバナーを表示する。
/// ロゴ (aish ASCII アート) は Sunset 配色 (黄→橙→赤橙→マゼンタ) の truecolor。
/// 続く status 行でバージョン + バックエンド名 (バックエンド別色) + (あれば) モデル名 +
/// (あれば) effort + キーヒント。
pub fn print_startup_banner(
    kind: BackendKind,
    model: Option<&str>,
    effort: Option<&str>,
    version: &str,
) {
    // Sunset gradient: A=yellow-orange / I=orange / S=red-orange / H=magenta
    let c_a = "\x1b[38;2;255;200;40m";
    let c_i = "\x1b[38;2;255;140;0m";
    let c_s = "\x1b[38;2;255;80;40m";
    let c_h = "\x1b[38;2;220;40;100m";
    let backend_col = backend_color_for_kind(kind);
    let backend_color = format!("\x1b[1;38;5;{backend_col}m");
    let backend_name = kind.as_str();
    let dim = "\x1b[38;5;245m";
    let model_color = "\x1b[38;5;250m";
    let reset = "\x1b[0m";

    println!("  {c_a}▄▀█{reset} {c_i}█{reset} {c_s}█▀{reset} {c_h}█░█{reset}  ");
    print!("  {c_a}█▀█{reset} {c_i}█{reset} {c_s}▄█{reset} {c_h}█▀█{reset}  ");
    print!("  {dim}v{version} · {reset}{backend_color}{backend_name}{reset}");
    if let Some(m) = model {
        print!(" {dim}·{reset} {model_color}{m}{reset}");
    }
    if let Some(e) = effort {
        print!(" {dim}·{reset} {model_color}{e}{reset}");
    }
    println!(" {dim}· (Ctrl+/){reset}");
    let _ = io::stdout().flush();
}

const SPINNER_FRAMES: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

pub struct Spinner {
    running: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Spinner {
    pub fn start(
        display: &DisplayConfig,
        kind: BackendKind,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Self {
        let running = Arc::new(AtomicBool::new(true));
        let running_clone = running.clone();
        let color = build_color_start(&display.thinking_color);
        // 思考中バックエンド情報を `[backend model effort] ` プレフィックスとして付ける。
        // backend 名のみ backend 色 (起動バナーと統一)、続けて `\x1b[0m` でリセットしてから
        // thinking 色 (`color`) を再付与し、model/effort/メッセージを thinking 色に戻す。
        // model/effort が None の欄はスペースごと省略する。
        let backend_seq = format!("\x1b[1;38;5;{}m", backend_color_for_kind(kind));
        let mut prefix = format!("[{backend_seq}{}\x1b[0m{color}", kind.as_str());
        if let Some(m) = model {
            prefix.push(' ');
            prefix.push_str(m);
        }
        if let Some(e) = effort {
            prefix.push(' ');
            prefix.push_str(e);
        }
        prefix.push_str("] ");
        let message = format!("{prefix}{}", display.thinking_message);

        let handle = std::thread::spawn(move || {
            let mut stdout = io::stdout();
            let mut i = 0;
            // 現在カーソルがある行に \r で戻りながらフレームを更新する。
            // Spinner は AI 思考中に呼ばれ、直前は minibuffer のエコー出力後の
            // 新しい行頭にカーソルがあるので、その行をスピナー専用に使う。
            while running_clone.load(Ordering::Relaxed) {
                let _ = write!(
                    stdout,
                    "\r{}{} {}\x1b[0m\x1b[K",
                    color, SPINNER_FRAMES[i], message
                );
                let _ = stdout.flush();
                i = (i + 1) % SPINNER_FRAMES.len();
                std::thread::sleep(Duration::from_millis(80));
            }
            // 終了時は行をクリアして次の出力 (AI 応答) が同じ行に出るようにする
            let _ = write!(stdout, "\r\x1b[K");
            let _ = stdout.flush();
        });

        Spinner {
            running,
            handle: Some(handle),
        }
    }

    pub fn stop(mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// 制御文字 1 つを caret 記法で `out` に追記する。
/// C0 (0x00-0x1f) → `^X` (X = c + 0x40)、DEL (0x7f) → `^?`、その他 `char::is_control()`
/// (C1 等) も `^?` に潰す。ESC は `^[`、CR は `^M`、TAB は `^I`、LF は `^J`。
fn push_caret(out: &mut String, c: char) {
    match c {
        '\x7f' => out.push_str("^?"),
        c if (c as u32) < 0x20 => {
            out.push('^');
            // 0x00..=0x1f → '@'(0x40)..='_'(0x5f)
            out.push((b'@' + c as u8) as char);
        }
        // C1 等の非 ASCII 制御文字はまとめて `^?` に潰す (稀)。
        _ => out.push_str("^?"),
    }
}

/// AI 由来の 1 論理行 (改行を含まない前提) 内の制御文字を caret 記法で可視化する。
/// 印字可能文字はそのまま。TAB も含め全制御文字を caret 化する (最大可視化)。
///
/// 目的: AI が返す message / 拒否コマンドを端末に出すとき、`\r` や `\x1b[2K` 等で確認画面の
/// 見た目を送信バイトとズラす偽装 (= ユーザが見て承認した物 ≠ 実際に送る物) を防ぐ。
/// `\n` は呼び出し側が `.lines()` で分割済みなので通常ここには来ないが、来ても `^J` に可視化される。
pub(crate) fn visualize_control_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control() {
            push_caret(&mut out, c);
        } else {
            out.push(c);
        }
    }
    out
}

/// AI 提案コマンドの 1 行 (改行は呼び出し側が `split('\n')` で分割済みの前提) を表示用に
/// 可視化する。`visualize_control_line` との違いは **TAB (`\t`) を caret 化せず literal の
/// まま通す**こと。TAB は `VettedCommand::vet` が許可する制御文字 (字下げ用) であり、上移動・
/// 行消去ができないので確認画面の偽装に使えないため、字下げの見た目を保つほうを優先する。
/// `\t`/`\n` 以外の制御文字 (CR/ESC/NUL/DEL/C1 等。vet が拒否する集合) は caret 化する。
/// この「literal で通す集合 = `\n`/`\t`」は `VettedCommand::vet` の許可集合と一致させること。
fn visualize_command_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c == '\t' {
            out.push('\t');
        } else if c.is_control() {
            push_caret(&mut out, c);
        } else {
            out.push(c);
        }
    }
    out
}

/// 制御文字を含むため実行を拒否したコマンドを、可視化したうえで理由付きで表示する。
/// (検証自体は `crate::vetted_command::VettedCommand::vet` が行う)
pub fn print_rejected_command(cmd: &str, display: &DisplayConfig) {
    let color = build_color_start(&display.confirm_color);
    let safe = visualize_control_line(cmd);
    println!("\n{color}制御文字を含むため実行しません: {safe}\x1b[K\x1b[0m");
    io::stdout().flush().ok();
}

/// AI 応答ラベルの中身 `backend[/model][/effort]` を組み立てる純関数 (golden test 対象)。
/// model/effort は明示選択済みの欄だけを順に `/` で連結し、None の欄は省略する。
/// スピナー `Spinner::start` の欄省略方針と一致させること。
fn format_backend_label(kind: BackendKind, model: Option<&str>, effort: Option<&str>) -> String {
    let mut out = String::from(kind.as_str());
    if let Some(m) = model {
        out.push('/');
        out.push_str(m);
    }
    if let Some(e) = effort {
        out.push('/');
        out.push_str(e);
    }
    out
}

pub fn print_ai_message(
    message: &str,
    kind: BackendKind,
    model: Option<&str>,
    effort: Option<&str>,
    display: &DisplayConfig,
) {
    let color = build_color_start(&display.ai_color);
    // ラベルは `[backend/model/effort]> `。model/effort は明示選択済みの欄だけ
    // `/` で連結し、None の欄は省略する (スピナー `Spinner::start` と同じ省略方針。
    // CLI 内部デフォルトは aish から取得不能なので表示しない)。
    let label = format!("[{}]> ", format_backend_label(kind, model, effort));
    let mut first = true;
    for line in message.lines() {
        // AI 出力は未信頼。行内の制御文字を可視化してから描画する。
        let line = visualize_control_line(line);
        if first {
            println!("{color}{label}{line}\x1b[K\x1b[0m");
            first = false;
        } else {
            println!("{color}{line}\x1b[K\x1b[0m");
        }
    }
    if first {
        // message が空でも ラベルだけは出す。
        println!("{color}{label}\x1b[K\x1b[0m");
    }
    io::stdout().flush().ok();
}

/// slash command (/effort, /model, /ai 等) の処理結果を表示する。
/// AI 応答とは色を変えて識別しやすくする (dim gray)。
pub fn print_slash_result(message: &str) {
    for line in message.lines() {
        println!("\x1b[38;5;245m{line}\x1b[K\x1b[0m");
    }
    io::stdout().flush().ok();
}

pub fn print_ai_commands(commands: &[ProposedCommand], display: &DisplayConfig) {
    if commands.is_empty() {
        return;
    }
    let header_color = build_color_start(&display.ai_color);
    println!("{header_color}Proposed commands:\x1b[K\x1b[0m");
    for (i, pc) in commands.iter().enumerate() {
        // 各エントリを危険度の色で描画 (説明はここでは出さず、確認プロンプトで出す)。
        // 複数行コマンド (heredoc / スクリプト) は各行を 1 行として描画し、2 行目以降は
        // 番号プレフィクス幅ぶん字下げして揃える (= ユーザが送信される全行を漏れなく見る)。
        // `\n` で分割し、CR/ESC 等の偽装用制御文字は caret 化、TAB は字下げ literal で残す。
        let color = risk_color(pc.risk);
        let prefix = format!("  {}: ", i + 1);
        let indent = " ".repeat(prefix.len());
        let mut first = true;
        for line in pc.command.split('\n') {
            let line = visualize_command_segment(line);
            if first {
                println!("{color}{prefix}{line}\x1b[K\x1b[0m");
                first = false;
            } else {
                println!("{color}{indent}{line}\x1b[K\x1b[0m");
            }
        }
    }
    io::stdout().flush().ok();
}

/// Y/n/a 確認プロンプトを表示する。`VettedCommand` (制御文字フリー検証済み) しか
/// 受け付けないため、ここで表示される文字列 = `send_approved_command` で送られる
/// バイト列が型レベルで一致する (確認画面の偽装防止)。
pub fn print_single_confirm_prompt(
    cmd: &VettedCommand<'_>,
    index: usize,
    total: usize,
    risk: Option<Risk>,
    enter_all: bool,
    display: &DisplayConfig,
) {
    // キー説明行は「起動後、最初に確認プロンプトを出す 1 回だけ」表示する
    // (揮発。ファイル保存はしない)。swap で true→false にして以降は出さない。
    let show_help = CONFIRM_HELP_PENDING.swap(false, Ordering::SeqCst);
    print!(
        "{}",
        build_confirm_prompt(
            cmd,
            index,
            total,
            risk,
            &display.confirm_color,
            show_help,
            enter_all
        )
    );
    io::stdout().flush().ok();
}

/// 確認プロンプトで Enter を All (残り全部を自動承認) にするかの判定 (純関数、golden test 対象)。
/// 残コマンドがあり (`index < total`、index は 1 始まり)、かつこの提案でまだ 1 件も
/// スキップしていないときだけ true。
///
/// **一度でもスキップしたら以降は Enter = Yes (1 件だけ) に落とす** (2026-12 ユーザ指示):
/// AI 提案の後続コマンドはスキップしたコマンドを前提にしていることがあり (`cd` してから
/// `rm` 等)、スキップ直後の Enter で残りを一括実行させないための保険。AI の申告に頼らず
/// 効く。`a` キーの明示的な All は引き続き使える。プロンプト表示 (`build_confirm_prompt`) と
/// キー読み取り (`ReadConfirmKey`) の両方がこの 1 関数の結果を使う (表示と挙動のズレ防止)。
pub fn enter_runs_all(index: usize, total: usize, skipped_before: bool) -> bool {
    index < total && !skipped_before
}

/// 確認プロンプト文字列を組み立てる純関数 (golden test 対象)。
/// トラスト隣接: 表示する `raw` (= `cmd.as_str()`) はそのまま結果に含まれ、可視化した各行が
/// 送信バイトと 1:1 対応する。危険度色は装飾で、コマンドバイトを一切変えない。
fn build_confirm_prompt(
    cmd: &VettedCommand<'_>,
    index: usize,
    total: usize,
    risk: Option<Risk>,
    confirm_color: &str,
    show_help: bool,
    enter_all: bool,
) -> String {
    // 残コマンドがある (= 最後ではない) ときだけ [A]/[q] を出す。
    // A = 残り全部を自動承認 (apt / sudo の慣習)、q = 残りを中止。
    // 残コマンドありのデフォルト (Enter) は All なので A を大文字にして示す。
    // Space (または y) を押せばこのコマンド 1 件だけ実行する (y は小文字)。
    // 最後のコマンドでは「残り」が無いので A も q も隠して [y/n/e] に畳む
    // (この場合 Enter=Yes = このコマンド 1 件。q は押せば効くが最後では n とほぼ等価)。
    // e = このコマンドを編集してから再確認 (§ 15.15)。最後のコマンドでも編集は
    // 有用なので隠さず [y/n/e] に出す。
    // e (編集) はキー列挙の末尾に置く (ユーザ要望 2026-09)。残コマンドありは A/q も出す。
    // スキップ後 (enter_all=false かつ残あり) は Enter=Yes になるので、A を小文字にして
    // 「デフォルトではない (押せば効く)」ことを示す (`enter_runs_all` 参照)。
    let has_remaining = index < total;
    let options = match (has_remaining, enter_all) {
        (true, true) => "y/n/A/q/e",
        (true, false) => "y/n/a/q/e",
        (false, _) => "y/n/e",
    };
    // コマンド本文だけを危険度色にする。`Exec?` ラベルと `[options]` ブラケットは従来の
    // confirm_color を保つ (ブラケットは bold+reverse なので危険度色を当てると reverse と
    // 相まって派手になり視認性が落ちる — ユーザ指摘 2026-09。SPEC §15.7「ラベル/ブラケットは不変」)。
    let body_color: &str = match risk {
        Some(r) => risk_color(r),
        None => confirm_color,
    };
    // "Exec?" を明黄 228 + 灰背景 239 で表示する (ユーザ選択 2026-09)。aish プロンプト
    // (紫 + 暗紫背景) とは前景・背景の両方で、確認ブラケット (淡青 + 灰背景) とは前景色で区別する。
    // 選択肢 [Y/n] / [Y/n/a] は bold + reverse で強調。
    let label_on = "\x1b[38;5;228;48;5;239m";
    let hl_on = "\x1b[1;7m";
    // 先頭に改行を入れて、確認プロンプトを必ず行頭から開始する。
    // 2つ目以降は直前にシェルプロンプト (`user@host:~$ `) が描画されるため、
    // これを入れないと混ざってしまう。1つ目の前は空行になるが
    // `Proposed commands:` リストとの区切りになり視認性が上がる。
    // cmd 前後のスペースは色を付けないように、各セグメント境界で \x1b[0m リセットする。
    // VettedCommand は `\n`/`\t` 以外の制御文字フリーだが、可視化は防御的に残す
    // (vet と可視化の対象集合が将来ズレても「見た目 ≠ 送信バイト」の偽装だけは成立しないように)。
    let raw = cmd.as_str();
    let mut out = String::new();
    // 初回のみキー説明行を Exec? の「上」に淡グレーで出す。プロンプト行 (Exec? ... [opts] ) の
    // 直後でカーソルがキー入力を待ち echo するため、説明はプロンプトより上に置く (下に置くと
    // カーソル移動が必要 = ConPTY 対策でカーソル操作を増やさない原則に反する)。
    if show_help {
        let help = match (has_remaining, enter_all) {
            (true, true) => "  Enter=run all  Space=run  n=skip  q=abort  e=edit",
            (true, false) => "  Enter=run  a=run all  n=skip  q=abort  e=edit",
            (false, _) => "  Enter=run  n=skip  e=edit",
        };
        out.push_str(&format!("\n\x1b[38;5;245m{help}\x1b[0m"));
    }
    if raw.contains('\n') {
        // 複数行コマンド: "Exec?" を独立行に出し、コマンド全行を 2 空白字下げで描画してから
        // [options] を独立行に出す。コマンド各行は `\n` で分割し、TAB は字下げ literal・他の
        // 制御文字は caret 化する。送信される全行を承認前に漏れなく見せる (隠れ行を作らせない)。
        out.push_str(&format!("\n{confirm_color}{label_on}Exec?\x1b[0m"));
        for line in raw.split('\n') {
            let line = visualize_command_segment(line);
            out.push_str(&format!("\n{body_color}  {line}\x1b[0m"));
        }
        out.push_str(&format!("\n{confirm_color}{hl_on}[{options}]\x1b[0m "));
    } else {
        // 単一行: 従来どおり 1 行 (コマンドのみ危険度色、ラベル/ブラケットは confirm_color)。
        let cmd = visualize_command_segment(raw);
        out.push_str(&format!(
            "\n{confirm_color}{label_on}Exec?\x1b[0m {body_color}{cmd}\x1b[0m {confirm_color}{hl_on}[{options}]\x1b[0m "
        ));
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmChoice {
    Yes,
    No,
    All,
    /// q/Q: 残りコマンドを中止する。実行済みがあれば AI に follow-up、
    /// 1 つも実行していなければ通常プロンプトに戻る (中止判断は conversation 側)。
    Quit,
    /// e/E: このコマンドを `show_command_editor` で編集してから再確認する
    /// (編集結果を再 vet → confirm prompt 再表示。§ 15.15)。
    Edit,
    /// Ctrl+/: このコマンドを含む残りを中止し (AI に問わない = Ctrl+C と同じ)、
    /// シェルプロンプト復帰後に aishプロンプトを開く (§ 15.2)。
    OpenPrompt,
}

/// 文字の表示幅を返す（全角=2, 半角=1, 制御文字=0）
fn char_width(c: char) -> usize {
    UnicodeWidthChar::width(c).unwrap_or(0)
}

/// Y/n/a 確認プロンプトで「1 キー押下で即確定」する入力読み取り。
///
/// raw mode で 1 byte ずつ読み、UTF-8 マルチバイト文字はデコードして
/// `match_confirm_char` で判定する。IME 経由の全角・ひらがな確定文字も受理する
/// (`ｙ` `ｎ` `あ` 等)。詳細は `match_confirm_char` のテーブルを参照。
///
/// 戻り値:
/// - `Some(ConfirmChoice)`: ユーザが Y/N/A 相当のキーを押した
///   (Ctrl+/ = `OpenPrompt`: 残り中止 + aishプロンプトを開く、も含む)
/// - `None`: Ctrl+C / Ctrl+D (EOF) / ESC 単独 → 「残り全部キャンセル」
///
/// 未知キー / 制御文字は無視して次のキーを待つ (打ち間違いで意図せず No に
/// なるのを避けるため)。raw mode は ECHO off なので、マッチした文字のみ
/// stdout に echo する。
/// `enter_all` = `enter_runs_all` の結果。Enter のデフォルトは true → All (残り全部を
/// 自動承認)、最後/単一 → Yes (このコマンド 1 件だけ実行)。Space は常に Yes (1 件だけ)。
pub fn read_confirm_key(enter_all: bool) -> Option<ConfirmChoice> {
    read_confirm_key_impl(enter_all)
}

/// 押されたキーをそのまま `\n` 付きでターミナルに描画する。
/// raw mode は ECHO off なので、確定したことをユーザに見せるために手動で echo する。
/// `y` / `Y` などは押下の大小をそのまま反映し、`match` で大文字固定にはしない。
fn echo_confirm(c: char) {
    let mut stdout = io::stdout();
    // CLAUDE.md: echo_confirm は match を持たず write!("{c}\x1b[0m\n") だけ (writeln! に置換しない)。
    #[allow(clippy::write_with_newline)]
    let _ = write!(stdout, "{c}\x1b[0m\n");
    let _ = stdout.flush();
}

/// 1 文字を Yes / No / All / Quit / なし にマッピングする。
/// ASCII y/Y/n/N/a/A/q/Q + IME 経由の全角・ひらがな確定文字をサポート。
/// Enter と Space は文脈 (残コマンド有無) で意味が変わるため、ここでは扱わず
/// `read_confirm_key_impl` の `Tok::Enter` / Space 分岐で判定する。
fn match_confirm_char(c: char) -> Option<ConfirmChoice> {
    match c {
        // Yes: ASCII / 全角小文字 / 全角大文字
        'y' | 'Y' | 'ｙ' | 'Ｙ' => Some(ConfirmChoice::Yes),
        // No: ASCII / 全角小文字 / 全角大文字 / ひらがな「ん」(romaji "n" 確定の自然結果)
        'n' | 'N' | 'ｎ' | 'Ｎ' | 'ん' => Some(ConfirmChoice::No),
        // All: ASCII / 全角小文字 / 全角大文字 / ひらがな「あ」(romaji "a" 確定の自然結果)
        'a' | 'A' | 'ａ' | 'Ａ' | 'あ' => Some(ConfirmChoice::All),
        // Quit: ASCII / 全角小文字 / 全角大文字 (「q」に対応する自然なひらがなは無いので付けない)
        'q' | 'Q' | 'ｑ' | 'Ｑ' => Some(ConfirmChoice::Quit),
        // Edit: ASCII / 全角小文字 / 全角大文字 / ひらがな「え」(romaji "e" 確定の自然結果)
        'e' | 'E' | 'ｅ' | 'Ｅ' | 'え' => Some(ConfirmChoice::Edit),
        _ => None,
    }
}

fn read_confirm_key_impl(enter_all: bool) -> Option<ConfirmChoice> {
    // 入力の framing は crate::input に集約済み。ここは Tok を解釈するだけの薄い層。
    // Enter が制御文字フィルタに飲まれる順序トラップは next_event 側で型として解消済み。
    let mut src = StdinSource::new();
    let mut pasting = false;
    loop {
        let ev = input::next_event(&mut src);
        // bracketed paste の本文は承認キーとして解釈しない。貼り付けに含まれる空白は
        // Space=Yes、先頭 'a' は All になり得るため、PasteStart〜PasteEnd は丸ごと捨てる
        // (信頼の根幹: 貼り付けで意図せず実行/一括承認しない)。
        match ev.tok {
            Tok::PasteStart => {
                pasting = true;
                continue;
            }
            Tok::PasteEnd => {
                pasting = false;
                continue;
            }
            _ if pasting => continue,
            _ => {}
        }
        match ev.tok {
            Tok::Eof => return None,
            // Ctrl+C / Ctrl+D: 残り全部中止 + AI に問い合わせない (None = ReadLineCancelled)。
            // **必ず改行を出してから抜ける**。これをしないと、直後にメインループが
            // 送るシェルプロンプトのリフレッシュ (bash の `\r` + プロンプト文字列;
            // しかも先頭の改行は drain 側で除去される) が、カーソルがまだ
            // `Exec? ... [Y/n/e/a/q] ` 行末にあるためその行を上書きして消してしまう
            // (ユーザ報告: キャンセルで最終行がプロンプトに上書きされる)。Y/n/e/a/q は
            // echo で改行が入るのでクリーン。Ctrl+C/Ctrl+D だけ echo char が無いので
            // ここで明示的に改行を出して揃える。
            Tok::Ctrl(0x03) | Tok::Ctrl(0x04) => {
                let mut stdout = io::stdout();
                let _ = stdout.write_all(b"\n");
                let _ = stdout.flush();
                return None;
            }
            // Ctrl+/: 残り全部中止 (AI に問わない) + aishプロンプトを開く。実行はしない
            // (安全側)。Ctrl+C と同じく echo char が無いので、抜ける前に改行を出して
            // 直後のシェルプロンプトリフレッシュが `Exec? ...` 行を上書きしないようにする。
            // minibuffer はここでは開かない: main スレッドが対話を畳んでシェルプロンプトを
            // 再表示した後、`InputRequest::OpenMinibuffer` で開く (描画の競合防止)。
            Tok::Ctrl(0x1f) => {
                let mut stdout = io::stdout();
                let _ = stdout.write_all(b"\n");
                let _ = stdout.flush();
                return Some(ConfirmChoice::OpenPrompt);
            }
            // 単独 ESC = n と同じ (このコマンド 1 回分だけスキップ)。入力 char が
            // 無いので「スキップした」視覚表現として 'n' を echo (末尾 `\n` でプロンプト行はクリーン)。
            Tok::Esc => {
                echo_confirm('n');
                return Some(ConfirmChoice::No);
            }
            // Enter = デフォルト。残コマンドあり → All (残り全部を自動承認)、
            // 最後/単一 → Yes (このコマンド 1 件だけ実行)。入力 char が無いので
            // prompt のデフォルト表記に合わせて echo する (残あり=大文字 'A' / 最後=小文字 'y')。
            Tok::Enter => {
                if enter_all {
                    echo_confirm('A');
                    return Some(ConfirmChoice::All);
                }
                echo_confirm('y');
                return Some(ConfirmChoice::Yes);
            }
            // Space = 常に Yes (このコマンド 1 件だけ実行)。文脈に依らず、echo は 'y'。
            Tok::Char(' ') => {
                echo_confirm('y');
                return Some(ConfirmChoice::Yes);
            }
            // マッチする文字なら確定。未知文字は無視して再読み取り
            // (打ち間違いで意図せず No になる事故を避ける)。
            Tok::Char(c) => {
                if let Some(choice) = match_confirm_char(c) {
                    echo_confirm(c);
                    return Some(choice);
                }
            }
            // 矢印キー等のシーケンス・修飾キー・その他制御文字は無視して待つ。
            _ => {}
        }
    }
}

/// `/model` `/effort` の対話ピッカー。`items` から 1 つを ↑↓ で選び Enter で確定する。
/// 返り値: `Some(index)` = 確定 / `None` = 取消 (Esc / Ctrl+C / Ctrl+D) または `items` 空。
///
/// confirm プロンプトと同じく **main スレッドが fd0 を直接読む同期ブロッキング関数**
/// (入力スレッドが parked の `AiPrompt` arm 内から呼ばれる前提)。termios は触らない
/// (セッション全体で raw 維持)。描画は stdout 専用で PTY には書かない。
pub fn show_picker(title: &str, items: &[String], current: Option<usize>) -> Option<usize> {
    if items.is_empty() {
        return None;
    }
    show_picker_impl(title, items, current)
}

/// ピッカーの 1 キー分の状態遷移 (純関数、golden test 対象)。
#[derive(Debug, PartialEq, Eq)]
enum PickerAction {
    Move(usize),
    Select(usize),
    Cancel,
    Ignore,
}

fn picker_step(sel: usize, len: usize, tok: &Tok) -> PickerAction {
    match tok {
        Tok::Up => PickerAction::Move(sel.saturating_sub(1)),
        Tok::Down => PickerAction::Move((sel + 1).min(len.saturating_sub(1))),
        Tok::Home => PickerAction::Move(0),
        Tok::End => PickerAction::Move(len.saturating_sub(1)),
        Tok::Enter => PickerAction::Select(sel),
        // Esc / Ctrl+C / Ctrl+D = 取消。confirm と揃える。
        Tok::Esc | Tok::Ctrl(0x03) | Tok::Ctrl(0x04) => PickerAction::Cancel,
        // 矢印以外のシーケンス・文字・修飾キーは無視して待つ。
        _ => PickerAction::Ignore,
    }
}

/// 描画開始行 (原点) へカーソルを戻す。render は原点開始・最終行末で終わる契約なので
/// `total_lines - 1` 行だけ上に戻して桁頭へ。`total_lines == 1` のときは `\r` だけ。
fn picker_move_to_origin<W: Write>(out: &mut W, total_lines: usize) {
    if total_lines > 1 {
        let _ = write!(out, "\x1b[{}A", total_lines - 1);
    }
    let _ = write!(out, "\r");
}

/// ピッカー領域を描画する。カーソルは原点 (描画開始行・桁頭) にある前提で、
/// 最終行末で終わる (末尾改行を出さない = 予約領域を超える scroll を起こさない)。
fn render_picker<W: Write>(
    out: &mut W,
    title: &str,
    items: &[String],
    sel: usize,
    top: usize,
    view_h: usize,
) {
    // title 行 (グレー)。選択位置 / 総数も出す。
    let _ = write!(
        out,
        "\x1b[2K\x1b[38;5;245m{title}  [{}/{}] (\u{2191}\u{2193} Enter=select Esc=cancel)\x1b[0m",
        sel + 1,
        items.len()
    );
    let end = (top + view_h).min(items.len());
    for (offset, item) in items[top..end].iter().enumerate() {
        let idx = top + offset;
        let _ = write!(out, "\r\n\x1b[2K");
        if idx == sel {
            // 選択行は反転表示 + マーカー。
            let _ = write!(out, "\x1b[7m> {item}\x1b[0m");
        } else {
            let _ = write!(out, "  {item}");
        }
    }
    let _ = out.flush();
}

fn show_picker_impl(title: &str, items: &[String], current: Option<usize>) -> Option<usize> {
    let (rows, _cols) = terminal_size();
    let mut sel = current.unwrap_or(0).min(items.len() - 1);
    // 可視 item 数: 端末高さから title 行 + 余白 1 を引いた範囲に収める。
    let max_visible = (rows as usize).saturating_sub(2).max(1);
    let view_h = items.len().min(max_visible);
    let total_lines = view_h + 1; // title 行 + item 可視行

    let mut stdout = io::stdout();
    // 領域確保: total_lines 改行で (最下行なら) scroll させてから原点へ戻る。
    // 以降ループ中は最終行末で止まる描画なので追加 scroll は起きない。
    for _ in 0..total_lines {
        let _ = stdout.write_all(b"\n");
    }
    let _ = write!(stdout, "\x1b[{total_lines}A");
    let _ = stdout.flush();

    let mut top = 0usize;
    let mut src = StdinSource::new();
    let result;
    // 初回は領域確保直後で既に原点にいる。2 回目以降は最終行末にカーソルがあるので、
    // 描画前に原点へ戻さないと前回描画の下に重ねて描いてしまう (一覧が何度も表示される回帰)。
    let mut first = true;
    loop {
        // sel が可視窓に入るよう top を調整。
        if sel < top {
            top = sel;
        } else if sel >= top + view_h {
            top = sel + 1 - view_h;
        }
        if !first {
            picker_move_to_origin(&mut stdout, total_lines);
        }
        first = false;
        render_picker(&mut stdout, title, items, sel, top, view_h);
        let ev = input::next_event(&mut src);
        match picker_step(sel, items.len(), &ev.tok) {
            PickerAction::Move(n) => sel = n,
            PickerAction::Select(idx) => {
                result = Some(idx);
                break;
            }
            PickerAction::Cancel => {
                result = None;
                break;
            }
            PickerAction::Ignore => {}
        }
    }
    // 描画領域を消去して原点へ。後続の print_slash_result が原点から結果を出す。
    picker_move_to_origin(&mut stdout, total_lines);
    let _ = write!(stdout, "\x1b[0J");
    let _ = stdout.flush();
    result
}

/// 質問の選択肢末尾に自動追加する「その他 (自由入力)」項目の表示名。
/// UI 文言は英語固定 (確認プロンプトの説明行等と同じ方針)。
const QUESTION_OTHER_LABEL: &str = "Other (type your answer)";

/// `ask_question` の結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionOutcome {
    /// 回答した。`selected` は `Question::options` の index (昇順)。`other` は
    /// 「その他」で入力した自由文 (前後空白除去済み・非空)。複数選択で何も選ばず
    /// Enter した場合は `selected` 空 + `other` None (= 該当なし)。
    Answered {
        selected: Vec<usize>,
        other: Option<String>,
    },
    /// Esc / Ctrl+C / Ctrl+D で取り消した (対話を終了する)。
    Cancelled,
}

/// 質問ピッカーの 1 キー分の状態遷移 (純関数、golden test 対象)。
#[derive(Debug, PartialEq, Eq)]
enum ChoiceAction {
    Move(usize),
    /// チェックボックスの切り替え (複数選択のみ)。
    Toggle(usize),
    Confirm,
    Cancel,
    Ignore,
}

fn choice_step(sel: usize, len: usize, multiple: bool, tok: &Tok) -> ChoiceAction {
    match tok {
        Tok::Up => ChoiceAction::Move(sel.saturating_sub(1)),
        Tok::Down => ChoiceAction::Move((sel + 1).min(len.saturating_sub(1))),
        Tok::Home => ChoiceAction::Move(0),
        Tok::End => ChoiceAction::Move(len.saturating_sub(1)),
        // Space = チェック切り替え (複数選択のみ。IME オン時の全角空白も受理)。
        // 単一選択では無視する (確定は Enter だけ = 打ち間違いで確定させない)。
        Tok::Char(' ') | Tok::Char('\u{3000}') if multiple => ChoiceAction::Toggle(sel),
        Tok::Enter => ChoiceAction::Confirm,
        // Esc / Ctrl+C / Ctrl+D = 取消。confirm / picker と揃える。
        Tok::Esc | Tok::Ctrl(0x03) | Tok::Ctrl(0x04) => ChoiceAction::Cancel,
        _ => ChoiceAction::Ignore,
    }
}

/// 表示幅 `max` 桁に収まるよう切り詰める (純関数)。超える場合は末尾を `…` にする。
/// 質問ピッカーは「1 項目 = 画面 1 行」前提の相対描画なので、折り返しを起こす長い
/// 選択肢 (AI 由来で長さ不定・全角混在) を必ずここで 1 行に収める。
fn truncate_to_width(s: &str, max: usize) -> String {
    let total: usize = s.chars().map(char_width).sum();
    if total <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for c in s.chars() {
        let cw = char_width(c);
        // 末尾の `…` (幅 1) の分を残す。
        if w + cw > max - 1 {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('\u{2026}');
    out
}

/// 質問ピッカー領域を描画する (`render_picker` と同じ契約: 原点開始・最終行末で終わる)。
/// `items` は制御文字を可視化済みの表示文字列。`cols` は端末幅で、各行をこれ未満に収める。
#[allow(clippy::too_many_arguments)]
fn render_choices<W: Write>(
    out: &mut W,
    items: &[String],
    checked: &[bool],
    sel: usize,
    top: usize,
    view_h: usize,
    multiple: bool,
    cols: usize,
) {
    // 最終桁に書くと自動折り返しで行が増える端末があるので 1 桁余らせる。
    let width = cols.saturating_sub(1).max(1);
    let keys = if multiple {
        "\u{2191}\u{2193} Space=toggle Enter=confirm Esc=cancel"
    } else {
        "\u{2191}\u{2193} Enter=select Esc=cancel"
    };
    let hint = truncate_to_width(&format!("[{}/{}] ({keys})", sel + 1, items.len()), width);
    let _ = write!(out, "\x1b[2K\x1b[38;5;245m{hint}\x1b[0m");
    let end = (top + view_h).min(items.len());
    for (offset, item) in items[top..end].iter().enumerate() {
        let idx = top + offset;
        let cursor = if idx == sel { "> " } else { "  " };
        let mark = match (multiple, checked[idx]) {
            (true, true) => "[x] ",
            (true, false) => "[ ] ",
            (false, _) => "",
        };
        let line = truncate_to_width(&format!("{cursor}{mark}{item}"), width);
        let _ = write!(out, "\r\n\x1b[2K");
        if idx == sel {
            let _ = write!(out, "\x1b[7m{line}\x1b[0m");
        } else {
            let _ = write!(out, "{line}");
        }
    }
    let _ = out.flush();
}

/// 質問ピッカー本体。`show_picker` と同じく **main スレッドが fd0 を直接読む同期
/// ブロッキング関数** で、領域は `\n`×N で確保 → 原点へ戻る相対描画 (DECSTBM 不使用)、
/// 終了時に領域を消去して原点へ戻る。stdout 専用で PTY には書かない。
/// `sel` / `checked` は呼び出し側が保持する (自由入力の取消でピッカーへ戻ったとき復元)。
/// 戻り値: true = Enter で確定 / false = 取消。
fn show_choice_picker(
    items: &[String],
    multiple: bool,
    sel: &mut usize,
    checked: &mut [bool],
) -> bool {
    let (rows, cols) = terminal_size();
    let max_visible = (rows as usize).saturating_sub(2).max(1);
    let view_h = items.len().min(max_visible);
    let total_lines = view_h + 1; // ヒント行 + item 可視行

    let mut stdout = io::stdout();
    for _ in 0..total_lines {
        let _ = stdout.write_all(b"\n");
    }
    let _ = write!(stdout, "\x1b[{total_lines}A");
    let _ = stdout.flush();

    let mut top = 0usize;
    let mut src = StdinSource::new();
    let mut pasting = false;
    let mut first = true;
    let confirmed = loop {
        if *sel < top {
            top = *sel;
        } else if *sel >= top + view_h {
            top = *sel + 1 - view_h;
        }
        if !first {
            picker_move_to_origin(&mut stdout, total_lines);
        }
        first = false;
        render_choices(
            &mut stdout,
            items,
            checked,
            *sel,
            top,
            view_h,
            multiple,
            cols as usize,
        );
        // 次の有効キーまで読む。bracketed paste の本文は選択キーとして解釈しない
        // (貼り付けに含まれる改行 = Enter で意図しない回答を AI に送らないため。
        //  確認プロンプトと同じ扱い)。
        let tok = loop {
            let ev = input::next_event(&mut src);
            match ev.tok {
                Tok::PasteStart => pasting = true,
                Tok::PasteEnd => pasting = false,
                // 入力が閉じた (EOF) ら取消扱いで抜ける (無限ループ防止)。
                Tok::Eof => break Tok::Esc,
                _ if pasting => {}
                t => break t,
            }
        };
        match choice_step(*sel, items.len(), multiple, &tok) {
            ChoiceAction::Move(n) => *sel = n,
            ChoiceAction::Toggle(i) => checked[i] = !checked[i],
            ChoiceAction::Confirm => break true,
            ChoiceAction::Cancel => break false,
            ChoiceAction::Ignore => {}
        }
    };
    picker_move_to_origin(&mut stdout, total_lines);
    let _ = write!(stdout, "\x1b[0J");
    let _ = stdout.flush();
    confirmed
}

/// AI の選択式の質問 (`Question`) をユーザに尋ねる。`multiple` = false はラジオ (↑↓ +
/// Enter)、true はチェックボックス (Space で切り替え + Enter)。選択肢の末尾に
/// 「その他 (自由入力)」を自動で追加し、選ばれたら行エディタで自由文を受け取る
/// (取消・空入力ならピッカーへ戻る)。
///
/// **信頼の根幹**: ここは承認画面ではない。戻り値は「何を選んだか」だけで、呼び出し側
/// (`conversation`) はそれを AI への次の質問文にするだけ。コマンドは実行しない。
/// 選択肢は AI 由来の未信頼文字列なので制御文字を可視化して描く。
/// main スレッド同期 (入力スレッド parked 中に呼ぶ。`show_picker` / `show_command_editor`
/// と同じ前提)。
pub fn ask_question(question: &Question, display: &DisplayConfig) -> QuestionOutcome {
    let n = question.options.len();
    let mut items: Vec<String> = question
        .options
        .iter()
        .map(|o| visualize_control_line(o))
        .collect();
    items.push(QUESTION_OTHER_LABEL.to_string());
    let mut checked = vec![false; n + 1];
    let mut sel = 0usize;
    loop {
        if !show_choice_picker(&items, question.multiple, &mut sel, &mut checked) {
            return QuestionOutcome::Cancelled;
        }
        let other_chosen = if question.multiple {
            checked[n]
        } else {
            sel == n
        };
        let other = if other_chosen {
            let label = format!("{}answer>\x1b[0m ", "\x1b[38;5;141m");
            match show_line_editor(&label, "", display) {
                Some(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                // 取消 / 空入力 → 選択状態を保ったままピッカーへ戻る。
                _ => continue,
            }
        } else {
            None
        };
        let selected: Vec<usize> = if question.multiple {
            (0..n).filter(|&i| checked[i]).collect()
        } else if sel < n {
            vec![sel]
        } else {
            Vec::new()
        };
        return QuestionOutcome::Answered { selected, other };
    }
}

/// AI の質問文を表示する (AI 応答と同じ色、先頭に `? `)。ピッカーは描画後に消えるので、
/// 質問文はここで通常出力として残す (スクロールバックで経緯が追える)。
pub fn print_ai_question(question: &Question, display: &DisplayConfig) {
    let color = build_color_start(&display.ai_color);
    for (i, line) in question.text.lines().enumerate() {
        // AI 出力は未信頼。行内の制御文字を可視化してから描画する。
        let line = visualize_control_line(line);
        let head = if i == 0 { "? " } else { "  " };
        println!("{color}{head}{line}\x1b[K\x1b[0m");
    }
    io::stdout().flush().ok();
}

/// 質問への回答を、aishプロンプトのエコーと同じ見た目 (`[aish] ...`) で表示する
/// (= ユーザの発言として残す)。`answer` は表示用の短い文字列で、AI 由来の選択肢を
/// 含むため制御文字を可視化する。
pub fn print_question_answer(answer: &str, display: &DisplayConfig) {
    let label = format!(
        "{}{}\x1b[0m ",
        build_color_start(&display.prompt_color),
        display.prompt_label
    );
    for line in answer.lines() {
        let line = visualize_control_line(line);
        println!("{label}{line}\x1b[K\x1b[0m");
    }
    io::stdout().flush().ok();
}

/// パススルーモードで入力を読む。Ctrl+/でaishプロンプトを開く。
/// それ以外のキー入力はPTYに直送される。
pub fn passthrough_read(tx: &Sender<InputEvent>, input_bg: &str, aish_label: &str) {
    // rawモードはセッション全体で維持されているため、ここでは設定・復元しない
    passthrough_read_raw(tx, input_bg, aish_label);
    let _ = tx.send(InputEvent::PassthroughEnded);
}

/// キー入力を待たずに aishプロンプトを開く (`InputRequest::OpenMinibuffer` 用)。
/// パススルー中に Ctrl+/ を受けたときと同じ後始末 (`show_minibuffer` →
/// `PassthroughEnded`) なので、main loop 側は通常の Ctrl+/ と区別なく扱える。
pub fn open_minibuffer(tx: &Sender<InputEvent>, input_bg: &str, aish_label: &str) {
    let mut stdout = io::stdout();
    show_minibuffer(&mut stdout, tx, input_bg, aish_label);
    let _ = tx.send(InputEvent::PassthroughEnded);
}

/// ANSIエスケープを除去して可視幅（表示カラム数）を返す
fn visible_width(s: &str) -> usize {
    let stripped = strip_ansi_escapes::strip(s.as_bytes());
    std::str::from_utf8(&stripped)
        .unwrap_or("")
        .chars()
        .map(char_width)
        .sum()
}

/// 入力を可視行にレイアウトする。
/// 各要素は (start_char, end_char_exclusive, is_first_on_logical_line) を表す。
/// cursor_vline, cursor_vcol はカーソルの可視行インデックスと左端からのカラムオフセット。
// i は chars の index 兼 cursor 位置比較 (i == cursor_pos) / vlines 記録に使うので enumerate には置換しない。
#[allow(clippy::needless_range_loop)]
fn compute_visual_layout(
    chars: &[char],
    cursor_pos: usize,
    avail_first: usize,
    avail_cont: usize,
) -> (Vec<(usize, usize, bool)>, usize, usize) {
    let mut vlines: Vec<(usize, usize, bool)> = Vec::new();
    let mut cursor_vline = 0usize;
    let mut cursor_vcol = 0usize;
    let mut line_start = 0usize;
    let mut col_used = 0usize;
    let mut is_first = true;

    for i in 0..chars.len() {
        let c = chars[i];
        let avail = if is_first { avail_first } else { avail_cont };

        if c == '\n' {
            if i == cursor_pos {
                cursor_vline = vlines.len();
                cursor_vcol = col_used;
            }
            vlines.push((line_start, i, is_first));
            line_start = i + 1;
            col_used = 0;
            is_first = true;
            continue;
        }

        let w = char_width(c);
        if col_used > 0 && col_used + w > avail {
            vlines.push((line_start, i, is_first));
            line_start = i;
            col_used = 0;
            is_first = false;
        }

        if i == cursor_pos {
            cursor_vline = vlines.len();
            cursor_vcol = col_used;
        }
        col_used += w;
    }

    if cursor_pos >= chars.len() {
        cursor_vline = vlines.len();
        cursor_vcol = col_used;
    }
    vlines.push((line_start, chars.len(), is_first));

    (vlines, cursor_vline, cursor_vcol)
}

/// aishプロンプト（ミニバッファ）を現在の状態で再描画する。
/// 入力長に応じて縦方向に拡張する。伸長分の行は cursor を実画面最下行に置いた
/// LF の全画面 scroll で確保する (DECSTBM の scroll region は使わない)。
/// `out` はテストで `Vec<u8>` に差し替えるためジェネリック (実運用は stdout)。
#[allow(clippy::too_many_arguments)]
fn redraw_minibuffer<W: Write>(
    out: &mut W,
    term_rows: u16,
    term_cols: u16,
    max_rows: u16,
    label: &str,
    label_width: usize,
    input_bg: &str,
    chars: &[char],
    cursor_pos: usize,
    rows_used: &mut u16,
    reserved_rows: &mut u16,
    total_scrolled: &mut u16,
) {
    let total_cols = term_cols as usize;
    let avail_first = total_cols.saturating_sub(label_width).max(1);
    let indent_width = label_width;
    let avail_cont = total_cols.saturating_sub(indent_width).max(1);

    let (vlines, cvline, cvcol) = compute_visual_layout(chars, cursor_pos, avail_first, avail_cont);
    let total_vlines = vlines.len();
    let visible_count = total_vlines.min(max_rows as usize).max(1);

    // 総行数が max_rows を超える場合、カーソル行が見える位置までスクロール
    let scroll_top = if total_vlines > visible_count {
        let min_top = cvline.saturating_sub(visible_count - 1);
        let max_top = total_vlines - visible_count;
        min_top.min(max_top)
    } else {
        0
    };

    let new_rows_used = visible_count as u16;

    // 行数変化の処理（シュリンク時は不要行を消去、グロー時は全画面 scroll で行を確保）
    if new_rows_used != *rows_used {
        if new_rows_used < *rows_used {
            let clear_from = term_rows - *rows_used + 1;
            let clear_to = term_rows - new_rows_used;
            for r in clear_from..=clear_to {
                let _ = write!(out, "\x1b[{r};1H\x1b[2K");
            }
        } else if new_rows_used > *reserved_rows {
            // grow: cursor を実画面最下行に置いて \n を超過分だけ出し、全画面 scroll で
            // 伸長分の行を確保する。DECSTBM の scroll region は使わない: region が
            // 全画面でない間のスクロールは、上端から押し出された行を scrollback に
            // 保存せず破棄するのが xterm 系端末の標準挙動で、minibuffer が伸びるたびに
            // 画面の行が恒久消失していた。全画面 scroll なら通常のシェル出力と同じく
            // scrollback に退避される (下に改行追加される普通の見え方)。
            // (旧実装はさらに、初回 grow で region 未設定のまま cursor を
            // term_rows - rows_used 行 = bottom margin でない位置に置いていたため
            // LF がスクロールせず、直上の bash プロンプト行を再描画が上書きする
            // off-by-one もあった。cursor を term_rows に置く限り LF は必ず scroll する。)
            // was_at_bottom に関わらず常に scroll する: 画面上半分始まりでも minibuffer
            // は常に最下行起点で伸ばすため、scroll しないと直上の行を上書きしてしまう。
            // reserved_rows は scroll 確保済み行数の高水位マーク (shrink でも減らさない)。
            // shrink 済みの行は \x1b[2K クリア済みの空白なので、そこへの再 grow は
            // scroll 不要で再描画だけで足りる。scroll 量は total_scrolled に積算して
            // 終了時の cursor 復元に使う。stdout 専用、PTY には送らない。
            let delta = new_rows_used - *reserved_rows;
            let _ = write!(out, "\x1b[{term_rows};1H");
            for _ in 0..delta {
                #[allow(clippy::write_with_newline)]
                let _ = write!(out, "\n");
            }
            *total_scrolled = total_scrolled.saturating_add(delta);
            *reserved_rows = new_rows_used;
        }
        *rows_used = new_rows_used;
    }

    let start_row = term_rows - new_rows_used + 1;

    for disp in 0..visible_count {
        let vi = scroll_top + disp;
        let row = start_row + disp as u16;
        let (s, e, is_first_line) = vlines[vi];
        let _ = write!(out, "\x1b[{row};1H\x1b[0m\x1b[2K");
        if is_first_line {
            let _ = write!(out, "{label}");
        } else {
            // 継続行はラベル幅ぶん空白でインデント
            for _ in 0..indent_width {
                let _ = out.write_all(b" ");
            }
        }
        let _ = write!(out, "{input_bg}");
        let line_str: String = chars[s..e].iter().collect();
        let _ = out.write_all(line_str.as_bytes());
        let _ = write!(out, "\x1b[K");
    }

    let cursor_display_line = cvline - scroll_top;
    let cursor_row = start_row + cursor_display_line as u16;
    let prefix_w = if vlines[cvline].2 {
        label_width
    } else {
        indent_width
    };
    let cursor_col = prefix_w + cvcol + 1;
    let _ = write!(out, "\x1b[{cursor_row};{cursor_col}H");
    let _ = out.flush();
}

/// aishプロンプト用のマルチラインエディタ。
/// 矢印キー/Home/End/Delete/BSによる編集、履歴ナビゲーション、
/// 行エディタの用途差を表すオプション。minibuffer (AI プロンプト入力) と
/// 確認プロンプトの `e`=編集 (`show_command_editor`) で共通の `read_minibuffer_line`
/// を使い分ける。
struct LineEditOpts<'a> {
    /// 初期テキスト (プレフィル)。カーソルは末尾に置く。空文字なら空欄開始。
    initial: &'a str,
    /// ↑↓ でプロンプト履歴をナビゲートするか。編集モードでは false。
    use_history: bool,
    /// 入力が `exit` のみのときキャンセル扱いにするか。編集モードでは false
    /// (= `exit` コマンドへ編集して実行できるようにする)。
    exit_word_cancels: bool,
}

/// Enter 確定時のテキストを「送信するか (Some) / キャンセルするか (None)」に分類する
/// 純関数。`exit_word_cancels` が true かつ入力が `exit` のみのときだけ None。
/// 空文字は Some("") を返す (呼び出し側が「何もしない」と解釈する既存挙動を維持)。
fn classify_line_submit(text: &str, exit_word_cancels: bool) -> Option<String> {
    if exit_word_cancels && text.trim() == "exit" {
        None
    } else {
        Some(text.to_string())
    }
}

/// Alt+Enter / Shift+Enter (CSI u) による改行挿入をサポートする。
/// 入力長に応じて縦方向に拡張し、最大 max_rows 行まで表示する。
/// 戻り値は (入力テキスト, 最終的に占有した行数)。
#[allow(clippy::too_many_arguments)]
fn read_minibuffer_line(
    stdout: &mut io::Stdout,
    term_rows: u16,
    term_cols: u16,
    max_rows: u16,
    label: &str,
    label_width: usize,
    input_bg: &str,
    total_scrolled: &mut u16,
    opts: &LineEditOpts,
) -> (Option<String>, u16) {
    // 入力の framing は crate::input に集約済み。ここは Tok を編集操作に対応づける薄い層。
    let mut src = StdinSource::new();

    let mut chars: Vec<char> = opts.initial.chars().collect();
    let mut cursor_pos: usize = chars.len();
    let mut rows_used: u16 = 1;
    // scroll で確保済みの行数の高水位マーク。shrink しても減らさず、これを超える
    // grow のときだけ追加 scroll する (grow-shrink-grow で scroll を積み増さない)。
    let mut reserved_rows: u16 = 1;

    // 履歴ナビゲーション
    let hist_len = prompt_history().lock().map_or(0, |h| h.len());
    let mut hist_idx: usize = hist_len;
    let mut saved_input: Vec<char> = Vec::new();

    // bracketed paste 状態。PasteStart..PasteEnd の間は改行を送信ではなく挿入に回す。
    // prev_was_cr は CRLF (\r\n) を 1 つの \n に正規化するための直前 CR 追跡。
    let mut pasting = false;
    let mut prev_was_cr = false;

    redraw_minibuffer(
        stdout,
        term_rows,
        term_cols,
        max_rows,
        label,
        label_width,
        input_bg,
        &chars,
        cursor_pos,
        &mut rows_used,
        &mut reserved_rows,
        total_scrolled,
    );

    loop {
        let ev = input::next_event(&mut src);

        // bracketed paste 中: 改行は送信せずバッファに挿入 (複数行入力)。ペースト本文中の
        // 制御シーケンスで誤って cancel/submit しないよう、PasteEnd / Enter / Char 以外は無視。
        if pasting {
            match ev.tok {
                Tok::PasteEnd => {
                    pasting = false;
                    prev_was_cr = false;
                }
                Tok::Enter => {
                    // CRLF (\r\n) は 1 つの \n に正規化。\r 直後の \n はスキップする。
                    if ev.raw == *b"\n" && prev_was_cr {
                        prev_was_cr = false;
                    } else {
                        chars.insert(cursor_pos, '\n');
                        cursor_pos += 1;
                        prev_was_cr = ev.raw == *b"\r";
                    }
                }
                Tok::Char(c) => {
                    chars.insert(cursor_pos, c);
                    cursor_pos += 1;
                    prev_was_cr = false;
                }
                _ => {
                    prev_was_cr = false;
                }
            }
            redraw_minibuffer(
                stdout,
                term_rows,
                term_cols,
                max_rows,
                label,
                label_width,
                input_bg,
                &chars,
                cursor_pos,
                &mut rows_used,
                &mut reserved_rows,
                total_scrolled,
            );
            continue;
        }

        match ev.tok {
            // EOF: 入力があれば確定、無ければキャンセル
            Tok::Eof => {
                let text = if chars.is_empty() {
                    None
                } else {
                    Some(chars.iter().collect())
                };
                return (text, rows_used);
            }
            // Enter: 確定 (minibuffer では "exit" のみキャンセル扱い。編集モードでは
            // exit_word_cancels=false なので "exit" もそのまま確定する)
            Tok::Enter => {
                let s: String = chars.iter().collect();
                return (classify_line_submit(&s, opts.exit_word_cancels), rows_used);
            }
            // bracketed paste 開始: 以降 PasteEnd まで改行は送信せず挿入扱い (複数行入力)
            Tok::PasteStart => pasting = true,
            // Alt+Enter / 修飾 Enter (CSI u): 改行を挿入
            Tok::AltEnter | Tok::ModEnter => {
                chars.insert(cursor_pos, '\n');
                cursor_pos += 1;
            }
            Tok::Backspace => {
                if cursor_pos > 0 {
                    cursor_pos -= 1;
                    chars.remove(cursor_pos);
                }
            }
            // Ctrl+/ (0x1f) / Ctrl+C (0x03) / 単独 ESC: キャンセル
            Tok::Ctrl(0x1f) | Tok::Ctrl(0x03) | Tok::Esc => return (None, rows_used),
            // Ctrl+D (0x04): 空ならキャンセル、そうでなければ前方削除
            Tok::Ctrl(0x04) => {
                if chars.is_empty() {
                    return (None, rows_used);
                }
                if cursor_pos < chars.len() {
                    chars.remove(cursor_pos);
                }
            }
            Tok::Ctrl(0x01) => cursor_pos = 0, // Ctrl+A: 行頭
            Tok::Ctrl(0x05) => cursor_pos = chars.len(), // Ctrl+E: 行末
            Tok::Ctrl(0x02) => cursor_pos = cursor_pos.saturating_sub(1), // Ctrl+B: 左
            Tok::Ctrl(0x06) => {
                // Ctrl+F: 右
                if cursor_pos < chars.len() {
                    cursor_pos += 1;
                }
            }
            Tok::Ctrl(0x15) => {
                // Ctrl+U: 行頭まで削除
                chars.drain(..cursor_pos);
                cursor_pos = 0;
            }
            Tok::Ctrl(0x0b) => chars.truncate(cursor_pos), // Ctrl+K: 行末まで削除
            Tok::Ctrl(0x17) => {
                // Ctrl+W: 直前の単語を削除
                let mut end = cursor_pos;
                while end > 0 && chars[end - 1] == ' ' {
                    end -= 1;
                }
                while end > 0 && chars[end - 1] != ' ' {
                    end -= 1;
                }
                chars.drain(end..cursor_pos);
                cursor_pos = end;
            }
            Tok::Left => cursor_pos = cursor_pos.saturating_sub(1),
            Tok::Right => {
                if cursor_pos < chars.len() {
                    cursor_pos += 1;
                }
            }
            Tok::Home => cursor_pos = 0,
            Tok::End => cursor_pos = chars.len(),
            Tok::Delete => {
                if cursor_pos < chars.len() {
                    chars.remove(cursor_pos);
                }
            }
            // 履歴ナビゲーション (Up = 過去へ / Down = 新しい方へ)。編集モード
            // (use_history=false) では ↑↓ を無視する (元コマンドの編集に履歴は無関係)。
            Tok::Up | Tok::Down if opts.use_history => {
                let is_up = matches!(ev.tok, Tok::Up);
                if let Ok(history) = prompt_history().lock() {
                    let new_idx = if is_up {
                        hist_idx.saturating_sub(1)
                    } else if hist_idx < hist_len {
                        hist_idx + 1
                    } else {
                        hist_idx
                    };
                    if new_idx != hist_idx {
                        if hist_idx == hist_len {
                            saved_input = chars.clone();
                        }
                        hist_idx = new_idx;
                        chars = if hist_idx < hist_len {
                            history[hist_idx].chars().collect()
                        } else {
                            saved_input.clone()
                        };
                        cursor_pos = chars.len();
                    }
                }
            }
            // 通常文字: カーソル位置に挿入
            Tok::Char(c) => {
                chars.insert(cursor_pos, c);
                cursor_pos += 1;
            }
            // その他 (未知のエスケープ・フォーカス・Tab 等の制御文字・生バイト) は無視
            _ => {}
        }

        redraw_minibuffer(
            stdout,
            term_rows,
            term_cols,
            max_rows,
            label,
            label_width,
            input_bg,
            &chars,
            cursor_pos,
            &mut rows_used,
            &mut reserved_rows,
            total_scrolled,
        );
    }
}

/// aishプロンプトを画面最下部に表示し、ユーザ入力を受け付ける。
/// 入力確定後に表示を消して cursor を復元し、InputEventを送信する。
/// 入力が長いとき縦方向に拡張する (伸長は全画面 scroll で確保。表示中に
/// DECSTBM は設定せず、終了時の `\x1b[r` は防御的リセットのみ)。
fn show_minibuffer(
    stdout: &mut io::Stdout,
    tx: &Sender<InputEvent>,
    input_bg: &str,
    aish_label: &str,
) {
    MINIBUFFER_ACTIVE.store(true, Ordering::Relaxed);
    let (rows, cols) = terminal_size();
    let label_width = visible_width(aish_label);
    // 最大ミニバッファ行数: 端末高さの半分、かつ1以上
    let max_rows = (rows / 2).max(1);

    // 現在の cursor 位置を取得して、画面下端かどうかを動的判定する。
    // Windows は Console API (`term::cursor_position`) を優先する: DSR は応答が
    // stdin 経由で届くため、win32-input-mode 環境で応答の断片が minibuffer 入力に
    // 混入したりタイムアウトで fallback に落ちたりする (fallback だと conpty_sync の
    // anchor が不正確になり再同期が効かない)。Unix は従来どおり DSR (\x1b[6n)。
    // どちらも取れない端末では was_at_bottom = false の安全側 fallback (= 入口 \n を
    // 出さない / 終了時 cursor を rows 行目に置く)。
    let (saved_row, saved_col) = crate::term::cursor_position()
        .or_else(|| crate::term::query_cursor_position_dsr(stdout))
        .unwrap_or((rows, 1));
    let was_at_bottom = saved_row >= rows;

    // Windows ConPTY 再同期用の anchor (SPEC § 15.8): この瞬間は直前まで PTY 出力を
    // 無加工表示していたため、実 cursor == ConPTY の内部 cursor。ここから先の
    // aish 直接描画 (minibuffer / AI 応答 / Exec? 確認) で生じる行ズレを、
    // conpty_sync::resync がこの位置を基準に合わせ直す (Unix では未使用)。
    crate::conpty_sync::set_anchor(saved_row, saved_col);

    // 画面下端のときだけ scroll 退避で空き行を確保。stdout 専用 LF: PTY には送らない。
    // 画面上半分のときは何もしない (上端を削らない)。
    // total_scrolled で minibuffer 表示中に積算した scroll 量を追跡し、終了時の
    // cursor 復元に使う (入口 scroll + grow scroll の合計)。
    let mut total_scrolled: u16 = 0;
    if was_at_bottom {
        #[allow(clippy::write_with_newline)]
        let _ = write!(stdout, "\n");
        let _ = stdout.flush();
        total_scrolled = 1;
    }

    let (result, rows_used) = read_minibuffer_line(
        stdout,
        rows,
        cols,
        max_rows,
        aish_label,
        label_width,
        input_bg,
        &mut total_scrolled,
        &LineEditOpts {
            initial: "",
            use_history: true,
            exit_word_cancels: true,
        },
    );

    // DECSTBM を防御的にフルリセット (minibuffer 自身は region を設定しないが
    // 念のため 1..rows に戻す)、ミニバッファが使用した追加行をクリア
    let _ = write!(stdout, "\x1b[0m\x1b[r");
    if rows_used > 1 {
        let clear_from = rows - rows_used + 1;
        let clear_to = rows;
        for r in clear_from..=clear_to {
            let _ = write!(stdout, "\x1b[{r};1H\x1b[2K");
        }
    } else if rows_used == 1 {
        // 1 行ミニバッファでも最終行に入力跡が残っているのでクリア
        let _ = write!(stdout, "\x1b[{rows};1H\x1b[2K");
    }
    // cursor を絶対座標で復元。total_scrolled は入口 scroll + grow scroll の合計
    // (どちらも全画面 scroll なので「実際に画面が上へ動いた行数」と常に一致する) で、
    // bash 入力欄がその行数ぶん上に動いているので保存位置から引く。
    // 画面下端起点 / 上半分起点いずれも同じロジックで扱える。
    // saved_row が小さい (clear 直後等) のに grow が多いと saturating_sub の clamp で
    // プロンプト行自体が scrollback へ逃げるが、内容は失われず bash の次のプロンプト
    // 再描画で回復する既知の劣化モード。
    let restored_row = saved_row.saturating_sub(total_scrolled).max(1);
    let _ = write!(stdout, "\x1b[{restored_row};{saved_col}H");
    let _ = stdout.flush();
    MINIBUFFER_ACTIVE.store(false, Ordering::Relaxed);

    match result {
        Some(text) if text.trim().is_empty() => {
            // 空 Enter → "continue" とみなして AI に問い合わせる (ユーザ要望 2026-11)。
            // 空入力なので ↑↓ プロンプト履歴には追加しない (下の Some(text) アームと
            // 違う点)。エコーだけ出して通常の AiPrompt と同じ経路で送る。
            let continue_text = String::from("continue");
            let _ = writeln!(stdout);
            let _ = write!(stdout, "{aish_label}{continue_text}\x1b[K\x1b[0m");
            let _ = writeln!(stdout);
            let _ = stdout.flush();
            let _ = tx.send(InputEvent::AiPrompt(continue_text));
        }
        Some(text) => {
            // 履歴に追加（重複は追加しない）。新規エントリなら永続ファイルにも追記する。
            // ファイル IO は mutex を保持したまま行わないよう、lock の外へ出す。
            let is_new = if let Ok(mut history) = prompt_history().lock() {
                if history.last() != Some(&text) {
                    history.push(text.clone());
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if is_new {
                crate::history::append(&text);
            }
            // スクロールエリアにプロンプト内容をエコー表示
            // 複数行入力は各論理行の先頭に [aish] ラベルを付ける
            let _ = writeln!(stdout);
            for (i, line) in text.split('\n').enumerate() {
                if i > 0 {
                    let _ = writeln!(stdout);
                }
                let _ = write!(stdout, "{aish_label}{line}\x1b[K\x1b[0m");
            }
            let _ = writeln!(stdout);
            let _ = stdout.flush();
            // bash の打ちかけ入力消去 (Ctrl+A + Ctrl+K) はここでは送らない。
            // 初回コマンド承認の直前 (confirm_and_execute) と AI 対話終了時
            // (run() 末尾の refresh_prompt) で送られるので、ここで重ねて送らない。
            // (= AI に質問した経路では対話終了時に打ちかけは消える。空 Enter も
            //  "continue" として AI へ問い合わせる経路なので同様に消える。)
            let _ = tx.send(InputEvent::AiPrompt(text));
        }
        None => {
            // キャンセル (ESC/Ctrl+C/Ctrl+//exit/空 Ctrl+D) → main loop に通知し、
            // AI 対話終了 / slash command と同じ refresh_prompt でシェルプロンプトを
            // 再表示させる。ここでは stdout に `\n` を出さない: refresh_prompt が PTY に
            // 送る改行で bash 自身が新プロンプトを改行付きで描くため (二重の空行防止)。
            // カーソルは上で saved 位置 (= bash readline の認識位置) に復元済みなので、
            // refresh_prompt の行消去 redisplay + 改行が正しい位置に当たる。
            // (refresh_prompt は打ちかけを消すので、打ちかけがあった場合は失われるが
            //  未承認コマンドの実行はしない。打ちかけ温存より「クリーンなプロンプト
            //  再表示」を優先する仕様。)
            let _ = tx.send(InputEvent::MinibufferCancelled);
        }
    }
}

/// 確認プロンプトの `e`=編集用エディタ。AI 提案コマンド (`initial`) をプレフィルした
/// 行エディタを画面最下部に開き、編集後の文字列を返す。
///
/// `show_picker` (§ 15.12) と同じく **main スレッドが fd0 を直接読む同期ブロッキング
/// 関数**。`confirm_and_execute` から呼ばれ、その時点で入力スレッドは `Confirm` 送信後に
/// parked しているため fd0 の同時読みは起きない。stdout 専用で PTY には書かない。
///
/// `show_minibuffer` と違い **`conpty_sync::set_anchor` を呼ばない** (確認プロンプト
/// 描画時点で実 cursor ≠ ConPTY 内部 cursor のため anchor 破壊になる) / `MINIBUFFER_ACTIVE`
/// を立てない (main スレッドが drain 中でない) / 履歴に push しない / `"exit"` キャンセル
/// 特例なし。確定テキストの echo もしない (承認は呼び出し側が confirm prompt を再表示して
/// 取り直すため。§ 15.15)。
///
/// 戻り値: `Some(編集後文字列)` = Enter 確定 / `None` = 取消 (ESC/Ctrl+C/Ctrl+//空 Ctrl+D)。
pub fn show_command_editor(initial: &str, display: &DisplayConfig) -> Option<String> {
    // ブランド色 (紫 141)。危険度色の橙 208 と被らせない。
    show_line_editor("\x1b[38;5;141medit>\x1b[0m ", initial, display)
}

/// `show_command_editor` (確認プロンプトの e=編集) と質問の自由入力 (`ask_question` の
/// 「その他」) が共用する行エディタ本体。前提・制約は `show_command_editor` の doc と同じ
/// (main スレッド同期 / anchor を記録しない / `MINIBUFFER_ACTIVE` を立てない / 履歴に
/// push しない / `"exit"` 特例なし / echo しない)。違いはラベルと初期テキストだけ。
fn show_line_editor(label: &str, initial: &str, display: &DisplayConfig) -> Option<String> {
    let mut stdout = io::stdout();
    let input_bg = &display.input_color;
    let label_width = visible_width(label);
    let (rows, cols) = terminal_size();
    let max_rows = (rows / 2).max(1);

    // cursor 位置の取得は show_minibuffer と同一パターン (Windows は Console API 優先、
    // Unix は DSR、取れなければ安全側 fallback)。ただし anchor は記録しない。
    let (saved_row, saved_col) = crate::term::cursor_position()
        .or_else(|| crate::term::query_cursor_position_dsr(&mut stdout))
        .unwrap_or((rows, 1));
    let was_at_bottom = saved_row >= rows;

    let mut total_scrolled: u16 = 0;
    if was_at_bottom {
        #[allow(clippy::write_with_newline)]
        let _ = write!(stdout, "\n");
        let _ = stdout.flush();
        total_scrolled = 1;
    }

    let (result, rows_used) = read_minibuffer_line(
        &mut stdout,
        rows,
        cols,
        max_rows,
        label,
        label_width,
        input_bg,
        &mut total_scrolled,
        &LineEditOpts {
            initial,
            use_history: false,
            exit_word_cancels: false,
        },
    );

    // エディタ領域を消去して cursor を絶対座標で復元 (show_minibuffer と同一)。
    let _ = write!(stdout, "\x1b[0m\x1b[r");
    if rows_used > 1 {
        let clear_from = rows - rows_used + 1;
        for r in clear_from..=rows {
            let _ = write!(stdout, "\x1b[{r};1H\x1b[2K");
        }
    } else {
        let _ = write!(stdout, "\x1b[{rows};1H\x1b[2K");
    }
    let restored_row = saved_row.saturating_sub(total_scrolled).max(1);
    let _ = write!(stdout, "\x1b[{restored_row};{saved_col}H");
    let _ = stdout.flush();

    result
}

/// パススルーモードのrawキー入力処理。
/// Ctrl+/ でaishプロンプトを開き、それ以外は **元バイト列をそのまま** PTYに直送する。
/// 入力の framing (ESC/CSI/SS3/UTF-8) は crate::input に集約済み。透明性の根幹として
/// `InEvent.raw` を無加工で転送し、`Char` の再エンコードはしない (invalid UTF-8 /
/// Alt+非ASCII / paste / マウスシーケンスで壊れるため)。フォーカスイベントのみ破棄する。
fn passthrough_read_raw(tx: &Sender<InputEvent>, input_bg: &str, aish_label: &str) {
    let mut src = StdinSource::new();
    let mut stdout = io::stdout();

    loop {
        let ev = input::next_event(&mut src);
        match ev.tok {
            Tok::Eof => return,
            // Ctrl+/ → aishプロンプトを開く
            Tok::Ctrl(0x1f) => {
                show_minibuffer(&mut stdout, tx, input_bg, aish_label);
                return;
            }
            // フォーカスイベント (ESC[I / ESC[O) は破棄 (従来どおり TUI に流さない)。
            // win32-input-mode の修飾キー単体イベントも破棄: 転送すると Ctrl+/ エントリ時に
            // down だけが PTY へ届き、子シェルが「Ctrl 押しっぱなし」になる (Tok::Win32Modifier)。
            Tok::FocusIn | Tok::FocusOut | Tok::Win32Modifier => {}
            // それ以外は元バイト列をそのまま PTY へ (Ctrl+C / Enter / 矢印 / 文字すべて raw)
            _ => {
                let _ = tx.send(InputEvent::PtyData(ev.raw));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn risk_color_maps_all_variants() {
        assert!(risk_color(Risk::Green).contains("38;5;108"));
        assert!(risk_color(Risk::Yellow).contains("38;5;178"));
        assert!(risk_color(Risk::Orange).contains("38;5;208"));
        assert!(risk_color(Risk::Red).contains("38;5;196"));
    }

    #[test]
    fn confirm_prompt_colors_command_by_risk() {
        // 単一行: コマンドは危険度色 (Red=196)、ラベル/ブラケットは confirm_color を維持。
        let v = VettedCommand::vet("rm -rf /var/log/app").unwrap();
        let s = build_confirm_prompt(&v, 1, 1, Some(Risk::Red), "CONF", false, false);
        assert!(s.contains("rm -rf /var/log/app")); // コマンドバイトはそのまま
        assert!(s.contains("38;5;196")); // コマンドは Red 色
        assert!(s.contains("CONF")); // Exec? ラベルと [options] ブラケットは confirm_color を維持
        assert!(s.contains("[y/n/e]")); // 最後のコマンド (index==total)
    }

    #[test]
    fn choice_step_navigation_and_keys() {
        // 移動は端で止まる (picker_step と同じ)。
        assert_eq!(choice_step(0, 3, false, &Tok::Up), ChoiceAction::Move(0));
        assert_eq!(choice_step(2, 3, false, &Tok::Down), ChoiceAction::Move(2));
        assert_eq!(choice_step(1, 3, true, &Tok::Down), ChoiceAction::Move(2));
        assert_eq!(choice_step(2, 3, true, &Tok::Home), ChoiceAction::Move(0));
        assert_eq!(choice_step(0, 3, true, &Tok::End), ChoiceAction::Move(2));
        // Enter = 確定 (単一・複数とも)。
        assert_eq!(choice_step(1, 3, false, &Tok::Enter), ChoiceAction::Confirm);
        assert_eq!(choice_step(1, 3, true, &Tok::Enter), ChoiceAction::Confirm);
        // Space = 複数選択だけチェック切り替え。単一選択では無視 (確定させない)。
        assert_eq!(
            choice_step(1, 3, true, &Tok::Char(' ')),
            ChoiceAction::Toggle(1)
        );
        assert_eq!(
            choice_step(1, 3, true, &Tok::Char('\u{3000}')),
            ChoiceAction::Toggle(1)
        );
        assert_eq!(
            choice_step(1, 3, false, &Tok::Char(' ')),
            ChoiceAction::Ignore
        );
        // 取消。
        for t in [Tok::Esc, Tok::Ctrl(0x03), Tok::Ctrl(0x04)] {
            assert_eq!(choice_step(1, 3, true, &t), ChoiceAction::Cancel);
        }
        // その他の文字は無視 (y 等で確定しない = 承認画面ではない)。
        assert_eq!(
            choice_step(1, 3, true, &Tok::Char('y')),
            ChoiceAction::Ignore
        );
    }

    #[test]
    fn truncate_to_width_fits_one_row() {
        assert_eq!(truncate_to_width("abc", 10), "abc");
        assert_eq!(truncate_to_width("abcdef", 6), "abcdef");
        assert_eq!(truncate_to_width("abcdefg", 6), "abcde\u{2026}");
        // 全角は幅 2。途中で割らずに収まる所で切る。
        assert_eq!(truncate_to_width("日本語テキスト", 7), "日本語\u{2026}");
        assert_eq!(truncate_to_width("日本語", 6), "日本語");
        assert_eq!(truncate_to_width("abc", 0), "");
        assert_eq!(truncate_to_width("abc", 1), "\u{2026}");
    }

    #[test]
    fn render_choices_marks_and_never_wraps() {
        let items: Vec<String> = vec![
            "nginx".to_string(),
            "とても長い選択肢の説明文がここに入ります".to_string(),
            "Other (type your answer)".to_string(),
        ];
        // 複数選択: チェック状態とカーソル行 (反転) が出る。
        let mut out: Vec<u8> = Vec::new();
        render_choices(&mut out, &items, &[true, false, false], 1, 0, 3, true, 20);
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("  [x] nginx"));
        assert!(s.contains("\x1b[7m> [ ] "));
        assert!(s.contains("Space=toggle") || s.contains('\u{2026}'));
        // どの行も端末幅未満 (折り返さない = 相対描画が崩れない)。
        for row in s.split("\r\n") {
            let plain = strip_ansi_escapes::strip(row.as_bytes());
            let w: usize = std::str::from_utf8(&plain)
                .unwrap()
                .chars()
                .map(char_width)
                .sum();
            assert!(w < 20, "row too wide ({w}): {row:?}");
        }
        // 末尾改行を出さない (予約領域を超える scroll を起こさない)。
        assert!(!s.ends_with('\n'));
        // 単一選択: チェックボックスは出ない。
        let mut out: Vec<u8> = Vec::new();
        render_choices(&mut out, &items, &[false; 3], 0, 0, 3, false, 80);
        let s = String::from_utf8(out).unwrap();
        assert!(!s.contains("[ ]") && !s.contains("[x]"));
        assert!(s.contains("\x1b[7m> nginx"));
        assert!(s.contains("Enter=select"));
    }

    #[test]
    fn enter_runs_all_only_with_remaining_and_no_skip() {
        // 残あり かつ 未スキップ のときだけ Enter=All。
        assert!(enter_runs_all(1, 3, false));
        assert!(enter_runs_all(2, 3, false));
        // 最後 / 単一は Enter=Yes。
        assert!(!enter_runs_all(3, 3, false));
        assert!(!enter_runs_all(1, 1, false));
        // 一度でもスキップしたら、残コマンドがあっても Enter=Yes (一括承認の保険)。
        assert!(!enter_runs_all(2, 3, true));
        assert!(!enter_runs_all(3, 3, true));
    }

    #[test]
    fn confirm_prompt_after_skip_demotes_all_to_lowercase() {
        // スキップ後 (enter_all=false かつ残あり): A は小文字 (デフォルトではない) にし、
        // 説明行も Enter=run / a=run all に切り替える。q は残コマンドがあるので残す。
        let v = VettedCommand::vet("ls -la").unwrap();
        let s = build_confirm_prompt(&v, 2, 3, Some(Risk::Green), "CONF", true, false);
        assert!(s.contains("[y/n/a/q/e]"));
        assert!(!s.contains("[y/n/A/q/e]"));
        assert!(s.contains("Enter=run  a=run all  n=skip  q=abort  e=edit"));
        assert!(!s.contains("Enter=run all"));
    }

    #[test]
    fn confirm_prompt_green_and_options_bracket() {
        let v = VettedCommand::vet("ls -la").unwrap();
        let s = build_confirm_prompt(&v, 1, 3, Some(Risk::Green), "CONF", false, true);
        assert!(s.contains("ls -la"));
        assert!(s.contains("38;5;108")); // Green
        assert!(s.contains("[y/n/A/q/e]")); // 残コマンドあり: デフォルト All (A 大文字)、e は末尾
    }

    #[test]
    fn confirm_prompt_none_risk_falls_back_to_confirm_color() {
        // risk なし → 従来の confirm_color を使う (後方安全)。
        let v = VettedCommand::vet("uptime").unwrap();
        let s = build_confirm_prompt(&v, 1, 1, None, "CONFCOLOR", false, false);
        assert!(s.contains("CONFCOLOR"));
        assert!(s.contains("uptime"));
    }

    #[test]
    fn confirm_prompt_command_bytes_verbatim_multiline() {
        // 複数行コマンドの全行が結果に含まれる (隠れ行なし = 信頼境界)。
        let v = VettedCommand::vet("cat <<'EOF'\nhello\nEOF").unwrap();
        let s = build_confirm_prompt(&v, 1, 1, Some(Risk::Yellow), "CONF", false, false);
        assert!(s.contains("cat <<'EOF'"));
        assert!(s.contains("hello"));
        assert!(s.contains("EOF"));
        assert!(s.contains("38;5;178")); // Yellow でコマンド行が色付く
    }

    #[test]
    fn confirm_prompt_help_line_shown_only_when_requested() {
        let v = VettedCommand::vet("ls -la").unwrap();
        // 残コマンドあり + show_help=true: ヘルプ行が Exec? より前に出て Enter=run all / q を含む。
        let with_help = build_confirm_prompt(&v, 1, 3, Some(Risk::Green), "CONF", true, true);
        let help_pos = with_help.find("Enter=run").expect("help line present");
        let exec_pos = with_help.find("Exec?").expect("Exec? present");
        assert!(help_pos < exec_pos); // ヘルプはプロンプトの上
        assert!(with_help.contains("Enter=run all")); // 残あり = Enter で残り全部
        assert!(with_help.contains("Space=run")); // Space でこのコマンド 1 件
        assert!(with_help.contains("q=abort"));
        assert!(with_help.contains("e=edit"));
        // show_help=false ならヘルプ行は出ない。
        let without_help = build_confirm_prompt(&v, 1, 3, Some(Risk::Green), "CONF", false, true);
        assert!(!without_help.contains("Enter=run"));
        // 最後/単一コマンドのヘルプは run all / q を含まない (e は含む)。Enter=run (1 件)。
        let last = build_confirm_prompt(&v, 1, 1, Some(Risk::Green), "CONF", true, false);
        assert!(last.contains("Enter=run"));
        assert!(last.contains("e=edit"));
        assert!(!last.contains("run all"));
        assert!(!last.contains("q=abort"));
    }

    #[test]
    fn picker_step_navigation() {
        use crate::input::Tok;
        // ↑↓ はクランプ (wrap しない)。
        assert_eq!(picker_step(0, 3, &Tok::Up), PickerAction::Move(0));
        assert_eq!(picker_step(1, 3, &Tok::Up), PickerAction::Move(0));
        assert_eq!(picker_step(2, 3, &Tok::Down), PickerAction::Move(2));
        assert_eq!(picker_step(1, 3, &Tok::Down), PickerAction::Move(2));
        // Home / End。
        assert_eq!(picker_step(2, 3, &Tok::Home), PickerAction::Move(0));
        assert_eq!(picker_step(0, 3, &Tok::End), PickerAction::Move(2));
        // Enter = 現在選択を確定。
        assert_eq!(picker_step(1, 3, &Tok::Enter), PickerAction::Select(1));
        // Esc / Ctrl+C / Ctrl+D = 取消。
        assert_eq!(picker_step(1, 3, &Tok::Esc), PickerAction::Cancel);
        assert_eq!(picker_step(1, 3, &Tok::Ctrl(0x03)), PickerAction::Cancel);
        assert_eq!(picker_step(1, 3, &Tok::Ctrl(0x04)), PickerAction::Cancel);
        // その他 (文字 / 矢印以外) は無視。
        assert_eq!(picker_step(1, 3, &Tok::Char('x')), PickerAction::Ignore);
    }

    #[test]
    fn visualize_control_line_cr() {
        assert_eq!(visualize_control_line("a\rb"), "a^Mb");
    }

    #[test]
    fn backend_label_omits_none_fields() {
        let k = BackendKind::Claude;
        // 両方あり: backend/model/effort。
        assert_eq!(
            format_backend_label(k, Some("fable-5.1"), Some("high")),
            "claude/fable-5.1/high"
        );
        // model のみ。
        assert_eq!(
            format_backend_label(k, Some("fable-5.1"), None),
            "claude/fable-5.1"
        );
        // effort のみ (model 未指定でも欄を詰めて連結)。
        assert_eq!(format_backend_label(k, None, Some("high")), "claude/high");
        // 両方なし = backend 名のみ。
        assert_eq!(format_backend_label(k, None, None), "claude");
    }

    #[test]
    fn visualize_control_line_esc_sequence() {
        // `\x1b[2K` (行クリア) は `^[[2K` として丸見えになり、画面偽装に使えない。
        assert_eq!(visualize_control_line("\x1b[2K"), "^[[2K");
    }

    #[test]
    fn visualize_control_line_nul_tab_del() {
        assert_eq!(visualize_control_line("\0\t\x7f"), "^@^I^?");
    }

    #[test]
    fn visualize_control_line_keeps_printable() {
        assert_eq!(visualize_control_line("ls -la /tmp"), "ls -la /tmp");
        // マルチバイト印字文字は素通し。
        assert_eq!(visualize_control_line("日本語"), "日本語");
    }

    #[test]
    fn visualize_command_segment_keeps_tab_literal() {
        // コマンド表示用は TAB を字下げとして literal で残す (vet が許可する集合に合わせる)。
        assert_eq!(visualize_command_segment("\techo hi"), "\techo hi");
    }

    #[test]
    fn visualize_command_segment_carets_other_controls() {
        // TAB 以外の制御文字 (CR/ESC/NUL/DEL) は偽装防止のため caret 化する。
        assert_eq!(visualize_command_segment("a\rb"), "a^Mb");
        assert_eq!(visualize_command_segment("\x1b[2K"), "^[[2K");
        assert_eq!(visualize_command_segment("\0\x7f"), "^@^?");
        // `\n` は呼び出し側が分割済みの前提だが、来たら `^J` に潰す (隠れ行を作らせない)。
        assert_eq!(visualize_command_segment("a\nb"), "a^Jb");
    }

    #[test]
    fn match_confirm_ascii() {
        assert_eq!(match_confirm_char('y'), Some(ConfirmChoice::Yes));
        assert_eq!(match_confirm_char('Y'), Some(ConfirmChoice::Yes));
        assert_eq!(match_confirm_char('n'), Some(ConfirmChoice::No));
        assert_eq!(match_confirm_char('N'), Some(ConfirmChoice::No));
        assert_eq!(match_confirm_char('a'), Some(ConfirmChoice::All));
        assert_eq!(match_confirm_char('A'), Some(ConfirmChoice::All));
        assert_eq!(match_confirm_char('q'), Some(ConfirmChoice::Quit));
        assert_eq!(match_confirm_char('Q'), Some(ConfirmChoice::Quit));
    }

    #[test]
    fn match_confirm_enter_and_space_handled_elsewhere() {
        // Enter / Space は残コマンド有無で意味が変わるため match_confirm_char では
        // 扱わない (read_confirm_key_impl の Tok::Enter / Space 分岐で判定)。
        assert_eq!(match_confirm_char('\n'), None);
        assert_eq!(match_confirm_char('\r'), None);
        assert_eq!(match_confirm_char(' '), None);
    }

    #[test]
    fn match_confirm_fullwidth_lowercase() {
        // IME 全角小文字 (英数モードや半角→全角変換時の自然な結果)
        assert_eq!(match_confirm_char('ｙ'), Some(ConfirmChoice::Yes));
        assert_eq!(match_confirm_char('ｎ'), Some(ConfirmChoice::No));
        assert_eq!(match_confirm_char('ａ'), Some(ConfirmChoice::All));
        assert_eq!(match_confirm_char('ｑ'), Some(ConfirmChoice::Quit));
    }

    #[test]
    fn match_confirm_fullwidth_uppercase() {
        assert_eq!(match_confirm_char('Ｙ'), Some(ConfirmChoice::Yes));
        assert_eq!(match_confirm_char('Ｎ'), Some(ConfirmChoice::No));
        assert_eq!(match_confirm_char('Ａ'), Some(ConfirmChoice::All));
        assert_eq!(match_confirm_char('Ｑ'), Some(ConfirmChoice::Quit));
    }

    #[test]
    fn match_confirm_hiragana_natural_ime() {
        // ひらがなモードで "a" → あ, "n" を確定 → ん となる自然な IME 出力
        assert_eq!(match_confirm_char('あ'), Some(ConfirmChoice::All));
        assert_eq!(match_confirm_char('ん'), Some(ConfirmChoice::No));
    }

    #[test]
    fn match_confirm_unknown_returns_none() {
        assert_eq!(match_confirm_char('x'), None);
        assert_eq!(match_confirm_char('1'), None);
        assert_eq!(match_confirm_char('あ'), Some(ConfirmChoice::All)); // sanity
        assert_eq!(match_confirm_char('い'), None);
        assert_eq!(match_confirm_char('や'), None); // "ya" は受け付けない
        assert_eq!(match_confirm_char('な'), None); // "na" も受け付けない
    }

    #[test]
    fn match_confirm_edit_key() {
        // e = このコマンドを編集してから再確認 (§ 15.15)。ASCII / 全角 / ひらがな「え」。
        assert_eq!(match_confirm_char('e'), Some(ConfirmChoice::Edit));
        assert_eq!(match_confirm_char('E'), Some(ConfirmChoice::Edit));
        assert_eq!(match_confirm_char('ｅ'), Some(ConfirmChoice::Edit));
        assert_eq!(match_confirm_char('Ｅ'), Some(ConfirmChoice::Edit));
        assert_eq!(match_confirm_char('え'), Some(ConfirmChoice::Edit));
    }

    #[test]
    fn classify_line_submit_exit_word() {
        // minibuffer (exit_word_cancels=true): "exit" のみはキャンセル。
        assert_eq!(classify_line_submit("exit", true), None);
        assert_eq!(classify_line_submit("  exit  ", true), None);
        // 編集モード (exit_word_cancels=false): "exit" もそのまま確定できる。
        assert_eq!(
            classify_line_submit("exit", false),
            Some("exit".to_string())
        );
        // 通常文字列 / 空文字は両モードとも Some (空は呼び出し側が解釈する既存挙動)。
        assert_eq!(
            classify_line_submit("ls -la", true),
            Some("ls -la".to_string())
        );
        assert_eq!(classify_line_submit("", true), Some(String::new()));
        // "exit" を含むが単独でないコマンドは確定する。
        assert_eq!(
            classify_line_submit("exit 0", true),
            Some("exit 0".to_string())
        );
    }

    // ---- redraw_minibuffer の golden test 群 ----
    // 端末 24x80 / max_rows 12 / ラベル "[aish] " (幅 7、ANSI なし) で Vec<u8> に
    // 書き出し、grow / shrink 時に出るエスケープ列を固定する。
    // 守りたい不変条件:
    //   (1) grow の scroll は cursor を実画面最下行 (term_rows) に置いた LF の
    //       全画面 scroll で行う (region scroll は scrollback に行を保存しないため)
    //   (2) DECSTBM (CSI ... r) を一切出力しない
    //   (3) reserved_rows の高水位を超えない再 grow では scroll しない

    struct MbState {
        rows_used: u16,
        reserved_rows: u16,
        total_scrolled: u16,
    }

    fn redraw_for_test(input: &str, st: &mut MbState) -> Vec<u8> {
        let chars: Vec<char> = input.chars().collect();
        let mut out: Vec<u8> = Vec::new();
        redraw_minibuffer(
            &mut out,
            24,
            80,
            12,
            "[aish] ",
            7,
            "",
            &chars,
            chars.len(),
            &mut st.rows_used,
            &mut st.reserved_rows,
            &mut st.total_scrolled,
        );
        out
    }

    fn fresh_state() -> MbState {
        MbState {
            rows_used: 1,
            reserved_rows: 1,
            total_scrolled: 0,
        }
    }

    fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    /// 出力中の CSI シーケンスに final byte `r` (DECSTBM) があるか走査する。
    fn contains_decstbm(out: &[u8]) -> bool {
        let mut i = 0;
        while i + 1 < out.len() {
            if out[i] == 0x1b && out[i + 1] == b'[' {
                let mut j = i + 2;
                while j < out.len() && (out[j].is_ascii_digit() || out[j] == b';') {
                    j += 1;
                }
                if j < out.len() && out[j] == b'r' {
                    return true;
                }
                i = j;
            } else {
                i += 1;
            }
        }
        false
    }

    #[test]
    fn minibuffer_grow_scrolls_at_screen_bottom() {
        let mut st = fresh_state();
        let out = redraw_for_test("aaa\nbbb", &mut st);
        assert_eq!(st.rows_used, 2);
        assert_eq!(st.total_scrolled, 1);
        // cursor を実画面最下行 (24) に置いた LF で全画面 scroll する
        assert!(contains_bytes(&out, b"\x1b[24;1H\n"));
    }

    #[test]
    fn minibuffer_grow_emits_no_decstbm() {
        let mut st = fresh_state();
        let out0 = redraw_for_test("", &mut st);
        let out1 = redraw_for_test("aaa\nbbb", &mut st);
        let out2 = redraw_for_test("aaa", &mut st); // shrink
        assert!(!contains_decstbm(&out0));
        assert!(!contains_decstbm(&out1));
        assert!(!contains_decstbm(&out2));
    }

    #[test]
    fn minibuffer_grow_delta_2() {
        let mut st = fresh_state();
        let out = redraw_for_test("a\nb\nc", &mut st);
        assert_eq!(st.rows_used, 3);
        assert_eq!(st.total_scrolled, 2);
        // 1 → 3 行: 最下行で LF を 2 個連続で出す
        assert!(contains_bytes(&out, b"\x1b[24;1H\n\n"));
    }

    #[test]
    fn minibuffer_shrink_clears_rows() {
        let mut st = fresh_state();
        let _ = redraw_for_test("a\nb\nc", &mut st);
        let out = redraw_for_test("a", &mut st);
        assert_eq!(st.rows_used, 1);
        // 3 → 1 行: 不要になった 22, 23 行目を消去。scroll (LF) は出さない
        assert!(contains_bytes(&out, b"\x1b[22;1H\x1b[2K"));
        assert!(contains_bytes(&out, b"\x1b[23;1H\x1b[2K"));
        assert!(!out.contains(&b'\n'));
        assert_eq!(st.total_scrolled, 2);
    }

    #[test]
    fn minibuffer_grow_after_shrink_does_not_rescroll() {
        let mut st = fresh_state();
        let _ = redraw_for_test("a\nb\nc", &mut st); // 1 → 3 (scroll 2)
        let _ = redraw_for_test("a", &mut st); // 3 → 1 (クリアのみ)
        let out = redraw_for_test("a\nb", &mut st); // 1 → 2: 高水位 3 以下なので no scroll
        assert_eq!(st.rows_used, 2);
        assert_eq!(st.total_scrolled, 2);
        assert!(!out.contains(&b'\n'));
        // 高水位 3 を超える 4 行目で初めて超過 1 行ぶんだけ scroll する
        let out = redraw_for_test("a\nb\nc\nd", &mut st);
        assert_eq!(st.rows_used, 4);
        assert_eq!(st.total_scrolled, 3);
        assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), 1);
        assert!(contains_bytes(&out, b"\x1b[24;1H\n"));
    }
}
