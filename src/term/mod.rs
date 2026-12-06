//! Platform 層: 端末の低レベル操作を OS 別実装に隔離する。
//!
//! ここに置くのは raw mode 設定/復元・poll 付き stdin 読み・端末サイズ・DSR・
//! リサイズ検出・Ctrl+C 検出・PID 生存確認・ローカル TZ オフセットのみ。
//! UI ロジック (描画・framing・キー判定) は ui.rs / input.rs に置き、
//! プラットフォーム依存操作は必ずこのモジュール経由で行う。
//!
//! Unix 実装 (unix.rs) は ui.rs / main.rs / ai/common.rs からの**純移動**
//! (termios フラグ・poll timeout・DSR 80ms/10ms・EINTR 処理はロジック不変)。
//! Windows 実装 (windows.rs) は Console API + VT モード。

use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

/// 実端末の現在 cursor 位置 (row, col。1 始まり、ビューポート相対) を返す。
/// Windows: Console API (`GetConsoleScreenBufferInfo`) で stdin を消費せず即時取得
/// (conpty_sync の再同期用。DSR と違い応答待ちやユーザ入力との混線がない)。
/// Unix: 常に None (ConPTY の二重画面モデル問題が存在せず再同期不要のため、
/// conpty_sync を no-op にする意図的なスタブ。unix.rs は純移動維持のため触らない)。
#[cfg(unix)]
pub fn cursor_position() -> Option<(u16, u16)> {
    None
}

/// 端末リサイズ通知フラグ。
/// unix: SIGWINCH handler が立てる / windows: 入力ポンプの WINDOW_BUFFER_SIZE_EVENT が立てる。
static RESIZE_RECEIVED: AtomicBool = AtomicBool::new(false);

/// リサイズ発生を記録する (シグナルハンドラ / 入力ポンプから呼ばれる)。
pub fn record_resize() {
    RESIZE_RECEIVED.store(true, Ordering::Relaxed);
}

/// リサイズフラグを取得してクリアする (platform 実装の `check_and_clear_resize` が使う)。
fn take_resize_flag() -> bool {
    RESIZE_RECEIVED.swap(false, Ordering::Relaxed)
}

/// DSR (Device Status Report) `\x1b[6n` の応答 `\x1b[{row};{col}R` をパースする。
/// 受信バッファの末尾が `R` で、**最後の** `[` 以降に `{row};{col}` の形が含まれること。
/// 最初の `[` を起点にすると、応答より先にユーザが打った矢印キー (`\x1b[A`) や
/// フォーカス通知 (`\x1b[I`) が混ざったときに `A\x1b[12;20` を数値化しようとして失敗し、
/// カーソル復元位置が最下行フォールバックへ飛ぶ (2026-12 Neon レビュー指摘)。
fn parse_dsr_response(buf: &[u8]) -> Option<(u16, u16)> {
    if !buf.ends_with(b"R") {
        return None;
    }
    let lb = buf.iter().rposition(|&b| b == b'[')?;
    let body = &buf[lb + 1..buf.len() - 1];
    let s = std::str::from_utf8(body).ok()?;
    let (r, c) = s.split_once(';')?;
    Some((r.trim().parse().ok()?, c.trim().parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_dsr_response_typical() {
        assert_eq!(parse_dsr_response(b"\x1b[24;10R"), Some((24, 10)));
    }

    #[test]
    fn parse_dsr_response_single_digit() {
        assert_eq!(parse_dsr_response(b"\x1b[1;1R"), Some((1, 1)));
    }

    #[test]
    fn parse_dsr_response_large_terminal() {
        assert_eq!(parse_dsr_response(b"\x1b[200;500R"), Some((200, 500)));
    }

    #[test]
    fn parse_dsr_response_with_leading_garbage() {
        // ユーザがキーを打って混入したバイトが前に付くケース。最後の `[` を起点に
        // するので、手前のバイトは何であっても捨てられる。
        assert_eq!(parse_dsr_response(b"x\x1b[24;10R"), Some((24, 10)));
    }

    #[test]
    fn parse_dsr_response_with_leading_escape_sequences() {
        // 応答より先に矢印キー (`\x1b[A`) やフォーカス通知 (`\x1b[I`) が届いたケース。
        // 手前のシーケンスにも `[` があるが、応答本体は最後の `[` 以降。
        assert_eq!(parse_dsr_response(b"\x1b[A\x1b[12;20R"), Some((12, 20)));
        assert_eq!(parse_dsr_response(b"\x1b[I\x1b[A\x1b[3;7R"), Some((3, 7)));
    }

    #[test]
    fn parse_dsr_response_missing_terminator() {
        assert_eq!(parse_dsr_response(b"\x1b[24;10"), None);
    }

    #[test]
    fn parse_dsr_response_missing_bracket() {
        assert_eq!(parse_dsr_response(b"24;10R"), None);
    }

    #[test]
    fn parse_dsr_response_non_numeric() {
        assert_eq!(parse_dsr_response(b"\x1b[abc;def R"), None);
    }

    #[test]
    fn parse_dsr_response_empty() {
        assert_eq!(parse_dsr_response(b""), None);
    }
}
