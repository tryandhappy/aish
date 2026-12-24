//! AI 対話 1 セッション (Ctrl+/ プロンプト送信 〜 対話終了後のシェルプロンプト復帰) の
//! 制御フロー。打ちかけ消去 → send → 表示 → Y/n/a 確認 → 実行 → follow-up → 終了
//! refresh までを `AiConversation::run` に閉じ込め、main loop はイベント分配だけを行う。

use crate::ai;
use crate::config::DisplayConfig;
use crate::debug_log;
use crate::prompt_sniffer;
use crate::pty_drain;
use crate::pty_handler::PtyHandler;
use crate::ring_buffer::RingBuffer;
use crate::ui;
use crate::vetted_command::VettedCommand;
use std::borrow::Cow;
use std::io::{self, Write};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// AI 提案コマンドの完了判定に使う PTY 静音時間。出力末尾がプロンプト形でも、
/// この時間静まるまでは「出力途中にたまたまプロンプト風の行が出た」可能性を排除しない。
const PROMPT_QUIET_THRESHOLD: Duration = Duration::from_millis(200);
/// コマンド実行完了待ちループの poll 間隔 (CPU を占有しないための休止)。
const EXEC_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// kill_line (打ちかけ消去) 送信後、bash の消去 redisplay が pty_rx に到着するのを待つ時間。
/// SSH 越しでは取りこぼし得るが、その場合も次の main loop drain で追従するだけで実害はない。
const KILL_LINE_REDISPLAY_WAIT: Duration = Duration::from_millis(150);
/// refresh_prompt (打ちかけ消去 + 改行) 送信後、シェルプロンプトの再表示出力を待つ時間。
const PROMPT_REFRESH_WAIT: Duration = Duration::from_millis(200);

/// `AiConversation::run` の終わり方。
pub enum ConversationEnd {
    /// 対話が正常に終了し、シェルプロンプトを復帰させた。
    Finished,
    /// 確認プロンプトで Ctrl+/ が押された。残りコマンドは中止し、シェルプロンプトも
    /// 復帰済み (`Finished` と同じ後始末)。呼び出し側は aishプロンプトを開くこと。
    OpenPrompt,
    /// コマンド実行待ち中に子プロセスが死んだ (残り出力は drain 済み)。
    /// 呼び出し側は main loop を抜けること。
    PtyDied,
}

/// `confirm_and_execute` の結果。
enum ExecReport {
    /// 確認ループを最後まで (または中止で) 抜けた。
    Done {
        /// 実行したコマンドの要約 (`` `cmd` `` 形式)。空 = 1 つも実行していない。
        executed: Vec<String>,
        /// 抜けた理由 (follow-up するか / 文面の分岐用)。
        outcome: ExecOutcome,
    },
    /// コマンド実行待ち中に子プロセスが死んだ。
    PtyDied,
}

/// 確認ループを抜けた理由。follow-up の有無と文面を決める。
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum ExecOutcome {
    /// 全コマンドを処理し終えた (実行 / スキップ含む)。
    Completed,
    /// q: 残りを中止。実行済みがあれば AI に follow-up する。
    Quit,
    /// Ctrl+C / Ctrl+D: 残りを中止し、実行有無に関わらず AI に問い合わせない。
    /// (コマンドは中断されプロンプトに復帰済みなので、対話終了時の refresh は行う)
    Abort,
    /// Ctrl+/ で完了待ちを打ち切った (WaitAborted)。コマンドはまだ実行中かもしれないため、
    /// Abort と違い**対話終了後の resync / refresh_prompt を行わない** (実行中コマンドの
    /// stdin へ行消去キーや Enter を送らない = 信頼の根幹)。AI にも問い合わせない。
    AbortNoRefresh,
    /// 確認プロンプトで Ctrl+/ : `Abort` と同じ (残り中止・AI に問わない・refresh する)
    /// に加え、対話終了後に aishプロンプトを開く (`ConversationEnd::OpenPrompt`)。
    /// 確認待ち = 実行中コマンドは無いので refresh してよい (`AbortNoRefresh` と別物)。
    AbortOpenPrompt,
}

/// AI 提案コマンドの Y/n/a 確認 1 回分の結果。
/// 旧実装の bool 2 つ (confirmed / user_cancelled) の組み合わせ表現を置き換え、
/// 「このコマンドをどうするか」と「残り全部をどうするか」を 1 つの値で運ぶ。
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum ConfirmDecision {
    /// y/Y/Enter/Space: このコマンドを実行する。
    Run,
    /// n/N (または入力 channel 切断): このコマンドをスキップして次へ。
    Skip,
    /// a/A: このコマンドを実行し、以降の残りも自動承認する。
    RunRest,
    /// q/Q: このコマンドを含む残りを中止。実行済みがあれば AI に follow-up する。
    QuitRest,
    /// Ctrl+C / Ctrl+D: このコマンドを含む残り全部を中止し、AI に問い合わせない。
    /// (ESC はここではなく Skip = n と同じ「1 回分スキップ」に変更済み)
    AbortNoAi,
    /// Ctrl+/: `AbortNoAi` と同じく残り全部を中止して AI に問い合わせず、対話終了後に
    /// aishプロンプトを開く。
    AbortOpenPrompt,
    /// e/E: このコマンドを編集してから再確認する (編集結果を再 vet → confirm prompt
    /// 再表示。§ 15.15)。実行/スキップ等の最終決定ではないので confirm ループ内で処理する。
    Edit,
}

/// 確認ループの承認モード。`RunRest` 確定後は `All` になり以降の確認を省略する。
/// 旧実装の `auto_approve_remaining: bool` の置き換えで、`CancelRest` が即 break する
/// 制御フローと合わせて「自動承認中かつキャンセル済み」の矛盾状態を表現不能にする。
#[derive(PartialEq, Eq, Clone, Copy)]
enum Approval {
    AskEach,
    All,
}

/// `wait_for_command_completion` の結果。
enum CommandWait {
    /// 出力末尾がプロンプト形に戻り静音した (= コマンド完了とみなす)。
    PromptReturned,
    /// 実行中に Ctrl+C (0x03) が押された。PTY へ転送済みで、コマンドは中断され
    /// プロンプトに復帰した。残りコマンドは実行せず中止する。
    Interrupted,
    /// 実行中に Ctrl+/ (0x1f) が押された。プロンプト検出が成立しない (ConPTY の
    /// 描画差やカスタムプロンプト等で sniffer が見失った) 状況からの人間による
    /// 待機打ち切り。PTY へは転送しておらず、コマンドは実行中のままかもしれない。
    /// 残りコマンドは実行せず中止し、AI にも問い合わせない (§ 15.13)。
    WaitAborted,
    /// 子プロセス (ssh / shell) が死んだ。残り出力は drain 済み。
    PtyDied,
}

/// AI 対話 1 セッションが触る資源の束。main loop から借用して `run()` に渡す。
/// フィールドは全て借用なので、対話終了後は main loop が引き続き同じ資源を使う。
pub struct AiConversation<'a> {
    pub pty: &'a mut PtyHandler,
    pub pty_rx: &'a mpsc::Receiver<Vec<u8>>,
    pub ring_buffer: &'a mut RingBuffer,
    pub ai_session: &'a mut dyn ai::AiBackend,
    pub kind: ai::BackendKind,
    pub display: &'a DisplayConfig,
    pub prompt_tx: &'a mpsc::Sender<ui::InputRequest>,
    pub input_rx: &'a mpsc::Receiver<ui::InputEvent>,
}

impl AiConversation<'_> {
    /// AI 対話 1 セッション全体: 打ちかけ消去 → send → 表示 → Y/n/a → 実行 →
    /// follow-up send → 対話終了後のシェルプロンプト復帰まで。
    ///
    /// `PtyDied` を返す経路では終了 refresh (refresh_prompt + drain) を行わない
    /// (子プロセスが居ないので意味がなく、旧実装の `break 'main_loop` と同じ挙動)。
    pub fn run(
        mut self,
        initial_prompt: &str,
    ) -> Result<ConversationEnd, Box<dyn std::error::Error>> {
        discard_stale_readline_input(self.pty, self.pty_rx, self.ring_buffer)?;
        let context = self.ring_buffer.get_unsent_for(self.kind);
        let mut ai_result = self.send_with_spinner(&context, initial_prompt);

        // 次ターン以降の send で各 backend に渡す user_prompt 元テキスト。
        // 初回はユーザ入力、follow-up は aish が生成した要約文。
        let mut last_prompt_for_annotation = initial_prompt.to_string();
        // 直近のコマンド実行の抜け方。WaitAborted (AbortNoRefresh) のときは対話終了後の
        // resync / refresh_prompt を抑止する (実行中コマンドへ書き込まない = 信頼の根幹)。
        let mut last_outcome: Option<ExecOutcome> = None;

        // AIとの対話ループ: コマンド実行→結果をAIに送信→分析→繰り返し
        loop {
            match ai_result {
                Ok(response) => {
                    // 注釈 append → mark_sent_for の順序不変条件ごと
                    // record_ai_exchange にカプセル化されている。
                    // 選択式の質問がある応答では commands を無視する (答えによって提案が
                    // 変わるはず = 実行しない側に倒す)。記録・表示・実行のどこにも出さない。
                    let question = response.question.as_ref();
                    let commands: &[ai::ProposedCommand] = if question.is_some() {
                        &[]
                    } else {
                        &response.commands
                    };
                    self.ring_buffer.record_ai_exchange(
                        self.kind,
                        &last_prompt_for_annotation,
                        &response.message,
                        commands,
                        question,
                    );

                    let msg_model = self.ai_session.model();
                    let msg_effort = self.ai_session.effort();
                    ui::print_ai_message(
                        &response.message,
                        self.kind,
                        msg_model.as_deref(),
                        msg_effort.as_deref(),
                        self.display,
                    );

                    // 選択式の質問: ユーザに選んでもらい、その回答を次ターンの入力として
                    // AI に送る。**選択は実行ではない** (回答は AI への文章になるだけで、
                    // コマンドは次の応答の commands → confirm prompt を必ず通る)。
                    if let Some(q) = question {
                        ui::print_ai_question(q, self.display);
                        match ui::ask_question(q, self.display) {
                            ui::QuestionOutcome::Cancelled => break,
                            ui::QuestionOutcome::Answered { selected, other } => {
                                ui::print_question_answer(
                                    &format_question_answer_display(q, &selected, other.as_deref()),
                                    self.display,
                                );
                                let answer_text =
                                    build_question_answer_text(q, &selected, other.as_deref());
                                let context = self.ring_buffer.get_unsent_for(self.kind);
                                last_prompt_for_annotation = answer_text.clone();
                                ai_result = self.send_with_spinner(&context, &answer_text);
                                continue;
                            }
                        }
                    }

                    // コマンド提案がない場合は対話終了
                    if commands.is_empty() {
                        break;
                    }

                    ui::print_ai_commands(commands, self.display);

                    let (executed, outcome) = match self.confirm_and_execute(commands)? {
                        ExecReport::PtyDied => return Ok(ConversationEnd::PtyDied),
                        ExecReport::Done { executed, outcome } => (executed, outcome),
                    };
                    last_outcome = Some(outcome);

                    if !should_follow_up(&outcome, &executed, response.command_result_followup) {
                        break;
                    }

                    // 実行結果をAIに送信して分析を継続
                    let follow_up_context = self.ring_buffer.get_unsent_for(self.kind);
                    println!();
                    let follow_up_text = build_follow_up_text(&outcome, &executed);
                    last_prompt_for_annotation = follow_up_text.clone();
                    ai_result = self.send_with_spinner(&follow_up_context, &follow_up_text);
                }
                Err(e) => {
                    if matches!(e, ai::AiError::Cancelled) {
                        eprintln!("^C");
                    } else {
                        eprintln!("{}", format_ai_error(self.kind, &e));
                    }
                    break;
                }
            }
        }

        // Ctrl+/ で完了待ちを打ち切った場合 (AbortNoRefresh)、コマンドはまだ実行中かも
        // しれないので、以降の resync / refresh_prompt / drain を**一切行わない**
        // (実行中コマンドの stdin へ行消去キーや Enter を送ると対話確認を勝手に確定させる
        //  = 信頼の根幹に反する)。残り出力は main loop の drain が表示する。
        if matches!(last_outcome, Some(ExecOutcome::AbortNoRefresh)) {
            return Ok(ConversationEnd::Finished);
        }

        // 打ちかけ消去を resync より先に行う (信頼の根幹)。Windows ローカルの resync は
        // 空 Enter 注入なので、先に打ちかけを消さないと最初の空 Enter が未承認の打ちかけ
        // を submit する。kill_line は改行を送らないので単体では何も実行しない
        // (実行済み経路では行が空なので no-op)。
        self.pty.kill_line()?;
        // Windows ConPTY 再同期: 対話中に描いた AI 応答等の行数ぶん ConPTY モデルを
        // 進めてから refresh する。しないと refresh のプロンプト再描画 / 打ちかけ消去
        // (絶対座標) が AI 応答の行に当たって上書きする (SPEC § 15.8 Bug 2)。
        crate::conpty_sync::resync(self.pty, self.pty_rx, self.ring_buffer)?;
        // AI対話終了後、シェルのプロンプトを再表示させる。
        // 提案コマンドを1つも実行しなかった場合 (全拒否 / 提案なし) は
        // 初回実行直前の kill_line を通っていないため、ユーザが Ctrl+/ 前に
        // 打ちかけた未確定入力が bash readline に残る。refresh_prompt が改行前に
        // 消去し、打ちかけの勝手な実行を防ぐ (実行済み経路では行が空なので no-op)。
        self.pty.refresh_prompt()?;
        thread::sleep(PROMPT_REFRESH_WAIT);
        // 確認プロンプトの Ctrl+/ は、下の drain でシェルプロンプトを表示し終えてから
        // main loop に aishプロンプトを開かせる (通常の「シェルプロンプト上で Ctrl+/」と
        // 同じ画面状態・同じ ConPTY anchor 条件に揃える)。
        let end = if matches!(last_outcome, Some(ExecOutcome::AbortOpenPrompt)) {
            ConversationEnd::OpenPrompt
        } else {
            ConversationEnd::Finished
        };
        // 先頭の改行を表示からだけ除去してプロンプトだけ見せる (記録は完全)。
        // Windows では除去しない: resync 後の ConPTY は anchor 行の次からプロンプトを
        // 描く前提で行を数えており、先頭の \r\n を表示から畳むと実画面だけ 1 行
        // 上にずれて以降の絶対座標描画が全て 1 行ずれる (off-by-one 再発)。
        pty_drain::drain_pty(
            self.pty_rx,
            self.ring_buffer,
            &mut io::stdout(),
            pty_drain::DrainOpts {
                display: pty_drain::DrainDisplay::Always,
                flush_each_chunk: true,
                skip_leading_newline: cfg!(unix),
                ..Default::default()
            },
        )?;
        Ok(end)
    }

    /// スピナーを出しながら AI に 1 ターン送る。start / stop の対をここに閉じ、
    /// send 経路ごとの止め忘れを防ぐ。
    fn send_with_spinner(
        &mut self,
        terminal_context: &str,
        user_prompt: &str,
    ) -> Result<ai::AiResponse, ai::AiError> {
        let sp_model = self.ai_session.model();
        let sp_effort = self.ai_session.effort();
        let spinner = ui::Spinner::start(
            self.display,
            self.kind,
            sp_model.as_deref(),
            sp_effort.as_deref(),
        );
        let result = self.ai_session.send(&ai::AiRequest {
            terminal_context,
            user_prompt,
        });
        spinner.stop();
        result
    }

    /// 提案コマンドを 1 つずつ Y/n/a 確認して実行する。
    fn confirm_and_execute(
        &mut self,
        commands: &[ai::ProposedCommand],
    ) -> Result<ExecReport, Box<dyn std::error::Error>> {
        let total = commands.len();
        let mut executed: Vec<String> = Vec::new();
        let mut approval = Approval::AskEach;
        // この提案 (1 回の AI 応答の commands) で 1 件でもスキップしたか。スキップ後は
        // 確認プロンプトの Enter を All でなく Yes (1 件だけ) に落とす (`ui::enter_runs_all`)。
        let mut skipped = false;
        for (i, cmd) in commands.iter().enumerate() {
            // 編集 (e) でコマンド文字列が置換されうるので所有バッファに載せる。
            // 未編集なら borrow のまま (コピーしない)。危険度 (cmd.risk) は index 固定の元コマンド
            // 由来で、編集後も維持する (信頼境界には入れない = 確認画面の文字色だけ)。
            let mut current: Cow<'_, str> = Cow::Borrowed(cmd.command.as_str());

            // 確認 (+ 編集) ループ。e=編集した場合は編集結果を再 vet → confirm prompt
            // 再表示して確認を取り直す (承認は必ず confirm prompt で取る = 信頼の根幹。
            // エディタ画面を承認画面にしない。§ 15.15)。
            let decision = loop {
                // AI 提案コマンドの制御文字検証 (偽装・密輸の拒否理由は
                // vetted_command.rs のドキュメント参照)。Approval 分岐より
                // 前に置くことで Approval::All (= [a]) のまとめ承認経路も
                // 必ずこのガードを通る。編集するたびに再 vet し、表示 (confirm
                // prompt) と送信 (send_approved_command) が同一の検証済み値になる。
                let vetted = match VettedCommand::vet(&current) {
                    Ok(v) => v,
                    Err(raw) => {
                        ui::print_rejected_command(raw, self.display);
                        break ConfirmDecision::Skip;
                    }
                };
                if approval == Approval::All {
                    // [a] で自動承認中は confirm prompt を出さないので e (編集) は
                    // 存在しない (仕様)。
                    break ConfirmDecision::Run;
                }
                // Enter の意味 (All / Yes) は表示とキー読み取りで同じ値を使う
                // (残あり かつ 未スキップ → All = 残り全部を自動承認 / それ以外 → Yes = 1 件だけ)。
                let enter_all = ui::enter_runs_all(i + 1, total, skipped);
                ui::print_single_confirm_prompt(
                    &vetted,
                    i + 1,
                    total,
                    Some(cmd.risk),
                    enter_all,
                    self.display,
                );
                let _ = self
                    .prompt_tx
                    .send(ui::InputRequest::ReadConfirmKey { enter_all });
                match wait_confirm_decision(self.input_rx) {
                    ConfirmDecision::Edit => {
                        // main スレッド同期のエディタを開く (入力スレッドは Confirm
                        // 送信後 parked。§ 15.15)。
                        match ui::show_command_editor(&current, self.display) {
                            // 取消 (ESC/Ctrl+C 等) → 元コマンドのまま再確認 (abort にしない)。
                            None => continue,
                            // 空 / 空白のみ → このコマンドをスキップ (n 相当)。
                            Some(s) if s.trim().is_empty() => break ConfirmDecision::Skip,
                            // 編集された → 置換して再 vet → 再確認。
                            Some(s) => {
                                current = Cow::Owned(s);
                                continue;
                            }
                        }
                    }
                    other => break other,
                }
            };
            match decision {
                ConfirmDecision::Skip => {
                    // n / ESC / 空編集 / 制御文字拒否のいずれも「スキップ」。以降の Enter は
                    // 一括承認にしない (後続がこのコマンドを前提にしている場合の保険)。
                    skipped = true;
                    continue;
                }
                ConfirmDecision::QuitRest => {
                    return Ok(ExecReport::Done {
                        executed,
                        outcome: ExecOutcome::Quit,
                    });
                }
                ConfirmDecision::AbortNoAi => {
                    return Ok(ExecReport::Done {
                        executed,
                        outcome: ExecOutcome::Abort,
                    });
                }
                ConfirmDecision::AbortOpenPrompt => {
                    return Ok(ExecReport::Done {
                        executed,
                        outcome: ExecOutcome::AbortOpenPrompt,
                    });
                }
                ConfirmDecision::RunRest => approval = Approval::All,
                ConfirmDecision::Run => {}
                // Edit は確認ループ内で処理し切る (continue/break) ので decision には出ない。
                ConfirmDecision::Edit => unreachable!("Edit is resolved inside the confirm loop"),
            }

            // 送信直前にもう一度 vet して &VettedCommand を得る。decision 確定後は
            // current は不変 (Edit は必ず continue するため) なので「confirm prompt で
            // 表示した文字列 == 送信する文字列」。vet は同一スライス恒等なので二重 vet でも
            // 承認 = 実行は保たれる。Err は起きえないが型保証を保つため防御で残す。
            let cmd = match VettedCommand::vet(&current) {
                Ok(v) => v,
                Err(raw) => {
                    ui::print_rejected_command(raw, self.display);
                    skipped = true;
                    continue;
                }
            };

            // Windows ConPTY 再同期 (SPEC § 15.8): aish が Exec? 確認や AI 応答を
            // 直接描画した分だけ実画面が ConPTY の内部モデルから行ズレしている。
            // コマンドを送ると PSReadLine のエコー再描画がモデル基準の絶対座標で
            // 届き aish の出力を上書きするため、送信前に描いた行数ぶん ConPTY
            // モデルを進めて合わせ直す (Unix では常に no-op)。
            let resynced = crate::conpty_sync::resync(self.pty, self.pty_rx, self.ring_buffer)?;

            // 最初に実行する AI 提案コマンドの直前で、bash の打ちかけ
            // 入力を消去する。後続コマンドは前のコマンドが完了して bash
            // プロンプトに戻った状態で送られるので、追加不要。
            // (executed への push はコマンド完了後なので、
            //  「空 = まだ何も実行していない」が成立する)
            //
            // Windows では kill_line 単体 (単独 ESC) でなく refresh_prompt
            // (ESC + `\n`) を使う。単独 ESC の直後にコマンド文字列を送ると、
            // コマンドが `[` 始まりかつ2文字目が CSI の終端バイトとして解釈
            // できる場合 (`[System.Environment]` の `[S` = ESC `[` `S` = SU
            // (Scroll Up) 等)、PowerShell 側の VT 入力パーサが `ESC`+続く数
            // バイトを完成した CSI シーケンスとして即座に消費してしまい、
            // 先頭 1-2 文字が欠落したまま実行される (ユーザ承認内容と実際に
            // 実行される文字列が食い違う trust 上の問題)。これは完成した
            // シーケンスの即時解釈でありタイミング競合ではないため、送信を
            // 遅らせても直らない (実測: 150ms待機を入れても再現した)。
            // `\n` は `[` 以外の何物でもなくCSI継続にならないため、ESC の直後
            // に挟むと ESC は単独キーとして打ち切られ、後続のコマンド文字列は
            // 新しい行から送られるので衝突しない。kill_line で消去済みの空行に
            // 対する `\n` は空 Enter (無害) として処理される。
            // resync が走った場合 (Windows で aish が何か描いた後)、シェルプロンプトが
            // aish の描画より上に取り残されているため、初回以外でも refresh_prompt で
            // 新しいプロンプトを描かせてから送る (エコーが「プロンプトの無い行」に
            // 浮くのを防ぐ)。Unix では resync が常に false なので従来どおり初回のみ。
            if executed.is_empty() || resynced {
                self.pty.refresh_prompt()?;
                if cfg!(windows) {
                    // Windows: refresh (ESC+\r) と直後のコマンド文字列が 1 バーストで
                    // 届くと、PSReadLine/ConPTY が空 Enter のプロンプト再描画を出さず、
                    // コマンド echo が旧プロンプト行の続き (プロンプトの無い行) に相対
                    // 描画される (2026-08 実測)。プロンプト描画を待って表示してから
                    // コマンドを送る。Unix (bash) は相対 redisplay なので不要。
                    thread::sleep(KILL_LINE_REDISPLAY_WAIT);
                    pty_drain::drain_pty(
                        self.pty_rx,
                        self.ring_buffer,
                        &mut io::stdout(),
                        pty_drain::DrainOpts {
                            display: pty_drain::DrainDisplay::Always,
                            flush_each_chunk: true,
                            ..Default::default()
                        },
                    )?;
                }
            }

            // ユーザが承認したコマンドをそのまま PTY に送る。ラップしない。
            self.pty.send_approved_command(&cmd)?;
            debug_log(&format!("=== exec start: {cmd}"));

            // コマンド実行完了待ち（passive 検出）。子プロセス死亡時は
            // 待っても意味がないので対話ごと抜ける (main loop も終了する)。
            match wait_for_command_completion(self.pty, self.pty_rx, self.ring_buffer)? {
                CommandWait::PtyDied => return Ok(ExecReport::PtyDied),
                CommandWait::Interrupted => {
                    // 実行中コマンドへ Ctrl+C は転送済み (中断済み)。このコマンド
                    // 自体は「実行した」として記録し、残りは送らず中止する。
                    // 確認画面での Ctrl+C と同じく follow-up はしない。
                    executed.push(format!("`{cmd}`"));
                    return Ok(ExecReport::Done {
                        executed,
                        outcome: ExecOutcome::Abort,
                    });
                }
                CommandWait::WaitAborted => {
                    // Ctrl+/ で完了待ちを打ち切った。コマンドは送信済み (= 実行した)
                    // として記録し、残りは送らず中止、follow-up もしない。コマンドが
                    // まだ走っている可能性をユーザに 1 行で知らせる (stdout のみ、
                    // PTY には何も書かない)。
                    println!(
                        "\x1b[38;5;245m[aish] command wait aborted (Ctrl+/); the command may still be running\x1b[0m"
                    );
                    executed.push(format!("`{cmd}`"));
                    return Ok(ExecReport::Done {
                        executed,
                        // コマンドが実行中かもしれないので、対話終了後の refresh を抑止する。
                        outcome: ExecOutcome::AbortNoRefresh,
                    });
                }
                CommandWait::PromptReturned => {}
            }

            executed.push(format!("`{cmd}`"));
        }
        Ok(ExecReport::Done {
            executed,
            outcome: ExecOutcome::Completed,
        })
    }
}

fn format_ai_error(kind: ai::BackendKind, error: &ai::AiError) -> String {
    // CLI 自身が stdout で報告した失敗理由 (claude headless の `result`)。文面が原因と対処を
    // 既に含むので汎用ヒントは足さない。JSON 文字列を復号した物なので制御文字は可視化する。
    if let ai::AiError::CliReported { message } = error {
        let text = error.to_string();
        let safe: Vec<String> = text.lines().map(ui::visualize_control_line).collect();
        let mut out = format!("[{}] {}", kind.as_str(), safe.join("\n"));
        // claude の文面が `/login` を案内していると aish プロンプトで打ちたくなるが、
        // aish では AI への通常プロンプトになるだけでログインできないので補足する。
        if kind == ai::BackendKind::Claude && mentions_login_command(message) {
            out.push('\n');
            out.push_str(LOGIN_COMMAND_HINT);
        }
        return out;
    }
    let text = error.to_string();
    if let Some(tag) = claude_error_tag(&text) {
        // claude CLI headless のマーカー付きエラーは種類名を見出しに出し、
        // 種類が分かるものだけ具体的なヒントを添える (未知の種類は原文のみ)。
        let head = format!("[{}] Claude Error: {tag}\n{text}", kind.as_str());
        let mut out = match claude_error_hint(tag) {
            Some(hint) => format!("{head}\n{hint}"),
            None => head,
        };
        // `--model grok` のように backend 名を `--model` に渡した取り違えを検出して案内。
        if let Some(extra) = backend_name_confusion_hint(&text) {
            out.push('\n');
            out.push_str(&extra);
        }
        return out;
    }
    format!(
        "[{}] {text}\nPlease check your login or usage limit.",
        kind.as_str()
    )
}

/// claude の失敗文面が `/login` を案内しているときに添える補足 (英語固定)。
/// 「local terminal」と書くのは、SSH 接続中の aish ではシェルプロンプトが接続先サーバで、
/// そこで `claude` を起動しても意味が無いため (claude はクライアント側で動く)。
const LOGIN_COMMAND_HINT: &str =
    "/login does not work at the aish prompt. Run `claude` in a local terminal and log in there.";

/// 文面が claude のスラッシュコマンド `/login` に言及しているか (純関数)。
/// URL の一部 (`https://example.com/login`) や別コマンド (`/login-foo`) を拾わないよう、
/// 直前は「先頭 / 空白 / 引用符・括弧」、直後は「末尾 / 英数字・`/`・`-`・`_` 以外」に限る。
fn mentions_login_command(message: &str) -> bool {
    const CMD: &str = "/login";
    message.match_indices(CMD).any(|(i, _)| {
        let before_ok = message[..i]
            .chars()
            .next_back()
            .is_none_or(|c| c.is_whitespace() || matches!(c, '`' | '\'' | '"' | '('));
        let after_ok = message[i + CMD.len()..]
            .chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || matches!(c, '/' | '-' | '_')));
        before_ok && after_ok
    })
}

/// claude CLI headless が stderr 先頭に出すマーカー `[claude-code:<tag>] ...` から
/// `<tag>` を抽出する (純関数)。例: `[claude-code:unrecognized_model] {"model":"Opus 5"}`。
/// tag は snake_case 前提で、英数字と `_` 以外を含む場合はマーカーと見なさない
/// (AI 応答の引用等での誤検出防止)。
fn claude_error_tag(text: &str) -> Option<&str> {
    const MARKER: &str = "[claude-code:";
    let start = text.find(MARKER)? + MARKER.len();
    let rest = &text[start..];
    let tag = &rest[..rest.find(']')?];
    (!tag.is_empty() && tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')).then_some(tag)
}

/// `--model <名前>` に AI backend 名 (grok/codex 等) を渡した取り違えを検出するヒント (純関数)。
/// backend が別 (既定 claude 等) のままモデル名だけ backend 名にすると
/// `unrecognized_model` になるので、エラー本文の `{"model":"<v>"}` が native backend 名と
/// 一致したら `--ai <v>` を提案する。generic backend 名 (opencode 等) は init 前で列挙できないため
/// 対象外 (native 名のみ)。一致しなければ None。
fn backend_name_confusion_hint(text: &str) -> Option<String> {
    let brace = text.find('{')?;
    let json: serde_json::Value = serde_json::from_str(text[brace..].trim()).ok()?;
    let model = json.get("model")?.as_str()?;
    let canonical = ai::BackendKind::all_native()
        .into_iter()
        .find(|k| k.as_str().eq_ignore_ascii_case(model))?;
    Some(format!(
        "Hint: \"{model}\" is an AI backend name, not a model. \
         Use `aish --ai {}` instead of `--model {model}`.",
        canonical.as_str()
    ))
}

/// エラー種類 (tag) ごとのヒント文。部分一致でカテゴリ分けし、
/// どれにも該当しない未知の種類は None (原文をそのまま見せる)。
fn claude_error_hint(tag: &str) -> Option<&'static str> {
    if tag.contains("model") {
        Some(
            "The model name was not recognized. Check /model in aish, \
             or \"model\" in ~/.claude/settings.json.",
        )
    } else if ["auth", "login", "oauth", "api_key", "credential", "billing"]
        .iter()
        .any(|k| tag.contains(k))
    {
        Some("Authentication failed. Run `claude` once interactively to log in again.")
    } else if ["limit", "quota", "overloaded"]
        .iter()
        .any(|k| tag.contains(k))
    {
        Some("Usage limit or rate limit reached. Wait for it to reset or check your plan.")
    } else {
        None
    }
}

/// コマンド実行後に結果を AI へ自動問い合わせ (follow-up) するかの判定 (純関数、テスト対象)。
/// - `Abort` (Ctrl+C/Ctrl+D) / `AbortNoRefresh` / `AbortOpenPrompt` (確認中の Ctrl+/):
///   実行有無に関わらず常に no (AI に問わない)。
/// - `executed` が空 (全スキップ / q 即中止): no。
/// - AI が `command_result_followup: false` を宣言: no (`Quit` でも no で一貫)。
///   実行結果は ring_buffer の未送信 cursor に残り、次のユーザ質問時に送られる。
fn should_follow_up(outcome: &ExecOutcome, executed: &[String], followup: bool) -> bool {
    if matches!(
        outcome,
        ExecOutcome::Abort | ExecOutcome::AbortNoRefresh | ExecOutcome::AbortOpenPrompt
    ) {
        return false;
    }
    if executed.is_empty() {
        return false;
    }
    followup
}

/// follow-up の user_prompt 文言を組み立てる (純関数、テスト対象)。
/// `Quit` は「実行された分だけで分析」、`Completed` は「分析 + 追加提案」を指示する。
fn build_follow_up_text(outcome: &ExecOutcome, executed: &[String]) -> String {
    if matches!(outcome, ExecOutcome::Quit) {
        format!(
            "ユーザが残りのコマンドの実行を中止しました。実行されたコマンド: {}。出力は terminal フェンスに含まれます。実行された分だけで分析してください。",
            executed.join(", ")
        )
    } else {
        format!(
            "実行したコマンド: {}。出力は terminal フェンスに含まれます。分析してください。追加の操作が必要であれば提案してください。",
            executed.join(", ")
        )
    }
}

/// 質問への回答で選ばれた選択肢の文字列 (index 昇順)。範囲外 index は無視する。
fn selected_option_labels<'a>(q: &'a ai::Question, selected: &[usize]) -> Vec<&'a str> {
    selected
        .iter()
        .filter_map(|&i| q.options.get(i))
        .map(String::as_str)
        .collect()
}

/// 質問への回答を AI に送る user_prompt 文言を組み立てる (純関数、テスト対象)。
/// 質問文を添えるのは、内部履歴を持たない / 文脈が薄い backend でも「何への回答か」が
/// 単体で分かるようにするため。何も選ばれなかった (複数選択で空のまま Enter) 場合は
/// 「該当なし」と明示する (無回答と区別する)。
fn build_question_answer_text(q: &ai::Question, selected: &[usize], other: Option<&str>) -> String {
    let labels = selected_option_labels(q, selected);
    let mut parts: Vec<String> = labels.iter().map(|s| s.to_string()).collect();
    if let Some(o) = other {
        parts.push(format!("その他(自由入力): {o}"));
    }
    let answer = if parts.is_empty() {
        "該当なし(どの選択肢も選ばれませんでした)".to_string()
    } else {
        parts.join(", ")
    };
    format!("質問「{}」への回答: {answer}", q.text)
}

/// 質問への回答を画面にエコーする短い文字列 (純関数、テスト対象)。
/// AI へ送る文言 (`build_question_answer_text`) と違い質問文は繰り返さない (直前に表示済み)。
fn format_question_answer_display(
    q: &ai::Question,
    selected: &[usize],
    other: Option<&str>,
) -> String {
    let mut parts: Vec<String> = selected_option_labels(q, selected)
        .iter()
        .map(|s| s.to_string())
        .collect();
    if let Some(o) = other {
        parts.push(o.to_string());
    }
    if parts.is_empty() {
        "(none)".to_string()
    } else {
        parts.join(", ")
    }
}

/// Y/n/a 確認の入力イベントを 1 決定に解決するまで待つ。
/// 確認待ち中に届く無関係イベント (PtyData / PassthroughEnded / AiPrompt) は
/// 無視して読み直す。channel 切断 (入力スレッド消滅 = 退出間際) は Skip 扱い (旧挙動互換)。
fn wait_confirm_decision(input_rx: &mpsc::Receiver<ui::InputEvent>) -> ConfirmDecision {
    loop {
        match input_rx.recv() {
            Ok(ui::InputEvent::Confirm(choice)) => match choice {
                ui::ConfirmChoice::Yes => return ConfirmDecision::Run,
                ui::ConfirmChoice::No => return ConfirmDecision::Skip,
                ui::ConfirmChoice::All => return ConfirmDecision::RunRest,
                ui::ConfirmChoice::Quit => return ConfirmDecision::QuitRest,
                ui::ConfirmChoice::Edit => return ConfirmDecision::Edit,
                ui::ConfirmChoice::OpenPrompt => return ConfirmDecision::AbortOpenPrompt,
            },
            // Ctrl+C / Ctrl+D: 残りすべてを中止し、AI に問い合わせない
            // (ESC は ConfirmChoice::No 経由で Skip = 1 回スキップに変更済み)
            Ok(ui::InputEvent::ReadLineCancelled) => return ConfirmDecision::AbortNoAi,
            Ok(ui::InputEvent::PtyData(_))
            | Ok(ui::InputEvent::PassthroughEnded)
            | Ok(ui::InputEvent::MinibufferCancelled)
            | Ok(ui::InputEvent::AiPrompt(_)) => continue,
            Err(_) => return ConfirmDecision::Skip,
        }
    }
}

/// AI 提案コマンド送信後の実行完了待ち (passive 検出)。
/// - PTY 出力をドレインして画面 / リングバッファ / sniffer へ
/// - stdin → PTY 転送（パスワード入力・対話応答・Ctrl+C 中断）
/// - SIGWINCH 検知（リサイズ追従）
/// - 完了判定: PTY 出力末尾がプロンプト形 + `PROMPT_QUIET_THRESHOLD` 静音
///
/// stdin に Ctrl+C (0x03) が含まれていたら、バイトはそのまま PTY へ転送して実行中
/// コマンドを中断させつつ中断フラグを立て、プロンプト復帰時に `Interrupted` を返す
/// (呼び出し側が残りコマンドを中止する)。Ctrl+D (0x04) は対話プログラムでの EOF を
/// 壊さないよう転送のみで中止扱いにはしない。
///
/// 子プロセス死亡時 (sudo reboot 等で SSH が切れた後はプロンプトに戻らないため、
/// sniffer ベースの完了判定だと永遠にハングする) は残り出力をドレインして
/// `PtyDied` を返す。
fn wait_for_command_completion(
    pty: &mut PtyHandler,
    pty_rx: &mpsc::Receiver<Vec<u8>>,
    ring_buffer: &mut RingBuffer,
) -> Result<CommandWait, Box<dyn std::error::Error>> {
    let mut sniffer = prompt_sniffer::PromptSniffer::new();
    let mut last_pty_activity = Instant::now();
    let mut chunk_count = 0usize;
    let mut interrupted = false;
    loop {
        if !pty.is_alive() {
            thread::sleep(crate::FINAL_DRAIN_WAIT);
            pty_drain::drain_pty(
                pty_rx,
                ring_buffer,
                &mut io::stdout(),
                pty_drain::DrainOpts {
                    display: pty_drain::DrainDisplay::Always,
                    ..Default::default()
                },
            )?;
            io::stdout().flush().ok();
            return Ok(CommandWait::PtyDied);
        }
        if ui::check_and_clear_sigwinch() {
            let (new_rows, new_cols) = ui::terminal_size();
            let _ = pty.resize(new_rows, new_cols);
        }
        let got_pty = pty_drain::drain_pty(
            pty_rx,
            ring_buffer,
            &mut io::stdout(),
            pty_drain::DrainOpts {
                display: pty_drain::DrainDisplay::Always,
                flush_each_chunk: true,
                sniffer: Some(&mut sniffer),
                debug_chunk_count: Some(&mut chunk_count),
                ..Default::default()
            },
        )?;
        if got_pty {
            last_pty_activity = Instant::now();
        }
        let stdin_bytes = ui::drain_stdin_nonblocking();
        if !stdin_bytes.is_empty() {
            // Ctrl+C はそのまま実行中コマンドへ転送して中断させる。残りコマンドの
            // 中止判定はプロンプト復帰時に行う (この場で抜けると ^C + プロンプトの
            // 出力を取りこぼし、画面とリングバッファがずれる)。Ctrl+D (0x04) は
            // 対話プログラムの EOF として正当なので中止扱いにはしない。
            // 素の `contains(&0x03)` でなく `bytes_contain_ctrl_c` を使う: Windows の
            // win32-input-mode 環境では Ctrl+C が生の 0x03 でなくマルチバイトの
            // win32-input-mode シーケンスで届くため、素の比較だと検出できず
            // interrupted が立たないまま follow-up 判定を誤る (§ 15.13)。
            if crate::input::bytes_contain_ctrl_c(&stdin_bytes) {
                interrupted = true;
            }
            // Ctrl+/ は「完了待ちの打ち切り」。sniffer がプロンプトを見失った
            // (ConPTY が末尾空白を省く / カスタムプロンプト等) 状況からの救済路で、
            // これが無いと子プロセス死亡まで永遠に抜けられない (2026-10 実機報告:
            // Enter 連打も Ctrl+/ も効かない)。0x1f は PowerShell では無意味・子 TUI
            // には誤入力になるため、このチャンクは PTY へ転送せずに抜ける。
            // anchor は更新しない (ConPTY と同期しているか不明なため)。
            if crate::input::bytes_contain_ctrl_slash(&stdin_bytes) {
                debug_log(&format!(
                    "exec wait aborted by Ctrl+/: chunks={chunk_count} interrupted={interrupted}"
                ));
                return Ok(CommandWait::WaitAborted);
            }
            pty.write(&stdin_bytes)?;
        }
        if last_pty_activity.elapsed() >= PROMPT_QUIET_THRESHOLD && sniffer.matches_prompt() {
            sniffer.record_match();
            debug_log(&format!(
                "exec end: chunks={chunk_count} interrupted={interrupted}"
            ));
            // PTY 出力を無加工表示し終えてプロンプトに戻った今この瞬間は
            // 実 cursor == ConPTY の内部 cursor。次の aish 直接描画 (follow-up の
            // AI 応答や次コマンドの Exec? 確認) 後の再同期に備えて anchor を更新する。
            crate::conpty_sync::capture_anchor();
            return Ok(if interrupted {
                CommandWait::Interrupted
            } else {
                CommandWait::PromptReturned
            });
        }
        thread::sleep(EXEC_POLL_INTERVAL);
    }
}

/// AI 対話を始める直前に、bash readline に残っている打ちかけ (ユーザが Ctrl+/ の前に
/// Enter せず入力していた未確定文字列) を消去し、消去 redisplay を画面に流さず
/// ring_buffer にだけ吸収する。
///
/// 「カーソルが bash の readline モデルと同期しているこのタイミング」でしか正しく
/// 消せない。show_minibuffer が DSR でカーソルを bash プロンプト位置 (= 打ちかけ末尾)
/// に絶対座標復元した直後であり、まだ AI 出力を 1 文字も stdout に描いていない
/// (slash command は手前の分岐で continue 済み) ので、実カーソル == bash の readline
/// カーソル。この状態でだけ kill_line の消去 redisplay (折り返した打ちかけを畳むための
/// cursor-up 等) が打ちかけ自身の行に正しく当たり、暴走しない。
///
/// これを入れないと: 打ちかけが端末幅を超えて複数行に折り返している場合、対話終了後
/// リフレッシュ (refresh_prompt) で送る Ctrl+A に対し bash が `ESC[A` (cursor-up) を
/// 複数行ぶん吐き、その上移動が「aish が stdout に出した Exec? 行 (bash は与り知らない)」
/// の上で起き、シェルプロンプトが Exec? 行を上書きしてしまう (= ユーザ報告の不具合)。
/// 先に空にしておけば readline バッファは 1 行に収まり、末尾リフレッシュは cursor-up を
/// 一切吐かず、プロンプトは必ず新しい行に出る。撤去する場合は折り返し打ちかけ +
/// n キャンセルで Exec? 行が上書きされないことを pyte ドライバ等で必ず再検証すること。
///
/// 消去に伴う bash の redisplay バイトは pty_rx に届くので drain して取り除く (放置すると
/// 次の main loop drain で AI 出力の後に描画され画面が乱れる)。画面には転送せず捨てる:
/// 折り返した打ちかけは画面/scrollback に残るが (ユーザが打った内容の記録として無害)、
/// cursor 制御エスケープを今 stdout に流すと AI 出力の開始位置がずれるため。
/// ring_buffer には従来どおり追記して「PTY 出力は全て ring_buffer に入る」不変条件を保つ。
/// sleep(150ms) は消去 redisplay の到着待ち (SSH 越しでは取りこぼし得るが、その場合でも
/// 次 main loop drain で追従するだけで上書きは起きない)。
fn discard_stale_readline_input(
    pty: &mut PtyHandler,
    pty_rx: &mpsc::Receiver<Vec<u8>>,
    ring_buffer: &mut RingBuffer,
) -> io::Result<()> {
    let _ = pty.kill_line();
    thread::sleep(KILL_LINE_REDISPLAY_WAIT);
    pty_drain::drain_pty(
        pty_rx,
        ring_buffer,
        &mut io::stdout(),
        pty_drain::DrainOpts::default(), // Hidden: 表示せず記録のみ
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// channel にイベント列を流し込んだ状態の Receiver を作る。
    fn rx_with(events: Vec<ui::InputEvent>) -> mpsc::Receiver<ui::InputEvent> {
        let (tx, rx) = mpsc::channel();
        for ev in events {
            tx.send(ev).unwrap();
        }
        rx
    }

    #[test]
    fn confirm_yes_is_run() {
        let rx = rx_with(vec![ui::InputEvent::Confirm(ui::ConfirmChoice::Yes)]);
        assert_eq!(wait_confirm_decision(&rx), ConfirmDecision::Run);
    }

    #[test]
    fn confirm_no_is_skip() {
        let rx = rx_with(vec![ui::InputEvent::Confirm(ui::ConfirmChoice::No)]);
        assert_eq!(wait_confirm_decision(&rx), ConfirmDecision::Skip);
    }

    #[test]
    fn confirm_all_is_run_rest() {
        let rx = rx_with(vec![ui::InputEvent::Confirm(ui::ConfirmChoice::All)]);
        assert_eq!(wait_confirm_decision(&rx), ConfirmDecision::RunRest);
    }

    #[test]
    fn confirm_quit_is_quit_rest() {
        let rx = rx_with(vec![ui::InputEvent::Confirm(ui::ConfirmChoice::Quit)]);
        assert_eq!(wait_confirm_decision(&rx), ConfirmDecision::QuitRest);
    }

    #[test]
    fn confirm_edit_is_edit() {
        // e=編集は confirm ループ内で処理する ConfirmDecision::Edit を返す (§ 15.15)。
        let rx = rx_with(vec![ui::InputEvent::Confirm(ui::ConfirmChoice::Edit)]);
        assert_eq!(wait_confirm_decision(&rx), ConfirmDecision::Edit);
    }

    fn sample_question(multiple: bool) -> ai::Question {
        ai::Question {
            text: "どのサービスを再起動しますか".to_string(),
            options: vec![
                "nginx".to_string(),
                "redis".to_string(),
                "postgres".to_string(),
            ],
            multiple,
        }
    }

    #[test]
    fn question_answer_text_single_and_multiple() {
        let q = sample_question(false);
        assert_eq!(
            build_question_answer_text(&q, &[1], None),
            "質問「どのサービスを再起動しますか」への回答: redis"
        );
        let q = sample_question(true);
        assert_eq!(
            build_question_answer_text(&q, &[0, 2], None),
            "質問「どのサービスを再起動しますか」への回答: nginx, postgres"
        );
        assert_eq!(
            format_question_answer_display(&q, &[0, 2], None),
            "nginx, postgres"
        );
    }

    #[test]
    fn question_answer_text_none_selected_is_explicit() {
        // 複数選択で何も選ばず Enter = 「該当なし」として AI に送る (ユーザ指定)。
        let q = sample_question(true);
        assert_eq!(
            build_question_answer_text(&q, &[], None),
            "質問「どのサービスを再起動しますか」への回答: 該当なし(どの選択肢も選ばれませんでした)"
        );
        assert_eq!(format_question_answer_display(&q, &[], None), "(none)");
    }

    #[test]
    fn question_answer_text_other_free_input() {
        // 「その他」の自由入力は選択肢と区別して伝える。
        let q = sample_question(false);
        assert_eq!(
            build_question_answer_text(&q, &[], Some("memcached")),
            "質問「どのサービスを再起動しますか」への回答: その他(自由入力): memcached"
        );
        let q = sample_question(true);
        assert_eq!(
            build_question_answer_text(&q, &[0], Some("memcached")),
            "質問「どのサービスを再起動しますか」への回答: nginx, その他(自由入力): memcached"
        );
        assert_eq!(
            format_question_answer_display(&q, &[0], Some("memcached")),
            "nginx, memcached"
        );
        // 範囲外 index は無視 (パニックしない)。
        assert_eq!(format_question_answer_display(&q, &[9], None), "(none)");
    }

    #[test]
    fn confirm_open_prompt_is_abort_open_prompt() {
        // Ctrl+/ = 残り中止 (AI 問い合わせなし) + 対話終了後に aishプロンプトを開く。
        let rx = rx_with(vec![ui::InputEvent::Confirm(ui::ConfirmChoice::OpenPrompt)]);
        assert_eq!(wait_confirm_decision(&rx), ConfirmDecision::AbortOpenPrompt);
    }

    #[test]
    fn cancel_is_abort_no_ai() {
        // Ctrl+C / Ctrl+D 由来の ReadLineCancelled は AbortNoAi (AI 問い合わせなし)。
        let rx = rx_with(vec![ui::InputEvent::ReadLineCancelled]);
        assert_eq!(wait_confirm_decision(&rx), ConfirmDecision::AbortNoAi);
    }

    #[test]
    fn unrelated_events_are_ignored_until_decision() {
        let rx = rx_with(vec![
            ui::InputEvent::PtyData(vec![0x41]),
            ui::InputEvent::PassthroughEnded,
            ui::InputEvent::AiPrompt("hi".to_string()),
            ui::InputEvent::Confirm(ui::ConfirmChoice::Yes),
        ]);
        assert_eq!(wait_confirm_decision(&rx), ConfirmDecision::Run);
    }

    #[test]
    fn disconnected_channel_is_skip() {
        // 入力スレッド消滅 (退出間際) は Skip 扱い (旧実装の Err(_) => break false 互換)。
        let rx = rx_with(vec![]);
        assert_eq!(wait_confirm_decision(&rx), ConfirmDecision::Skip);
    }

    #[test]
    fn follow_up_matrix() {
        // {Completed, Quit, Abort} × {followup} × {executed 空/非空} の確定仕様を固定。
        let some = vec!["ls".to_string()];
        let none: Vec<String> = vec![];
        // Abort は常に no (実行済みがあっても AI に問わない)。
        assert!(!should_follow_up(&ExecOutcome::Abort, &some, true));
        assert!(!should_follow_up(&ExecOutcome::Abort, &none, true));
        assert!(!should_follow_up(&ExecOutcome::Abort, &some, false));
        // 確認プロンプトの Ctrl+/ (aishプロンプトを開く) も Abort と同じく常に no
        assert!(!should_follow_up(
            &ExecOutcome::AbortOpenPrompt,
            &some,
            true
        ));
        assert!(!should_follow_up(
            &ExecOutcome::AbortOpenPrompt,
            &none,
            true
        ));
        // executed 空は常に no。
        assert!(!should_follow_up(&ExecOutcome::Completed, &none, true));
        assert!(!should_follow_up(&ExecOutcome::Quit, &none, true));
        // followup=false は Quit でも no (一切 follow-up なしで一貫)。
        assert!(!should_follow_up(&ExecOutcome::Completed, &some, false));
        assert!(!should_follow_up(&ExecOutcome::Quit, &some, false));
        // 従来動作: 実行済みあり + followup=true のみ yes。
        assert!(should_follow_up(&ExecOutcome::Completed, &some, true));
        assert!(should_follow_up(&ExecOutcome::Quit, &some, true));
    }

    #[test]
    fn follow_up_text_distinguishes_quit_from_completed() {
        let executed = vec!["ls".to_string(), "df -h".to_string()];
        let quit = build_follow_up_text(&ExecOutcome::Quit, &executed);
        assert!(quit.contains("中止しました"));
        assert!(quit.contains("ls, df -h"));
        assert!(quit.contains("実行された分だけで分析"));
        let done = build_follow_up_text(&ExecOutcome::Completed, &executed);
        assert!(done.contains("実行したコマンド: ls, df -h"));
        assert!(done.contains("追加の操作が必要であれば提案"));
    }

    #[test]
    fn ai_error_message_names_backend_and_hints_login_or_limit() {
        let error = ai::AiError::NonZeroExit {
            stderr: "rate limit exceeded".to_string(),
            stdout: String::new(),
        };
        assert_eq!(
            format_ai_error(ai::BackendKind::Claude, &error),
            "[claude] AI CLI failed: rate limit exceeded\nPlease check your login or usage limit."
        );
    }

    #[test]
    fn ai_error_message_shows_cli_reported_reason_without_generic_hint() {
        // claude headless が stdout で報告した失敗理由はそのまま出し、汎用ヒントは足さない。
        let error = ai::AiError::CliReported {
            message: "Failed to authenticate: this login reached its time limit and cannot be \
                      renewed. Run `claude auth login` to sign in again"
                .to_string(),
        };
        assert_eq!(
            format_ai_error(ai::BackendKind::Claude, &error),
            "[claude] AI CLI failed: Failed to authenticate: this login reached its time limit \
             and cannot be renewed. Run `claude auth login` to sign in again"
        );
        // 復号済み文字列なので制御文字は caret 可視化する (改行は行区切りとして保つ)。
        let error = ai::AiError::CliReported {
            message: "line1\x1b[2Kx\nline2\rz".to_string(),
        };
        assert_eq!(
            format_ai_error(ai::BackendKind::Claude, &error),
            "[claude] AI CLI failed: line1^[[2Kx\nline2^Mz"
        );
    }

    #[test]
    fn ai_error_message_adds_login_hint_when_claude_suggests_slash_login() {
        // 実測 (2026-12): 未ログインの claude は `/login` を案内する。aish では効かないので補足。
        let error = ai::AiError::CliReported {
            message: "Not logged in · Please run /login".to_string(),
        };
        assert_eq!(
            format_ai_error(ai::BackendKind::Claude, &error),
            "[claude] AI CLI failed: Not logged in · Please run /login\n\
             /login does not work at the aish prompt. \
             Run `claude` in a local terminal and log in there."
        );
        // `claude auth login` を案内する文面 (期限切れ) は対処が既に正しいので補足しない。
        let error = ai::AiError::CliReported {
            message: "Failed to authenticate. Run `claude auth login` to sign in again".to_string(),
        };
        assert_eq!(
            format_ai_error(ai::BackendKind::Claude, &error),
            "[claude] AI CLI failed: Failed to authenticate. Run `claude auth login` to sign in again"
        );
    }

    #[test]
    fn mentions_login_command_matches_only_the_slash_command() {
        assert!(mentions_login_command("Not logged in · Please run /login"));
        assert!(mentions_login_command("/login"));
        assert!(mentions_login_command("Run `/login` first."));
        assert!(mentions_login_command("Please run /login."));
        assert!(mentions_login_command("try (/login) again"));
        // URL の一部・別コマンド・パスは対象外。
        assert!(!mentions_login_command("see https://example.com/login"));
        assert!(!mentions_login_command("run /login-status"));
        assert!(!mentions_login_command("open /login/callback"));
        assert!(!mentions_login_command("Run `claude auth login`"));
        assert!(!mentions_login_command(""));
    }

    #[test]
    fn claude_error_tag_extracts_marker() {
        assert_eq!(
            claude_error_tag(r#"[claude-code:unrecognized_model] {"model":"Opus 5"}"#),
            Some("unrecognized_model")
        );
        // 前置きテキストがあっても最初のマーカーを拾う。
        assert_eq!(
            claude_error_tag("AI CLI failed: [claude-code:rate_limit_reached] retry later"),
            Some("rate_limit_reached")
        );
        // マーカーなし / 空 tag / 不正文字入り tag は None。
        assert_eq!(claude_error_tag("plain error text"), None);
        assert_eq!(claude_error_tag("[claude-code:] {}"), None);
        assert_eq!(claude_error_tag("[claude-code:foo bar] x"), None);
        assert_eq!(claude_error_tag("[claude-code:unterminated"), None);
    }

    #[test]
    fn claude_error_hint_categorizes_known_tags() {
        assert!(claude_error_hint("unrecognized_model")
            .unwrap()
            .contains("/model"));
        assert!(claude_error_hint("model_not_found")
            .unwrap()
            .contains("/model"));
        for tag in [
            "authentication_failed",
            "login_required",
            "oauth_token_expired",
            "invalid_api_key",
            "billing_error",
        ] {
            assert!(claude_error_hint(tag).unwrap().contains("log in"), "{tag}");
        }
        for tag in [
            "rate_limit_reached",
            "usage_limit_reached",
            "quota_exceeded",
            "overloaded",
        ] {
            assert!(claude_error_hint(tag).unwrap().contains("limit"), "{tag}");
        }
        // 未知の種類はヒントなし (原文のみ表示)。
        assert_eq!(claude_error_hint("mystery_error"), None);
    }

    #[test]
    fn backend_name_confusion_hint_detects_model_as_backend() {
        // `--model grok` の取り違え: model 名が backend 名 → --ai grok を提案。
        let text = r#"[claude-code:unrecognized_model] {"model":"grok","query_source":"sdk"}"#;
        let hint = backend_name_confusion_hint(text).expect("grok は native backend 名");
        assert!(hint.contains("--ai grok"));
        assert!(hint.contains("not a model"));
        // 大小無視 (canonical 名で提案)。
        let text_up = r#"[claude-code:unrecognized_model] {"model":"Codex"}"#;
        assert!(backend_name_confusion_hint(text_up)
            .unwrap()
            .contains("--ai codex"));
        // 実在モデル名 (backend 名でない) は None。
        let real = r#"[claude-code:unrecognized_model] {"model":"opus-9000"}"#;
        assert_eq!(backend_name_confusion_hint(real), None);
        // JSON が無いエラーは None。
        assert_eq!(backend_name_confusion_hint("plain error, no json"), None);
    }

    #[test]
    fn ai_error_message_shows_claude_error_kind_with_hint() {
        let error = ai::AiError::NonZeroExit {
            stderr: r#"[claude-code:unrecognized_model] {"model":"Opus 5","query_source":"sdk"}"#
                .to_string(),
            stdout: String::new(),
        };
        assert_eq!(
            format_ai_error(ai::BackendKind::Claude, &error),
            "[claude] Claude Error: unrecognized_model\n\
             AI CLI failed: [claude-code:unrecognized_model] {\"model\":\"Opus 5\",\"query_source\":\"sdk\"}\n\
             The model name was not recognized. Check /model in aish, or \"model\" in ~/.claude/settings.json."
        );
    }

    #[test]
    fn ai_error_message_shows_unknown_claude_error_kind_without_hint() {
        let error = ai::AiError::NonZeroExit {
            stderr: "[claude-code:mystery_error] details here".to_string(),
            stdout: String::new(),
        };
        assert_eq!(
            format_ai_error(ai::BackendKind::Claude, &error),
            "[claude] Claude Error: mystery_error\n\
             AI CLI failed: [claude-code:mystery_error] details here"
        );
    }
}
