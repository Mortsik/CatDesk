use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Paragraph};

use crate::build_info;
use crate::palette::{Palette, TUI_PALETTE};
use crate::state::{ToolMode, UiLanguage};
use crate::tui::text::terminal_cell_width;

/// Header box with a title and the build version at the top right.
pub(crate) fn draw_tui_header(f: &mut Frame, area: Rect, palette: &Palette, title: &str) {
    draw_tui_header_inner(f, area, palette, title, true);
}

/// Header box with a title only; the version lives in the screen footer.
pub(crate) fn draw_tui_title(f: &mut Frame, area: Rect, palette: &Palette, title: &str) {
    draw_tui_header_inner(f, area, palette, title, false);
}

fn draw_tui_header_inner(
    f: &mut Frame,
    area: Rect,
    palette: &Palette,
    title: &str,
    show_version: bool,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(palette.border_type)
        .border_style(Style::default().fg(palette.border_fg));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let style = Style::default()
        .fg(palette.header_fg)
        .add_modifier(Modifier::BOLD);
    if !show_version {
        f.render_widget(Paragraph::new(format!("  {title}")).style(style), inner);
        return;
    }
    let version = format!(
        "{} ",
        build_info::version_label(build_info::VERSION, build_info::GIT_SHA)
    );
    let version_width = terminal_cell_width(&version) as u16;
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(0), Constraint::Length(version_width)])
        .split(inner);
    f.render_widget(
        Paragraph::new(format!("  {title}")).style(style),
        columns[0],
    );
    f.render_widget(
        Paragraph::new(version)
            .style(style)
            .alignment(Alignment::Right),
        columns[1],
    );
}

/// "CatDesk vX.Y.Z[+gSHA]" as shown in screen footers.
pub(crate) fn footer_version_label() -> String {
    format!(
        "CatDesk {}",
        build_info::version_label(build_info::VERSION, build_info::GIT_SHA)
    )
}

/// Right-align the version label on a one-row footer. It is drawn only when
/// `reserved_left` cells of shortcut text still fit to its left, so it
/// never overlaps the hints and never half-appears.
pub(crate) fn draw_footer_version(
    f: &mut Frame,
    row: Rect,
    palette: &Palette,
    reserved_left: usize,
) {
    let label = footer_version_label();
    let width = terminal_cell_width(&label);
    if row.height == 0 || usize::from(row.width) < reserved_left + width {
        return;
    }
    f.render_widget(
        Paragraph::new(Line::styled(label, Style::default().fg(palette.muted_fg))),
        Rect::new(row.right() - width as u16, row.y, width as u16, 1),
    );
}

fn draw_launcher_footer(f: &mut Frame, area: Rect, palette: &Palette, ui_language: UiLanguage) {
    let full = format!(
        "{}{}{}",
        ui_language.text("[s] Settings   [l] Language: ", "[s] 設定   [l] 語言："),
        ui_language.label(),
        ui_language.text("   [q] Quit", "   [q] 離開"),
    );
    let plain = ui_language.text(
        "[s] Settings   [l] Language   [q] Quit",
        "[s] 設定   [l] 語言   [q] 離開",
    );
    let compact = ui_language.text(
        "[s] Settings [l] Language [q] Quit",
        "[s] 設定 [l] 語言 [q] 離開",
    );
    let keys = "[s] [l] [q]";
    let inset = if usize::from(area.width) >= terminal_cell_width(keys) + 4 {
        2
    } else {
        0
    };
    let row = Rect::new(
        area.x + inset,
        area.y,
        area.width.saturating_sub(2 * inset),
        1,
    );
    let width = usize::from(row.width);
    let hints = [full.as_str(), plain, compact]
        .into_iter()
        .find(|hints| terminal_cell_width(hints) <= width)
        .unwrap_or(keys);
    f.render_widget(
        Paragraph::new(Line::styled(hints, Style::default().fg(palette.muted_fg))),
        row,
    );
    draw_footer_version(f, row, palette, terminal_cell_width(&full) + 2);
}

pub(crate) fn draw_mode_select(f: &mut Frame, tool_mode: ToolMode, ui_language: UiLanguage) {
    let palette = TUI_PALETTE;
    let area = f.area();
    let zh = ui_language.is_traditional_chinese();

    let block = Block::default()
        .title(Line::styled(
            ui_language.text(" Select mode ", " 選擇模式 "),
            Style::default()
                .fg(palette.title_fg)
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(palette.border_type)
        .border_style(Style::default().fg(palette.border_fg));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let key_style = Style::default()
        .fg(palette.key_fg)
        .add_modifier(Modifier::BOLD);
    let primary = Style::default().fg(palette.primary_fg);
    let muted = Style::default().fg(palette.muted_fg);
    let lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled("  [1] ", key_style),
            Span::styled(
                if zh {
                    "控制電腦   "
                } else {
                    "Control Computer   "
                },
                primary,
            ),
            Span::styled(
                if zh {
                    "(本機工具)"
                } else {
                    "(local tools)"
                },
                muted,
            ),
        ]),
        Line::from(vec![
            Span::styled("  [2] ", key_style),
            Span::styled(
                if zh {
                    "控制瀏覽器   "
                } else {
                    "Control Browser    "
                },
                primary,
            ),
            Span::styled("(chrome-devtools-mcp)", muted),
        ]),
        Line::from(vec![
            Span::styled("  [3] ", key_style),
            Span::styled(if zh { "兩者皆用" } else { "Both" }, primary),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                if zh {
                    "  工具模式："
                } else {
                    "  Tool mode: "
                },
                muted,
            ),
            Span::styled(tool_mode.label_for(ui_language), primary),
            Span::styled(
                if zh {
                    "（[s] 設定中變更）"
                } else {
                    " (change in [s] Settings)"
                },
                muted,
            ),
        ]),
    ];

    // Choices stay near the top; the shortcuts and version own the last row.
    let body = Rect {
        height: inner.height - 1,
        ..inner
    };
    f.render_widget(Paragraph::new(lines), body);
    draw_launcher_footer(
        f,
        Rect::new(inner.x, inner.bottom() - 1, inner.width, 1),
        &palette,
        ui_language,
    );
}

pub(crate) fn render_toast(f: &mut Frame, palette: Palette, msg: &str, pos: (u16, u16)) {
    let area = f.area();
    let (col, row) = pos;
    let label = format!(" {msg} ");
    let w = u16::try_from(terminal_cell_width(&label))
        .unwrap_or(u16::MAX)
        .min(area.width);
    let x = col.saturating_add(1).min(area.width.saturating_sub(w));
    let y = if row > 0 { row - 1 } else { row + 1 }.min(area.height.saturating_sub(1));
    let toast_area = Rect::new(x, y, w, 1);
    let toast_widget = Paragraph::new(label).style(
        Style::default()
            .bg(palette.toast_bg)
            .fg(palette.toast_fg)
            .add_modifier(Modifier::BOLD),
    );
    f.render_widget(toast_widget, toast_area);
}

/// Cross-module serialization for tests that collide on process-global state.
///
/// The test binary runs every module's tests in parallel threads of one
/// process, so two categories can race each other even though neither can
/// race within its own module:
///
/// * env mutators (linux_sandbox) temporarily rewrite `PATH`/`HOME` of the
///   whole test process while they hold their guard;
/// * child-process spawners (handoff git tests) resolve binaries such as
///   `git` through `PATH` at spawn time.
///
/// Interleaving the two breaks spawns with ENOENT mid-test, which surfaces as
/// `git.available == false` or a panic on a git setup `expect`. One shared
/// mutex serializes both sides; see `bd catdesk-cqq`.

pub(crate) fn centered_rect(percent_x: u16, height: u16, area: Rect) -> Rect {
    let width = area
        .width
        .saturating_mul(percent_x)
        .saturating_div(100)
        .max(44);
    let width = width.min(area.width.saturating_sub(2).max(1));
    let popup_height = height.min(area.height.saturating_sub(2).max(1));
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(popup_height) / 2;
    Rect::new(x, y, width, popup_height)
}

pub(crate) fn rect_contains(area: Rect, column: u16, row: u16) -> bool {
    column >= area.x
        && column < area.x.saturating_add(area.width)
        && row >= area.y
        && row < area.y.saturating_add(area.height)
}
