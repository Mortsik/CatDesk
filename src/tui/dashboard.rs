use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph, Wrap};
use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime};

use crate::CHATGPT_CONNECTOR_SETTINGS_URL;
use crate::mascot::{TUI_MASCOT_BLOCK_HEIGHT, TUI_MASCOT_BLOCK_WIDTH, render_tui_lines_fitting};
use crate::palette::{Palette, TUI_PALETTE};
use crate::perf_metrics;
use crate::state::AppState;
use crate::tui::chrome::{draw_tui_title, render_toast};
use crate::tui::flow::{
    FLOW_ROW_CELLS, active_bootstrap_status_flow, flow_bootstrap_status_lines,
    flow_lane_left_label, flow_lane_spans_sized, flow_turn_usage_spans, latest_flow_action,
    should_display_flow_row, should_show_connect_guide,
};
use crate::tui::layout::{DashboardPreference, Panel};
use crate::tui::layout_editor::{
    ATTACHED_MASCOT_MIN_WIDTH, DashboardPresentation, DashboardView, draw_keys_footer,
    draw_layout_editor_handles, draw_restore_dashboard_panel_menu,
};
use crate::tui::logs::MCP_URL_MASK;
use crate::tui::logs::{LogView, localize_log_message, mask_secret_log_message, wrap_log_message};
use crate::tui::sessions_graph::{SessionsGraphView, graph_fits, sessions_graph_lines};
use crate::tui::text::{
    mcp_url_reveal_bar_segments, mcp_url_reveal_seconds, pad_right_to_cell_width,
    terminal_cell_width, trim_line, wrap_spans,
};
use crate::tui::usage_table::usage_table_lines;

pub(crate) const STATUS_PANEL_HEIGHT: u16 = TUI_MASCOT_BLOCK_HEIGHT + 6;
/// Rows the classic status panel grows by on the dashboard so the sessions
/// graph fits under the status text when the terminal is tall enough.
const SESSIONS_GRAPH_EXTRA_HEIGHT: u16 = 4;
pub(crate) const STATUS_LABEL_WIDTH: usize = 13;
/// The one-line status flow row cuts the call name here.
const STATUS_CALL_CELLS: usize = 36;

/// Compact "time since the last tool call" for the request telemetry line:
/// `--` when nothing was observed yet, one decimal below 99 s, then `99+ s`.
pub(crate) fn format_last_tool_call_elapsed(
    last_tool_call_ms: Option<u128>,
    now_millis: u128,
) -> String {
    let Some(last_tool_call_ms) = last_tool_call_ms else {
        return "--".to_string();
    };
    let elapsed_ms = now_millis.saturating_sub(last_tool_call_ms);
    if elapsed_ms > 99_000 {
        "99+ s".to_string()
    } else {
        format!("{:.1} s", elapsed_ms as f64 / 1_000.0)
    }
}

/// Browser state dot. Explicit RGB keeps it readable on the monochrome palette.
fn browser_status_dot(app: &AppState, palette: &Palette) -> (&'static str, Color) {
    if app.devtools_running {
        ("●", Color::Rgb(115, 165, 135))
    } else if app.mode.browser_enabled() {
        ("○", Color::Rgb(188, 141, 94))
    } else {
        ("○", palette.muted_fg)
    }
}

/// Compact Browsers form for a short status panel: the state dot plus the
/// selected browser name (no debug target, no other browsers), appended to the
/// SYSTEM row. Returns nothing when even the dot does not fit in `room` cells.
fn browsers_compact_spans(app: &AppState, palette: &Palette, room: usize) -> Vec<Span<'static>> {
    let (dot, dot_color) = browser_status_dot(app, palette);
    // Separator (3) + dot (1) must fit; the name needs a space and a few cells.
    if room < 4 {
        return Vec::new();
    }
    let mut spans = vec![
        Span::raw("   "),
        Span::styled(dot, Style::default().fg(dot_color)),
    ];
    if let Some(browser) = app.selected_browser.as_ref()
        && room >= 4 + 1 + 4
    {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            trim_line(&browser.name, room - 4 - 1),
            Style::default().fg(palette.primary_fg),
        ));
    }
    spans
}

/// Single consolidated "Browsers" status row: a state dot (running / enabled
/// but not running / off), the selected browser (with its debug target only
/// for an active port target; the bridge connects by URL, never for "pipe")
/// and the other detected browsers, collapsing to " +N" when out of room.
pub(crate) fn status_browsers_line(
    app: &AppState,
    palette: &Palette,
    status_width: usize,
    label_style: Style,
) -> Line<'static> {
    const GAP: &str = "  ";
    let label = app.ui_language.text("Browsers", "瀏覽器");
    let selected = app.selected_browser.as_ref();
    let selected_text = selected.map_or_else(
        || "--".to_owned(),
        |browser| {
            if browser.remote_debug_active
                && let Some(target) = browser
                    .remote_debug_target
                    .as_deref()
                    .filter(|target| *target != "pipe")
            {
                format!("{} ({target})", browser.name)
            } else {
                browser.name.clone()
            }
        },
    );
    let others: Vec<_> = app
        .detected_browsers
        .iter()
        .filter(|browser| selected.is_none_or(|selected| browser.name != selected.name))
        .collect();
    let gap = terminal_cell_width(GAP);
    let others_width: usize = others
        .iter()
        .map(|browser| gap + terminal_cell_width(&browser.name))
        .sum();
    let (dot, dot_color) = browser_status_dot(app, palette);
    let dot_width = terminal_cell_width(dot) + 1;
    let selected_width = terminal_cell_width(&selected_text);
    let label_width =
        if STATUS_LABEL_WIDTH + 3 + dot_width + selected_width + others_width <= status_width {
            STATUS_LABEL_WIDTH
        } else {
            terminal_cell_width(label)
        };
    let value_width = status_width.saturating_sub(label_width + 3 + dot_width);
    let selected_text = trim_line(&selected_text, value_width);
    let mut remaining = value_width.saturating_sub(terminal_cell_width(&selected_text));
    let muted = Style::default().fg(palette.muted_fg);
    let mut spans = vec![
        Span::styled(
            format!("  {} ", pad_right_to_cell_width(label, label_width)),
            label_style,
        ),
        Span::styled(dot, Style::default().fg(dot_color)),
        Span::raw(" "),
        Span::styled(
            selected_text,
            if selected.is_some() {
                Style::default().fg(palette.primary_fg)
            } else {
                muted
            },
        ),
    ];

    let summarize = others_width > remaining;
    for (index, browser) in others.iter().enumerate() {
        let tail = others.len() - index - 1;
        let suffix_width = if summarize && tail > 0 {
            format!(" +{tail}").len()
        } else {
            0
        };
        let name_width = gap + terminal_cell_width(&browser.name);
        if name_width + suffix_width > remaining {
            let note = format!(" +{}", tail + 1);
            if note.len() <= remaining {
                spans.push(Span::styled(note, muted));
            }
            break;
        }
        spans.extend([
            Span::raw(GAP),
            Span::styled(
                browser.name.clone(),
                if browser.mcp_supported {
                    muted
                } else {
                    muted.add_modifier(Modifier::DIM)
                },
            ),
        ]);
        remaining -= name_width;
    }
    Line::from(spans)
}

/// The request flow row: this computer <-> ChatGPT Web lane (the lane part)
/// followed by the latest call and its turn usage.
struct FlowRow {
    lane: Vec<Span<'static>>,
    call: Vec<Span<'static>>,
    /// Empty while there is no turn to report on (idle placeholder).
    usage: Vec<Span<'static>>,
}

impl FlowRow {
    /// Everything on one line, as the status panel shows it.
    fn line(&self) -> Line<'static> {
        let mut spans = self.lane.clone();
        spans.push(Span::raw("   "));
        spans.extend(self.call.clone());
        if !self.usage.is_empty() {
            spans.push(Span::raw("   "));
            spans.extend(self.usage.clone());
        }
        Line::from(spans)
    }
}

/// How the two lane endpoints are written. The status row uses the full
/// names; the Router panel degrades them (and drops the indent) so a lane of
/// a few cells still fits the narrowest panel the layout allows.
#[derive(Clone, Copy)]
struct FlowLabels {
    indent: &'static str,
    /// Includes its trailing space.
    left: &'static str,
    right: &'static str,
}

impl FlowLabels {
    fn full(language: crate::state::UiLanguage) -> Self {
        Self {
            indent: "    ",
            left: flow_lane_left_label(language),
            right: "ChatGPT Web",
        }
    }

    /// Full names first, then Computer/Web, then PC/Web.
    fn tiers(language: crate::state::UiLanguage) -> [Self; 3] {
        [
            Self::full(language),
            Self {
                indent: "",
                left: language.text("Computer ", "電腦 "),
                right: "Web",
            },
            Self {
                indent: "",
                left: "PC ",
                right: "Web",
            },
        ]
    }

    /// Cells around the lane itself: indent, left label, the gap the lane
    /// carries after it, right label.
    fn overhead(&self) -> usize {
        terminal_cell_width(self.indent)
            + terminal_cell_width(self.left)
            + 1
            + terminal_cell_width(self.right)
    }
}

/// The shortest lane worth drawing in the Router panel.
const MIN_ROUTER_LANE_CELLS: usize = 6;

/// The flow row at a lane width, with the call name cut to `call_cells`
/// (the one-line status row keeps it short; the Router panel wraps instead).
/// It lives at the foot of the status text, or
/// in the Router panel once the layout gives the router its own panel.
fn dashboard_flow_row(
    app: &AppState,
    palette: &Palette,
    now_millis: u128,
    visible_flow_count: u16,
    labels: &FlowLabels,
    lane_cells: usize,
    call_cells: usize,
) -> Option<FlowRow> {
    let ui_language = app.ui_language;
    let computer_role_style = Style::default()
        .fg(if app.server_running {
            palette.success_fg
        } else {
            palette.muted_fg
        })
        .add_modifier(Modifier::BOLD);
    let chatgpt_role_style = Style::default()
        .fg(if app.remote_connected {
            palette.success_fg
        } else {
            palette.muted_fg
        })
        .add_modifier(Modifier::BOLD);
    let flow_meta_style = Style::default()
        .fg(palette.info_fg)
        .add_modifier(Modifier::BOLD);
    let lane_prefix = |lane: Vec<Span<'static>>| {
        let mut spans = vec![
            Span::styled(labels.indent, Style::default().fg(palette.muted_fg)),
            Span::styled(labels.left, computer_role_style),
        ];
        spans.extend(lane);
        spans.push(Span::styled(labels.right, chatgpt_role_style));
        spans
    };
    if visible_flow_count == 0 {
        let call_text = if app.remote_connected {
            ui_language.text("awaiting request", "等待請求")
        } else {
            ui_language.text("awaiting connection", "等待連線")
        };
        return Some(FlowRow {
            lane: lane_prefix(flow_lane_spans_sized(
                false, None, palette, now_millis, lane_cells,
            )),
            call: vec![Span::styled(call_text, flow_meta_style)],
            usage: Vec::new(),
        });
    }
    let flow = app
        .flows
        .iter()
        .find(|flow| should_display_flow_row(flow, app.remote_connected))?;
    let latest_action = latest_flow_action(flow);
    let call_text = trim_line(&latest_action, call_cells);
    let closing = flow.closing_started_ms.is_some();
    let lane_active = closing
        || !flow.anim_queue.is_empty()
        || (app.server_running && app.ngrok_running && app.remote_connected);
    let call = vec![Span::styled(call_text, flow_meta_style)];
    let usage = flow_turn_usage_spans(flow, ui_language, palette);
    Some(FlowRow {
        lane: lane_prefix(flow_lane_spans_sized(
            lane_active,
            Some(flow),
            palette,
            now_millis,
            lane_cells,
        )),
        call,
        usage,
    })
}

/// The compact Router content: the lane, then the call and the turn usage
/// wrapped to the panel width (styles kept). When the panel is too short the
/// parts go in a fixed order of importance instead of being clipped
/// mid-text: the lane always stays, a call that does not fit wrapped shows
/// as one shortened line, and the usage is dropped whole.
fn compact_router_lines(
    row: &FlowRow,
    labels: &FlowLabels,
    width: usize,
    height: usize,
) -> Vec<Line<'static>> {
    let indent = terminal_cell_width(labels.indent);
    let text_width = width.saturating_sub(indent).max(1);
    let indented = |line: Line<'static>| {
        let mut spans = vec![Span::raw(labels.indent)];
        spans.extend(line.spans);
        Line::from(spans)
    };
    let mut lines = vec![Line::from(row.lane.clone())];
    let mut room = height.saturating_sub(1);
    let call: Vec<Line<'static>> = wrap_spans(&row.call, text_width)
        .into_iter()
        .map(indented)
        .collect();
    if call.len() <= room {
        room -= call.len();
        lines.extend(call);
    } else if room > 0 {
        let style = row.call.first().map(|span| span.style).unwrap_or_default();
        let text: String = row.call.iter().map(|span| span.content.as_ref()).collect();
        lines.push(indented(Line::styled(trim_line(&text, text_width), style)));
        room -= 1;
    }
    let usage: Vec<Line<'static>> = wrap_spans(&row.usage, text_width)
        .into_iter()
        .map(indented)
        .collect();
    if usage.len() <= room {
        lines.extend(usage);
    }
    lines
}

/// The Router panel, shown as "Sessions": the sessions graph when it fits,
/// else the compact flow row. The internal panel name stays `Router` (and its
/// config value `router`) so saved layouts keep working.
fn draw_router_panel(
    f: &mut Frame,
    area: Rect,
    app: &AppState,
    palette: &Palette,
    now_millis: u128,
    visible_flow_count: u16,
) {
    let block = Block::default()
        .title(app.ui_language.text(" Sessions ", " 工作階段 "))
        .borders(Borders::ALL)
        .border_type(palette.border_type)
        .border_style(Style::default().fg(palette.border_fg));
    let content = block.inner(area).inner(Margin {
        horizontal: 1,
        vertical: 0,
    });
    f.render_widget(block, area);
    if content.width == 0 || content.height == 0 {
        return;
    }
    let width = usize::from(content.width);
    let language = app.ui_language;
    let graph = SessionsGraphView::pull(app, now_millis);
    if graph_fits(&graph, width, usize::from(content.height)) {
        let lines = sessions_graph_lines(&graph, content.width, content.height, now_millis);
        f.render_widget(Paragraph::new(lines), content);
        return;
    }
    let full_labels = FlowLabels::full(language);
    let Some(full) = dashboard_flow_row(
        app,
        palette,
        now_millis,
        visible_flow_count,
        &full_labels,
        FLOW_ROW_CELLS,
        usize::MAX,
    ) else {
        return;
    };
    let lines = if full.line().width() <= width {
        vec![full.line()]
    } else {
        // Too narrow for one line: degrade the endpoint names until a lane of
        // at least a few cells fits, and put the call below the lane.
        let tiers = FlowLabels::tiers(language);
        let labels = tiers
            .iter()
            .find(|labels| width >= labels.overhead() + MIN_ROUTER_LANE_CELLS)
            .unwrap_or(&tiers[2]);
        let cells = width
            .saturating_sub(labels.overhead())
            .clamp(MIN_ROUTER_LANE_CELLS, FLOW_ROW_CELLS);
        let Some(compact) = dashboard_flow_row(
            app,
            palette,
            now_millis,
            visible_flow_count,
            labels,
            cells,
            usize::MAX,
        ) else {
            return;
        };
        compact_router_lines(&compact, labels, width, usize::from(content.height))
    };
    let height = (lines.len() as u16).min(content.height);
    let rows = Rect {
        y: content.y + (content.height - height) / 2,
        height,
        ..content
    };
    f.render_widget(Paragraph::new(lines), rows);
}

pub(crate) fn draw_ui(
    f: &mut Frame,
    app: &AppState,
    active_job_count: usize,
    session_elapsed: Duration,
    log_scroll: usize,
    log_follow_tail: bool,
    log_view: &mut Option<LogView>,
    toast: Option<(&str, (u16, u16))>,
    mcp_url_reveal_remaining: Option<Duration>,
    log_secret_revealed_until: &HashMap<u64, Instant>,
    presentation: Option<DashboardPresentation<'_>>,
) {
    let palette = TUI_PALETTE;
    let editor = presentation
        .as_ref()
        .and_then(|presentation| presentation.editor);
    let saved_layout = presentation
        .as_ref()
        .and_then(|presentation| presentation.saved);
    let ui_language = app.ui_language;
    let area = f.area();
    let now_millis = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();

    let has_url = app.ngrok_url.is_some();
    let visible_flow_count = app
        .flows
        .iter()
        .filter(|flow| should_display_flow_row(flow, app.remote_connected))
        .count() as u16;
    let show_guide = should_show_connect_guide(app, now_millis);
    let show_flow_panel = !show_guide;
    let bootstrap_status_flow = active_bootstrap_status_flow(app, now_millis);
    // The layout preferences only apply to the dashboard itself, not to the
    // connect guide or the MCP bootstrap screen.
    let show_dashboard = !show_guide && bootstrap_status_flow.is_none();
    let logs_min_height = if show_guide { 3 } else { 5 };
    let max_status_height = area.height.saturating_sub(6 + logs_min_height).max(17);
    // Keep the main panel deterministic: mascot size must not drive layout.
    let default_status_height = (STATUS_PANEL_HEIGHT
        + if show_dashboard {
            SESSIONS_GRAPH_EXTRA_HEIGHT
        } else {
            0
        })
    .min(max_status_height);

    // The header sits on top and the keys box below the body; a classic
    // layout moves the keys box between the status and the logs instead.
    let frame_rows = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(0),
        Constraint::Length(3),
    ])
    .split(area);
    let body = frame_rows[1];
    let mut view = DashboardView::place(body, show_dashboard, saved_layout, editor);
    view.language = ui_language;
    let requested_layout = match editor {
        Some(editor) => editor.draft.as_ref(),
        None => saved_layout,
    };
    // A tiled layout that does not fit renders classic for now; the saved
    // preference is left alone and applies again once the terminal grows.
    let active_preference = requested_layout.filter(|pref| {
        show_dashboard && (!matches!(pref, DashboardPreference::Tiled(_)) || view.tiled.is_some())
    });
    let (header_area, status_area, keys_area, logs_area) = if view.tiled.is_some() {
        (
            frame_rows[0],
            view.panel(Panel::Status).unwrap_or_default(),
            frame_rows[2],
            view.panel(Panel::Logs).unwrap_or_default(),
        )
    } else {
        let status_height = view.classic_height.unwrap_or(default_status_height);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Length(status_height),
                Constraint::Length(3),
                Constraint::Min(logs_min_height),
            ])
            .split(area);
        (chunks[0], chunks[1], chunks[2], chunks[3])
    };
    let router_area = view.panel(Panel::Router);
    let detached_mascot = view.panel(Panel::Mascot);
    let show_attached_mascot = detached_mascot.is_none()
        && status_area.width >= ATTACHED_MASCOT_MIN_WIDTH
        && active_preference.is_none_or(DashboardPreference::allows_attached_mascot);
    let separate_mascot = show_attached_mascot && view.tiled.is_none();
    let mascot_columns = |container: Rect| {
        let width = active_preference
            .and_then(|pref| pref.attached_mascot_width(container.width))
            .unwrap_or(TUI_MASCOT_BLOCK_WIDTH);
        Layout::horizontal([Constraint::Min(0), Constraint::Length(width)]).split(container)
    };
    let status_columns = if separate_mascot {
        mascot_columns(status_area)
    } else {
        Layout::horizontal([Constraint::Min(0)]).split(status_area)
    };
    let status_title = if show_guide {
        ui_language.text(" What to do next? ", " 接下來怎麼做？ ")
    } else if bootstrap_status_flow.is_some() {
        ui_language.text(" MCP bootstrap ", " MCP 初始化 ")
    } else {
        ui_language.text(" Status ", " 狀態 ")
    };
    let status_block = Block::default()
        .title(status_title)
        .borders(Borders::ALL)
        .border_type(palette.border_type)
        .border_style(Style::default().fg(palette.border_fg));
    let status_outline = status_columns[0];
    let status_inner = status_block.inner(status_outline);
    // The attached Binagotchy either takes its own column beside a classic
    // status panel or sits inside the status border of a tiled one.
    let (status_slot, attached_mascot, attached_total_width) = if separate_mascot {
        (status_inner, Some(status_columns[1]), status_area.width)
    } else if show_attached_mascot {
        let inside = mascot_columns(status_inner);
        (inside[0], Some(inside[1]), status_inner.width)
    } else {
        (status_inner, None, 0)
    };
    view.status = status_slot;
    let status_content = status_slot.inner(if view.tiled.is_some() {
        Margin {
            horizontal: 1,
            vertical: 0,
        }
    } else {
        Margin {
            horizontal: 2,
            vertical: 1,
        }
    });

    // ── Header ── (the version label lives in the keys footer below)
    draw_tui_title(
        f,
        header_area,
        &palette,
        ui_language.text(
            "CatDesk - Turns ChatGPT Web into a coding agent =w=",
            "CatDesk - 讓 ChatGPT Web 變成程式代理 =w=",
        ),
    );

    // ── Status ──
    let mode_label = app.mode.label_for(ui_language);
    let tool_mode_label = app.tool_mode.label_for(ui_language);
    let full_mcp_url = app.public_mcp_url();
    let mcp_url_is_revealed = full_mcp_url.is_some() && mcp_url_reveal_remaining.is_some();
    let mcp_url = match (&full_mcp_url, mcp_url_is_revealed) {
        (Some(url), true) => url.clone(),
        (Some(_), false) => MCP_URL_MASK.to_string(),
        (None, _) => "--".to_string(),
    };
    let mcp_url_security_status = mcp_url_reveal_remaining.map(|remaining| {
        let seconds = mcp_url_reveal_seconds(remaining);
        if ui_language.is_traditional_chinese() {
            format!("[ 已顯示 {:>2}秒 ]", seconds)
        } else {
            format!("[ EXPOSED {:>2}s ]", seconds)
        }
    });
    let status_label_style = Style::default()
        .fg(palette.primary_fg)
        .add_modifier(Modifier::BOLD);
    let status_label = |label: &'static str| -> Span<'static> {
        Span::styled(
            format!("  {} ", pad_right_to_cell_width(label, STATUS_LABEL_WIDTH)),
            status_label_style,
        )
    };
    // Use the height the layout really grants: on short terminals the fixed
    // status height is squeezed by the logs minimum, and counting the
    // nominal one would clip the PERF/HOST tail instead of dropping blanks.
    let status_content_height = usize::from(status_content.height);
    let flow_block_lines = 1;
    // The Router panel owns the flow row once the layout gives it a panel;
    // otherwise the row stays at the foot of the status text.
    // Only the effective classic layout (including the temporary fallback of
    // a tiled layout that does not fit) embeds it; a tiled layout without a
    // Router panel shows no flow row at all.
    let show_flow_in_status = show_flow_panel && view.tiled.is_none();

    let muted_style = Style::default().fg(palette.muted_fg);
    let value_style = Style::default()
        .fg(palette.secondary_fg)
        .add_modifier(Modifier::BOLD);
    let health_style = |healthy: bool| {
        Style::default()
            .fg(if healthy {
                palette.success_fg
            } else {
                palette.danger_fg
            })
            .add_modifier(Modifier::BOLD)
    };
    // Width of the status text area: the status column (an attached mascot
    // takes its share beside it) minus borders and margins.
    let status_width = usize::from(status_content.width);
    // One bounded snapshot per redraw: copy under the lock, sort on the stack.
    let perf = perf_metrics::snapshot();

    let mut system_section: Vec<Line> = vec![
        Line::from(vec![
            status_label(ui_language.text("SYSTEM", "系統")),
            Span::styled("MCP ", muted_style),
            Span::styled(
                if app.server_running { "✓" } else { "×" },
                health_style(app.server_running),
            ),
            Span::styled("   NGROK ", muted_style),
            Span::styled(
                if app.ngrok_running { "✓" } else { "×" },
                health_style(app.ngrok_running),
            ),
            Span::styled(
                format!("   {} ", ui_language.text("MODE", "模式")),
                muted_style,
            ),
            Span::styled(mode_label, value_style),
            Span::styled(" / ", muted_style),
            Span::styled(tool_mode_label, value_style),
        ]),
        Line::from(vec![
            status_label(ui_language.text("ACTIVITY", "活動")),
            Span::styled(
                format!("{} ", ui_language.text("CHATS", "聊天")),
                muted_style,
            ),
            Span::styled(app.connected_chat_count().to_string(), value_style),
            Span::styled(
                format!("   {} ", ui_language.text("JOBS", "工作")),
                muted_style,
            ),
            Span::styled(active_job_count.to_string(), value_style),
            Span::styled(
                format!("   {} ", ui_language.text("last call", "最後呼叫")),
                muted_style,
            ),
            Span::styled(
                format_last_tool_call_elapsed(app.last_tool_call_ms, now_millis),
                value_style,
            ),
        ]),
    ];

    // Retry-storm warning on its own line, shown only once the same failure
    // class repeats (>1). It must be a separate line, not appended to
    // ACTIVITY: at the narrowest mascot layout (120 columns) the status
    // content is ~72 cells and an inlined `504×N tool@class` (81+) loses its
    // class suffix — @execution vs @queue must stay distinguishable. Like
    // the flow row below, it claims vertical space only while a storm is
    // live, so idle dashboards are unchanged.
    if let Some(streak) = app.worst_tool_timeout_streak() {
        system_section.push(Line::from(vec![
            status_label(ui_language.text("504 STREAK", "504 連續")),
            Span::styled(
                format!("504×{} ", streak.count),
                Style::default()
                    .fg(palette.danger_fg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                streak.tool.clone(),
                Style::default()
                    .fg(palette.warning_fg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("@{}", streak.reason), muted_style),
        ]));
    }

    let usage_section = usage_table_lines(app, now_millis, session_elapsed, &palette, ui_language);
    let perf_section: Vec<Line> = vec![
        Line::from(vec![
            status_label(ui_language.text("PERF", "效能")),
            Span::styled(perf_metrics::format_perf_line(&perf), value_style),
        ]),
        Line::from(vec![
            status_label(ui_language.text("HOST", "主機")),
            Span::styled(perf_metrics::format_system_line(&perf), muted_style),
        ]),
    ];

    // Blank separators between sections only while everything still fits,
    // including the flow row (blank + row) below; short terminals drop them
    // before losing the flow row or clipping the PERF/HOST tail.
    //
    // When the mandatory rows alone exceed the panel (short terminal,
    // expanded usage history, 504 streak), content degrades in a fixed
    // priority order so PERF/HOST at the bottom never get clipped:
    //   1. blank separators and the flow row go first (above);
    //   2. the Browsers row folds into a compact dot + name on the SYSTEM row;
    //   3. the USAGE table keeps its header and first row and loses its tail.
    // SYSTEM, ACTIVITY, the 504 streak line and PERF/HOST are never dropped.
    let mut system_section = system_section;
    let mut usage_section = usage_section;
    let browsers_line = status_browsers_line(app, &palette, status_width, status_label_style);
    let fixed_lines = system_section.len() + perf_section.len();
    let all_lines = fixed_lines + 1 + usage_section.len();
    if all_lines <= status_content_height {
        system_section.insert(1, browsers_line);
    } else {
        let room = status_width.saturating_sub(system_section[0].width());
        system_section[0]
            .spans
            .extend(browsers_compact_spans(app, &palette, room));
        let usage_room = status_content_height.saturating_sub(fixed_lines);
        usage_section.truncate(usage_room.max(2));
    }
    let sections = [system_section, usage_section, perf_section];
    let section_line_count: usize = sections.iter().map(Vec::len).sum();
    let flow_reserve = if show_flow_in_status { 2 } else { 0 };
    let separate_sections =
        section_line_count + sections.len() - 1 + flow_reserve <= status_content_height;
    let mut status_lines: Vec<Line> = Vec::with_capacity(section_line_count + sections.len());
    for (index, section) in sections.into_iter().enumerate() {
        if index > 0 && separate_sections {
            status_lines.push(Line::from(""));
        }
        status_lines.extend(section);
    }

    // The block under the status rows: the sessions graph when the room left
    // fits it (it is the first thing to shrink: the status rows and PERF/HOST
    // were laid out above and never give way to it), else the one-line flow row.
    let block_room = if show_flow_in_status {
        status_content_height.saturating_sub(status_lines.len() + 1)
    } else {
        0
    };

    // Screen row where the flow block starts, for the classic layout editor.
    let mut classic_router_start = None;
    if show_flow_in_status && block_room >= flow_block_lines {
        classic_router_start = Some(status_content.y.saturating_add(status_lines.len() as u16));
        status_lines.push(Line::from(""));
        let graph = SessionsGraphView::pull(app, now_millis);
        if graph_fits(&graph, status_width, block_room) {
            status_lines.extend(sessions_graph_lines(
                &graph,
                status_content.width,
                block_room as u16,
                now_millis,
            ));
        } else {
            let flow_row = dashboard_flow_row(
                app,
                &palette,
                now_millis,
                visible_flow_count,
                &FlowLabels::full(ui_language),
                FLOW_ROW_CELLS,
                STATUS_CALL_CELLS,
            );
            status_lines.extend(flow_row.map(|row| row.line()));
        }
    }

    if let Some(flow) = bootstrap_status_flow {
        status_lines = flow_bootstrap_status_lines(app, flow, &palette, now_millis);
    }

    let guide_step_style = Style::default()
        .fg(palette.title_fg)
        .add_modifier(Modifier::BOLD);
    let guide_text_style = Style::default().fg(palette.primary_fg);
    let guide_detail_style = Style::default().fg(palette.secondary_fg);
    let guide_strong_style = Style::default()
        .fg(palette.primary_fg)
        .add_modifier(Modifier::BOLD);
    let guide_separator_style = Style::default().fg(palette.secondary_fg);
    let guide_copyable_style = Style::default()
        .fg(palette.primary_fg)
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    let guide_lines = if show_guide {
        if app.is_returning_user {
            vec![
                Line::from(vec![
                    Span::styled("  ✅ ", guide_step_style),
                    Span::styled(
                        ui_language.text(
                            "Connection URL is fixed and ready!",
                            "連線 URL 已固定並準備完成！",
                        ),
                        guide_strong_style,
                    ),
                ]),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        ui_language.text("     You do ", "     你"),
                        guide_text_style,
                    ),
                    Span::styled(ui_language.text("NOT", "不需要"), guide_strong_style),
                    Span::styled(
                        ui_language.text(
                            " need to recreate the app in ChatGPT.",
                            "在 ChatGPT 裡重新建立 App。",
                        ),
                        guide_text_style,
                    ),
                ]),
                Line::from(""),
                Line::from(vec![Span::styled(
                    ui_language.text(
                        "     Simply go to your ChatGPT conversation and send a message.",
                        "     直接回到 ChatGPT 對話並傳送一則訊息即可。",
                    ),
                    guide_text_style,
                )]),
                Line::from(vec![Span::styled(
                    ui_language.text(
                        "     CatDesk will instantly connect and this screen will disappear.",
                        "     CatDesk 會立即連線，這個畫面也會自動消失。",
                    ),
                    guide_detail_style,
                )]),
            ]
        } else {
            vec![
                Line::from(vec![
                    Span::styled("  1. ", guide_step_style),
                    Span::styled(
                        ui_language.text("Open connector settings: ", "開啟 Connector 設定："),
                        guide_text_style,
                    ),
                    Span::styled(
                        ui_language.text("(click to copy)", "（點擊複製）"),
                        guide_detail_style,
                    ),
                ]),
                Line::from(vec![
                    Span::styled("     ", guide_text_style),
                    Span::styled(CHATGPT_CONNECTOR_SETTINGS_URL, guide_copyable_style),
                ]),
                Line::from(""),
                Line::from(vec![
                    Span::styled("  2. ", guide_step_style),
                    Span::styled(ui_language.text("Click ", "點擊 "), guide_text_style),
                    Span::styled("Create app", guide_strong_style),
                ]),
                Line::from(""),
                Line::from(vec![
                    Span::styled("  3. ", guide_step_style),
                    Span::styled(
                        ui_language.text("Fill in the form: ", "填寫表單："),
                        guide_text_style,
                    ),
                    Span::styled(
                        ui_language.text("(URL reveals before copy)", "（複製前會顯示 URL）"),
                        guide_detail_style,
                    ),
                ]),
                Line::from(vec![
                    Span::styled(
                        ui_language.text("     Name          ", "     名稱          "),
                        guide_detail_style,
                    ),
                    Span::styled(" │ ", guide_separator_style),
                    Span::styled("CatDesk", guide_copyable_style),
                ]),
                {
                    let mut spans = vec![
                        Span::styled(
                            ui_language.text("     MCP Server URL", "     MCP 伺服器 URL"),
                            guide_detail_style,
                        ),
                        Span::styled(" │ ", guide_separator_style),
                        Span::styled(
                            mcp_url.clone(),
                            if mcp_url_is_revealed {
                                guide_copyable_style
                            } else {
                                guide_detail_style
                            },
                        ),
                    ];
                    if has_url {
                        spans.push(Span::raw("  "));
                        let security_text = mcp_url_security_status
                            .as_deref()
                            .unwrap_or(ui_language.text("Click to reveal", "點擊顯示"));
                        let security_color = match mcp_url_reveal_remaining {
                            Some(remaining) if mcp_url_reveal_seconds(remaining) <= 3 => {
                                palette.danger_fg
                            }
                            Some(_) => palette.warning_fg,
                            None => palette.muted_fg,
                        };
                        spans.push(Span::styled(
                            security_text.to_string(),
                            Style::default()
                                .fg(security_color)
                                .add_modifier(Modifier::BOLD),
                        ));
                        if let Some(remaining) = mcp_url_reveal_remaining {
                            let (remaining_bar, elapsed_bar) =
                                mcp_url_reveal_bar_segments(remaining);
                            spans.push(Span::raw("  "));
                            spans.push(Span::styled(
                                remaining_bar,
                                Style::default()
                                    .fg(security_color)
                                    .add_modifier(Modifier::BOLD),
                            ));
                            spans.push(Span::styled(
                                elapsed_bar,
                                Style::default().fg(palette.muted_fg),
                            ));
                        }
                    }
                    Line::from(spans)
                },
                Line::from(vec![
                    Span::styled(
                        ui_language.text("     Authentication", "     驗證方式"),
                        guide_detail_style,
                    ),
                    Span::styled(" │ ", guide_separator_style),
                    Span::styled("None", guide_copyable_style),
                ]),
                Line::from(""),
                Line::from(vec![
                    Span::styled("  4. ", guide_step_style),
                    Span::styled(ui_language.text("Click ", "點擊 "), guide_text_style),
                    Span::styled("I understand and want to continue", guide_strong_style),
                ]),
                Line::from(""),
                Line::from(vec![
                    Span::styled("  5. ", guide_step_style),
                    Span::styled(ui_language.text("Click ", "點擊 "), guide_text_style),
                    Span::styled("Create", guide_strong_style),
                ]),
            ]
        }
    } else {
        Vec::new()
    };
    if show_guide {
        status_lines = guide_lines;
    }

    f.render_widget(status_block, status_outline);
    if let Some(mascot_area) = detached_mascot.or(attached_mascot) {
        let mascot_block = Block::default()
            .title(" Binagotchy ")
            .borders(Borders::ALL)
            .border_type(palette.border_type)
            .border_style(Style::default().fg(palette.border_fg));
        let mascot_inner = mascot_block.inner(mascot_area);
        f.render_widget(mascot_block, mascot_area);
        // Shrinks to fit a small panel, never scales up past the art itself.
        let mascot = Paragraph::new(render_tui_lines_fitting(
            app.mascot.current_tui_frame(now_millis),
            mascot_inner.width,
            mascot_inner.height,
        ))
        .alignment(Alignment::Center);
        f.render_widget(mascot, mascot_inner);
        view.mascot_rendered = mascot_inner.width > 0 && mascot_inner.height > 0;
    }

    view.set_classic_handles(status_outline, logs_area, classic_router_start);
    if editor.is_some()
        && show_dashboard
        && let Some(area) = attached_mascot
    {
        view.set_attached_mascot_handle(area, attached_total_width);
    }
    let status = if show_guide || bootstrap_status_flow.is_some() {
        Paragraph::new(status_lines).wrap(Wrap { trim: false })
    } else {
        Paragraph::new(status_lines)
    };
    f.render_widget(status, status_content);
    if let Some(area) = router_area {
        draw_router_panel(f, area, app, &palette, now_millis, visible_flow_count);
    }

    // ── Logs ──
    if logs_area.width == 0 || logs_area.height == 0 {
        *log_view = None;
    } else {
        const LOG_PREFIX_WIDTH: usize = 16;
        let log_content_width = logs_area.width.saturating_sub(2) as usize;
        let message_width = log_content_width.saturating_sub(LOG_PREFIX_WIDTH).max(1);
        let mut log_rows: Vec<(u64, ListItem<'static>)> = Vec::new();
        for entry in &app.logs {
            let color = match entry.level {
                "ERROR" => palette.danger_fg,
                "WARN" => palette.warning_fg,
                _ => palette.muted_fg,
            };
            let message = mask_secret_log_message(
                &entry.message,
                log_secret_revealed_until.contains_key(&entry.id),
            );
            let message = localize_log_message(&message, ui_language);
            let wrapped = wrap_log_message(&message, message_width);
            for (index, line) in wrapped.into_iter().enumerate() {
                let item = if index == 0 {
                    ListItem::new(Line::from(vec![
                        Span::styled(
                            format!(" {} ", entry.time),
                            Style::default().fg(palette.muted_fg),
                        ),
                        Span::styled(format!("{:5} ", entry.level), Style::default().fg(color)),
                        Span::styled(line, Style::default().fg(palette.primary_fg)),
                    ]))
                } else {
                    ListItem::new(Line::from(vec![
                        Span::raw(" ".repeat(LOG_PREFIX_WIDTH)),
                        Span::styled(line, Style::default().fg(palette.primary_fg)),
                    ]))
                };
                log_rows.push((entry.id, item));
            }
        }

        let visible_height = logs_area.height.saturating_sub(2) as usize;
        let total = log_rows.len();
        let max_scroll = total.saturating_sub(visible_height);
        let effective_scroll = if log_follow_tail {
            max_scroll
        } else {
            log_scroll.min(max_scroll)
        };
        let visible_log_ids = log_rows
            .iter()
            .skip(effective_scroll)
            .take(visible_height)
            .map(|(log_id, _)| *log_id)
            .collect();
        *log_view = Some(LogView {
            max_scroll,
            effective_scroll,
            area: logs_area,
            visible_log_ids,
        });
        let visible_items: Vec<ListItem> = log_rows
            .into_iter()
            .skip(effective_scroll)
            .take(visible_height)
            .map(|(_, item)| item)
            .collect();
        let logs = List::new(visible_items).block(
            Block::default()
                .title(ui_language.text(" Logs ", " 紀錄 "))
                .borders(Borders::ALL)
                .border_type(palette.border_type)
                .border_style(Style::default().fg(palette.border_fg)),
        );
        f.render_widget(logs, logs_area);
    }

    // ── Layout editor handles, keys box, restore menu ──
    if let Some(editor) = editor {
        draw_layout_editor_handles(f, &view, editor, ui_language, Instant::now());
    }
    draw_keys_footer(f, keys_area, &palette, ui_language, &view, editor);
    if let Some(editor) = editor {
        draw_restore_dashboard_panel_menu(f, editor, ui_language);
    }
    if let Some(presentation) = presentation {
        *presentation.view = view;
    }

    // ── Floating toast (top-most layer) ──
    if let Some((msg, pos)) = toast {
        render_toast(f, palette, msg, pos);
    }
}

#[cfg(test)]
mod router_tests {
    use super::{FlowLabels, FlowRow, compact_router_lines};
    use ratatui::text::Span;

    fn row(call: &str, usage: &str) -> FlowRow {
        FlowRow {
            lane: vec![Span::raw("PC ────── Web")],
            call: vec![Span::raw(call.to_string())],
            usage: if usage.is_empty() {
                Vec::new()
            } else {
                vec![Span::raw(usage.to_string())]
            },
        }
    }

    fn texts(lines: &[ratatui::text::Line<'static>]) -> Vec<String> {
        lines.iter().map(|line| line.to_string()).collect()
    }

    #[test]
    fn compact_router_drops_parts_in_priority_order_instead_of_clipping() {
        let labels = FlowLabels::tiers(crate::state::UiLanguage::English)[1];
        let row = row(
            "search_workspace_files_for_symbols",
            "↓REQ 1.2K ↑RES 56.8K $0.05",
        );
        // Plenty of room: lane, the wrapped call (two lines at 25 cells), usage.
        let all = texts(&compact_router_lines(&row, &labels, 25, 8));
        assert_eq!(all[0], "PC ────── Web");
        assert!(
            all[1..]
                .join("")
                .replace(' ', "")
                .contains("search_workspace_files_for_symbols")
        );
        assert!(all.join(" ").contains("↓REQ 1.2K ↑RES 56.8K"), "{all:?}");
        assert!(all.join(" ").contains("$0.05"), "{all:?}");
        // One row short of everything: the usage goes, the call stays whole.
        let no_usage = texts(&compact_router_lines(&row, &labels, 25, 3));
        assert_eq!(no_usage.len(), 3, "{no_usage:?}");
        assert!(!no_usage.join(" ").contains("REQ"), "{no_usage:?}");
        assert!(
            no_usage[1..]
                .join("")
                .contains("search_workspace_files_for_symbols")
        );
        // Not even room for the wrapped call: one shortened line, no usage.
        let short = texts(&compact_router_lines(&row, &labels, 25, 2));
        assert_eq!(short.len(), 2, "{short:?}");
        assert!(short[1].ends_with("..."), "{short:?}");
        // Lane only.
        assert_eq!(compact_router_lines(&row, &labels, 25, 1).len(), 1);
    }
}
