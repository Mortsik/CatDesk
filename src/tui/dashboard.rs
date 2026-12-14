use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph, Wrap};
use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime};

use crate::CHATGPT_CONNECTOR_SETTINGS_URL;
use crate::mascot::{TUI_MASCOT_BLOCK_HEIGHT, TUI_MASCOT_BLOCK_WIDTH, render_tui_lines};
use crate::palette::{Palette, TUI_PALETTE};
use crate::perf_metrics;
use crate::state::{AppState, FlowLane};
use crate::tui::chrome::{draw_footer_version, draw_tui_title, render_toast};
use crate::tui::flow::{
    active_bootstrap_status_flow, flow_bootstrap_status_lines, flow_lane_left_label,
    flow_lane_spans, flow_turn_usage_spans, latest_flow_action, should_display_flow_row,
    should_show_connect_guide,
};
use crate::tui::logs::MCP_URL_MASK;
use crate::tui::logs::{LogView, localize_log_message, mask_secret_log_message, wrap_log_message};
use crate::tui::text::{
    mcp_url_reveal_bar_segments, mcp_url_reveal_seconds, pad_right_to_cell_width,
    terminal_cell_width, trim_line,
};
use crate::tui::usage_table::usage_table_lines;

pub(crate) const STATUS_PANEL_HEIGHT: u16 = TUI_MASCOT_BLOCK_HEIGHT + 6;
pub(crate) const STATUS_LABEL_WIDTH: usize = 13;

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
) {
    let palette = TUI_PALETTE;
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
    let logs_min_height = if show_guide { 3 } else { 5 };
    let max_status_height = area.height.saturating_sub(6 + logs_min_height).max(17);
    // Keep the main panel deterministic: mascot size must not drive layout.
    let status_height = STATUS_PANEL_HEIGHT.min(max_status_height);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(status_height),
            Constraint::Length(3),
            Constraint::Min(logs_min_height),
        ])
        .split(area);

    // ── Header ── (the version label lives in the keys footer below)
    draw_tui_title(
        f,
        chunks[0],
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
    let lane_for = |active: bool, flow: Option<&FlowLane>| -> Vec<Span<'static>> {
        flow_lane_spans(active, flow, &palette, now_millis)
    };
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
    let status_content_height = chunks[1].height.saturating_sub(4) as usize;
    let flow_block_lines = 1;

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
    // Width of the status text area: the status column (the mascot column
    // takes its fixed share from 120 columns up) minus borders and margins.
    let status_width = usize::from(
        if area.width >= 120 {
            area.width.saturating_sub(TUI_MASCOT_BLOCK_WIDTH)
        } else {
            area.width
        }
        .saturating_sub(2 + 4),
    );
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
    let flow_reserve = if show_flow_panel { 2 } else { 0 };
    let separate_sections =
        section_line_count + sections.len() - 1 + flow_reserve <= status_content_height;
    let mut status_lines: Vec<Line> = Vec::with_capacity(section_line_count + sections.len());
    for (index, section) in sections.into_iter().enumerate() {
        if index > 0 && separate_sections {
            status_lines.push(Line::from(""));
        }
        status_lines.extend(section);
    }

    let visible_flow_slots = if show_flow_panel {
        status_content_height.saturating_sub(status_lines.len() + 1) / flow_block_lines.max(1)
    } else {
        0
    };

    if show_flow_panel && visible_flow_slots > 0 {
        status_lines.push(Line::from(""));
        if visible_flow_count == 0 {
            let call_text = if app.remote_connected {
                ui_language.text("awaiting request", "等待請求")
            } else {
                ui_language.text("awaiting connection", "等待連線")
            };
            let lane = lane_for(false, None);
            let mut row = vec![
                Span::styled("    ", Style::default().fg(palette.muted_fg)),
                Span::styled(flow_lane_left_label(ui_language), computer_role_style),
            ];
            row.extend(lane);
            row.push(Span::styled("ChatGPT Web", chatgpt_role_style));
            row.push(Span::raw("   "));
            row.push(Span::styled(call_text, flow_meta_style));
            status_lines.push(Line::from(row));
        } else if let Some(flow) = app
            .flows
            .iter()
            .find(|flow| should_display_flow_row(flow, app.remote_connected))
        {
            let latest_action = latest_flow_action(flow);
            let call_text = trim_line(&latest_action, 36);
            let closing = flow.closing_started_ms.is_some();
            let lane_active = closing
                || !flow.anim_queue.is_empty()
                || (app.server_running && app.ngrok_running && app.remote_connected);
            let lane = lane_for(lane_active, Some(flow));
            let mut row = vec![
                Span::styled("    ", Style::default().fg(palette.muted_fg)),
                Span::styled(flow_lane_left_label(ui_language), computer_role_style),
            ];
            row.extend(lane);
            row.push(Span::styled("ChatGPT Web", chatgpt_role_style));
            row.push(Span::raw("   "));
            row.push(Span::styled(call_text, flow_meta_style));
            row.push(Span::raw("   "));
            row.extend(flow_turn_usage_spans(flow, ui_language, &palette));
            status_lines.push(Line::from(row));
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

    let show_mascot = area.width >= 120;
    let status_columns = if show_mascot {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Min(0),
                Constraint::Length(TUI_MASCOT_BLOCK_WIDTH),
            ])
            .split(chunks[1])
    } else {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(0)])
            .split(chunks[1])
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
    let status_inner = status_block.inner(status_columns[0]);
    f.render_widget(status_block, status_columns[0]);
    if show_mascot {
        let mascot_block = Block::default()
            .title(" Binagotchy ")
            .borders(Borders::ALL)
            .border_type(palette.border_type)
            .border_style(Style::default().fg(palette.border_fg));
        let mascot_inner = mascot_block.inner(status_columns[1]);
        f.render_widget(mascot_block, status_columns[1]);
        let mascot = Paragraph::new(render_tui_lines(
            app.mascot.current_tui_frame(now_millis),
            mascot_inner.height,
        ))
        .alignment(Alignment::Center);
        f.render_widget(mascot, mascot_inner);
    }

    let status_content = status_inner.inner(Margin {
        horizontal: 2,
        vertical: 1,
    });
    let status = if show_guide || bootstrap_status_flow.is_some() {
        Paragraph::new(status_lines).wrap(Wrap { trim: false })
    } else {
        Paragraph::new(status_lines)
    };
    f.render_widget(status, status_content);

    // ── Keys ──
    let key_spans = vec![
        Span::styled("  [q]", Style::default().fg(palette.danger_fg)),
        Span::raw(ui_language.text(" Quit  ", " 離開  ")),
        Span::styled("[Up/Down/Wheel]", Style::default().fg(palette.key_fg)),
        Span::raw(ui_language.text(" Scroll  ", " 捲動  ")),
        Span::styled("[End]", Style::default().fg(palette.key_fg)),
        Span::raw(ui_language.text(" Latest  ", " 最新  ")),
        Span::styled("[e]", Style::default().fg(palette.key_fg)),
        Span::raw(ui_language.text(" Export logs  ", " 匯出紀錄  ")),
        // One short label for both states keeps the bar within 80 columns.
        Span::styled("[u]", Style::default().fg(palette.key_fg)),
        Span::raw(ui_language.text(" History", " 用量歷史")),
    ];
    let keys_line = Line::from(key_spans);
    let keys_width = keys_line.width();
    let keys = Paragraph::new(keys_line).block(
        Block::default()
            .title(ui_language.text(" Keys ", " 按鍵 "))
            .borders(Borders::ALL)
            .border_type(palette.border_type)
            .border_style(Style::default().fg(palette.border_fg)),
    );
    f.render_widget(keys, chunks[2]);
    let keys_inner = Rect::new(
        chunks[2].x + 1,
        chunks[2].y + 1,
        chunks[2].width.saturating_sub(2),
        chunks[2].height.saturating_sub(2).min(1),
    );
    // Mirror the two-cell left padding of the shortcut text on the right.
    let keys_row = Rect {
        width: keys_inner.width.saturating_sub(2),
        ..keys_inner
    };
    draw_footer_version(f, keys_row, &palette, keys_width + 1);

    // ── Logs ──
    const LOG_PREFIX_WIDTH: usize = 16;
    let log_content_width = chunks[3].width.saturating_sub(2) as usize;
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

    let visible_height = chunks[3].height.saturating_sub(2) as usize;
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
        area: chunks[3],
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
    f.render_widget(logs, chunks[3]);

    // ── Floating toast (top-most layer) ──
    if let Some((msg, pos)) = toast {
        render_toast(f, palette, msg, pos);
    }
}
