//! Pure helpers for the dashboard's pointer and scroll input, kept out of the
//! event loop so the rules can be tested without a terminal.

use crossterm::event::{KeyCode, MouseEventKind};
use ratatui::layout::Rect;

use crate::tui::chrome::rect_contains;
use crate::tui::logs::{LogView, extract_from_screen};

/// A scroll request for the log view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LogScrollInput {
    Up,
    Down,
    End,
}

impl LogScrollInput {
    pub(crate) fn from_key(code: KeyCode) -> Option<Self> {
        match code {
            KeyCode::Up => Some(Self::Up),
            KeyCode::Down => Some(Self::Down),
            KeyCode::End => Some(Self::End),
            _ => None,
        }
    }

    pub(crate) fn from_mouse(kind: MouseEventKind) -> Option<Self> {
        match kind {
            MouseEventKind::ScrollUp => Some(Self::Up),
            MouseEventKind::ScrollDown => Some(Self::Down),
            _ => None,
        }
    }
}

/// Apply one scroll request against the last drawn log view. Without a log
/// view (the layout has no Logs panel) there is nothing to scroll, and the
/// scroll state stays exactly as it was.
pub(crate) fn apply_log_scroll(
    input: LogScrollInput,
    view: Option<&LogView>,
    scroll: &mut usize,
    follow_tail: &mut bool,
) {
    let Some(view) = view else {
        return;
    };
    match input {
        LogScrollInput::Up => {
            if *follow_tail {
                *follow_tail = false;
                *scroll = view.effective_scroll.saturating_sub(1);
            } else {
                *scroll = scroll.saturating_sub(1);
            }
        }
        LogScrollInput::Down => {
            if !*follow_tail {
                *scroll = (*scroll + 1).min(view.max_scroll);
                if *scroll >= view.max_scroll {
                    *follow_tail = true;
                }
            }
        }
        LogScrollInput::End => {
            *follow_tail = true;
            *scroll = view.max_scroll;
        }
    }
}

/// The text of the clicked screen row, but only when the click lands inside
/// the Status text area: other panels (Router, Logs, the mascot) can show
/// similar text and must never trigger status actions such as revealing the
/// MCP URL.
pub(crate) fn status_click_line(
    status: Rect,
    screen_lines: &[String],
    column: u16,
    row: u16,
) -> String {
    if !rect_contains(status, column, row) {
        return String::new();
    }
    extract_from_screen(
        screen_lines,
        (status.x, row),
        (status.right().saturating_sub(1), row),
    )
}

/// What a click on a Status row does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatusRowAction {
    OpenConnectorSettings,
    RevealMcpUrl,
    Copy(&'static str),
}

/// Classify the text of a clicked Status row. An empty row (a click outside
/// the Status area) maps to nothing.
pub(crate) fn classify_status_row(line: &str, mcp_url: Option<&str>) -> Option<StatusRowAction> {
    if line.contains("chatgpt.com/apps") {
        return Some(StatusRowAction::OpenConnectorSettings);
    }
    if let Some(url) = mcp_url {
        let prefix = &url[..url.len().min(30)];
        if line.contains("MCP Server URL")
            || line.contains("MCP 伺服器 URL")
            || line.contains(prefix)
        {
            return Some(StatusRowAction::RevealMcpUrl);
        }
    }
    if line.contains('\u{2502}') {
        if line.contains("Name") || line.contains("名稱") {
            return Some(StatusRowAction::Copy("CatDesk"));
        }
        if line.contains("Authentication") || line.contains("驗證方式") {
            return Some(StatusRowAction::Copy("None"));
        }
    }
    None
}
