use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Paragraph};

use crate::state::{
    AppState, SharedState, ShowDetailMode, ToolMode, UiLanguage, UsageTotals, WidgetCornerStyle,
    load_app_config, save_widget_corner_style,
};
use crate::theme;

use crate::UI_POLL_INTERVAL;
use crate::run_prompt;
use crate::tui::chrome::draw_tui_header;

pub(crate) async fn run_settings(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    state: SharedState,
) -> Result<(), Box<dyn std::error::Error>> {
    let themes = theme::all();
    let tool_modes = ToolMode::all();
    let show_detail_modes = ShowDetailMode::all();
    let widget_corner_styles = WidgetCornerStyle::all();
    let mut current_widget_corner_style = load_app_config()
        .map(|config| config.widget_corner_style)
        .unwrap_or_default();
    let mut confirm_reset_token_billing = false;
    let mut confirm_disable_sandbox = false;
    let mut selected_row = {
        let app = state.lock().await;
        themes.iter().position(|t| t.id == app.theme).unwrap_or(0)
    };
    let total_rows =
        themes.len() + tool_modes.len() + show_detail_modes.len() + widget_corner_styles.len() + 6;

    let mut redraw = true;
    let mut drawn_sandbox_enabled: Option<bool> = None;
    loop {
        let (
            current_theme,
            current_tool_mode,
            current_show_detail_mode,
            current_ui_language,
            usage_totals,
            set_catdesk_as_co_author,
            sandbox_enabled,
            handoff_enabled,
            mcp_slug,
            ngrok_domain,
        ) = {
            let app = state.lock().await;
            (
                app.current_theme(),
                app.tool_mode,
                app.show_detail_mode,
                app.ui_language,
                app.all_time_usage_totals(),
                app.set_catdesk_as_co_author,
                // Read from disk on every pass: it is what commands use.
                app.effective_sandbox_enabled(),
                app.handoff_enabled,
                app.mcp_slug.clone(),
                app.ngrok_domain.clone(),
            )
        };
        if sandbox_display_is_stale(
            drawn_sandbox_enabled,
            sandbox_enabled,
            &mut confirm_disable_sandbox,
        ) {
            redraw = true;
        }
        if redraw {
            terminal.draw(|f| {
                draw_settings(
                    f,
                    current_theme,
                    current_tool_mode,
                    current_show_detail_mode,
                    current_widget_corner_style,
                    current_ui_language,
                    set_catdesk_as_co_author,
                    sandbox_enabled,
                    handoff_enabled,
                    &mcp_slug,
                    ngrok_domain.as_deref(),
                    &usage_totals,
                    selected_row,
                    confirm_reset_token_billing,
                    confirm_disable_sandbox,
                )
            })?;
            drawn_sandbox_enabled = Some(sandbox_enabled);
            redraw = false;
        }

        if event::poll(UI_POLL_INTERVAL)? {
            redraw = true;
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                    KeyCode::Up => {
                        confirm_reset_token_billing = false;
                        confirm_disable_sandbox = false;
                        selected_row = selected_row.saturating_sub(1);
                    }
                    KeyCode::Down => {
                        confirm_reset_token_billing = false;
                        confirm_disable_sandbox = false;
                        if selected_row + 1 < total_rows {
                            selected_row += 1;
                        }
                    }
                    KeyCode::Enter => {
                        confirm_reset_token_billing = false;
                        let mut app = state.lock().await;
                        if selected_row < themes.len() {
                            let picked = themes[selected_row];
                            if app.theme != picked.id {
                                app.theme = picked.id.to_string();
                                app.log("INFO", format!("Theme changed to {}", picked.label));
                                app.persist_state_with_log();
                            }
                        } else {
                            let tool_mode_start = themes.len();
                            let tool_mode_end = tool_mode_start + tool_modes.len();
                            let detail_mode_start = tool_mode_end;
                            let detail_mode_end = detail_mode_start + show_detail_modes.len();

                            if selected_row < tool_mode_end {
                                let picked = tool_modes[selected_row - tool_mode_start];
                                if app.tool_mode != picked {
                                    app.tool_mode = picked;
                                    app.log("INFO", format!("Tool mode: {}", picked.label()));
                                    app.persist_state_with_log();
                                }
                            } else if selected_row < detail_mode_end {
                                let picked = show_detail_modes[selected_row - detail_mode_start];
                                if app.show_detail_mode != picked {
                                    app.show_detail_mode = picked;
                                    app.log(
                                        "INFO",
                                        format!("Widget detail mode: {}", picked.label()),
                                    );
                                    app.persist_state_with_log();
                                }
                            } else {
                                let corner_start = detail_mode_end;
                                let corner_end = corner_start + widget_corner_styles.len();
                                if selected_row < corner_end {
                                    let picked = widget_corner_styles[selected_row - corner_start];
                                    if current_widget_corner_style != picked {
                                        match save_widget_corner_style(picked) {
                                            Ok(_) => {
                                                current_widget_corner_style = picked;
                                                app.log(
                                                    "INFO",
                                                    format!(
                                                        "Widget corner style: {}",
                                                        picked.label_for(current_ui_language)
                                                    ),
                                                );
                                            }
                                            Err(error) => {
                                                app.log(
                                                    "ERROR",
                                                    format!(
                                                        "Failed to save widget corner style: {error}"
                                                    ),
                                                );
                                            }
                                        }
                                    }
                                } else if selected_row == corner_end {
                                    confirm_disable_sandbox =
                                        press_sandbox_row(&mut app, confirm_disable_sandbox);
                                } else if selected_row == corner_end + 1 {
                                    app.set_catdesk_as_co_author = !app.set_catdesk_as_co_author;
                                    let enabled = app.set_catdesk_as_co_author;
                                    app.log(
                                        "INFO",
                                        format!(
                                            "Set CatDesk as co-author: {}",
                                            if enabled { "enabled" } else { "disabled" }
                                        ),
                                    );
                                    app.persist_state_with_log();
                                } else if selected_row == corner_end + 2 {
                                    app.handoff_enabled = !app.handoff_enabled;
                                    let enabled = app.handoff_enabled;
                                    app.log(
                                        "INFO",
                                        format!(
                                            "Library handoff: {}",
                                            if enabled { "enabled" } else { "disabled" }
                                        ),
                                    );
                                    app.persist_state_with_log();
                                } else if selected_row == corner_end + 3 {
                                    // Keep existing slug, do nothing
                                } else if selected_row == corner_end + 4 {
                                    app.regenerate_mcp_slug();
                                    app.log("INFO", "Generated new random MCP slug".into());
                                    app.persist_state_with_log();
                                } else if selected_row == corner_end + 5 {
                                    let current_domain =
                                        app.ngrok_domain.clone().unwrap_or_default();
                                    drop(app);
                                    if let Some(new_domain) = run_prompt(
                                        terminal,
                                        current_ui_language.text(
                                            "Enter ngrok static domain (with/without https://, empty to clear):",
                                            "輸入 ngrok 固定網域（可含或不含 https://，留空可清除）：",
                                        ),
                                        &current_domain,
                                    )
                                    .await?
                                    {
                                        let mut cleaned = new_domain.trim();
                                        if let Some(stripped) = cleaned.strip_prefix("https://") {
                                            cleaned = stripped;
                                        } else if let Some(stripped) = cleaned.strip_prefix("http://") {
                                            cleaned = stripped;
                                        }
                                        cleaned = cleaned.trim_end_matches('/');
                                        let mut app = state.lock().await;
                                        app.ngrok_domain = if cleaned.is_empty() { None } else { Some(cleaned.to_string()) };
                                        app.log("INFO", "Updated ngrok static domain".into());
                                        app.persist_state_with_log();
                                    }
                                }
                            }
                        }
                    }
                    KeyCode::Char('r') => {
                        confirm_disable_sandbox = false;
                        if !confirm_reset_token_billing {
                            confirm_reset_token_billing = true;
                            continue;
                        }
                        let mut app = state.lock().await;
                        app.reset_usage_billing();
                        app.log("INFO", "Token billing totals reset".into());
                        app.persist_state_with_log();
                        confirm_reset_token_billing = false;
                    }
                    _ => {
                        confirm_reset_token_billing = false;
                        confirm_disable_sandbox = false;
                    }
                }
            }
        }
    }
}

/// The sandbox setting can change on disk while the settings screen is open
/// (another process, an editor). Returns whether the screen must redraw to
/// show it; a change also drops a confirmation that was armed for the old
/// value, so disabling still takes a fresh pair of Enters.
fn sandbox_display_is_stale(
    drawn: Option<bool>,
    current: bool,
    confirm_disable: &mut bool,
) -> bool {
    match drawn {
        Some(shown) if shown == current => false,
        Some(_) => {
            *confirm_disable = false;
            true
        }
        None => true,
    }
}

/// Enter on the Command sandbox row; returns the new "confirm disable" state.
///
/// Turning the sandbox off takes two presses (the first only arms the
/// warning); turning it on takes one.
pub(crate) fn press_sandbox_row(app: &mut AppState, confirm_disable: bool) -> bool {
    press_sandbox_row_with(app, confirm_disable, AppState::save_sandbox_enabled)
}

/// [`press_sandbox_row`] with the save step injected. The setting lives only on
/// disk (commands read it there), so the toggle starts from the value on disk
/// and reports what is on disk afterwards — also after a failed save, which can
/// fail before or after the new file was renamed into place, or leave an
/// unreadable config that falls back to the sandbox.
fn press_sandbox_row_with(
    app: &mut AppState,
    confirm_disable: bool,
    save: impl FnOnce(&AppState, bool) -> std::io::Result<()>,
) -> bool {
    let current = app.effective_sandbox_enabled();
    if current && !confirm_disable {
        return true;
    }
    let saved = save(app, !current);
    let in_effect = if app.effective_sandbox_enabled() {
        "enabled"
    } else {
        "disabled"
    };
    match saved {
        Ok(()) => app.log("INFO", format!("Command sandbox: {in_effect}")),
        Err(error) => app.log(
            "ERROR",
            format!("Failed to save the command sandbox setting ({error}); in effect: {in_effect}"),
        ),
    }
    false
}

pub(crate) fn draw_settings(
    f: &mut Frame,
    current_theme: &theme::ThemeDef,
    current_tool_mode: ToolMode,
    current_show_detail_mode: ShowDetailMode,
    current_widget_corner_style: WidgetCornerStyle,
    ui_language: UiLanguage,
    set_catdesk_as_co_author: bool,
    sandbox_enabled: bool,
    handoff_enabled: bool,
    mcp_slug: &str,
    ngrok_domain: Option<&str>,
    usage_totals: &UsageTotals,
    selected_row: usize,
    confirm_reset_token_billing: bool,
    confirm_disable_sandbox: bool,
) {
    let themes = theme::all();
    let tool_modes = ToolMode::all();
    let show_detail_modes = ShowDetailMode::all();
    let widget_corner_styles = WidgetCornerStyle::all();
    let palette = current_theme.palette;
    let area = f.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(3),
        ])
        .split(area);

    draw_tui_header(f, chunks[0], &palette, ui_language.text("Settings", "設定"));

    let mut selected_line_idx = 0;
    let mut lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            ui_language.text("  Choose a theme", "  選擇主題"),
            Style::default()
                .fg(palette.title_fg)
                .add_modifier(Modifier::BOLD),
        )),
    ];
    for (idx, theme) in themes.iter().enumerate() {
        let selected = idx == selected_row;
        let marker = if selected { ">" } else { " " };
        let name_style = if selected {
            Style::default()
                .fg(palette.key_fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.primary_fg)
        };
        lines.push(Line::from(""));
        if selected {
            selected_line_idx = lines.len();
        }
        let mut spans = vec![Span::styled(
            format!(
                " {} [{}] {}",
                marker,
                idx + 1,
                theme.label_for(ui_language.is_traditional_chinese())
            ),
            name_style,
        )];
        if theme.id == current_theme.id {
            spans.push(Span::styled(
                ui_language.text("  [current]", "  [目前]"),
                Style::default()
                    .fg(palette.secondary_fg)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        lines.push(Line::from(spans));
        lines.push(Line::from(vec![Span::styled(
            format!(
                "     {}",
                theme.description_for(ui_language.is_traditional_chinese())
            ),
            Style::default().fg(palette.muted_fg),
        )]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(vec![Span::styled(
        ui_language.text("  Choose a tool mode", "  選擇工具模式"),
        Style::default()
            .fg(palette.title_fg)
            .add_modifier(Modifier::BOLD),
    )]));
    for (idx, tool_mode) in tool_modes.iter().enumerate() {
        let row_idx = themes.len() + idx;
        let selected = row_idx == selected_row;
        let marker = if selected { ">" } else { " " };
        let name_style = if selected {
            Style::default()
                .fg(palette.key_fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.primary_fg)
        };
        lines.push(Line::from(""));
        if selected {
            selected_line_idx = lines.len();
        }
        let mut spans = vec![Span::styled(
            format!(
                " {} [{}] {}",
                marker,
                row_idx + 1,
                tool_mode.label_for(ui_language)
            ),
            name_style,
        )];
        if *tool_mode == current_tool_mode {
            spans.push(Span::styled(
                ui_language.text("  [current]", "  [目前]"),
                Style::default()
                    .fg(palette.secondary_fg)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        lines.push(Line::from(spans));
        lines.push(Line::from(vec![Span::styled(
            format!("     {}", tool_mode.description_for(ui_language)),
            Style::default().fg(palette.muted_fg),
        )]));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(vec![Span::styled(
        ui_language.text("  Choose a widget detail mode", "  選擇 Widget 詳細程度"),
        Style::default()
            .fg(palette.title_fg)
            .add_modifier(Modifier::BOLD),
    )]));
    for (idx, detail_mode) in show_detail_modes.iter().enumerate() {
        let row_idx = themes.len() + tool_modes.len() + idx;
        let selected = row_idx == selected_row;
        let marker = if selected { ">" } else { " " };
        let name_style = if selected {
            Style::default()
                .fg(palette.key_fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.primary_fg)
        };
        lines.push(Line::from(""));
        if selected {
            selected_line_idx = lines.len();
        }
        let mut spans = vec![Span::styled(
            format!(
                " {} [{}] {}",
                marker,
                row_idx + 1,
                detail_mode.label_for(ui_language)
            ),
            name_style,
        )];
        if *detail_mode == current_show_detail_mode {
            spans.push(Span::styled(
                ui_language.text("  [current]", "  [目前]"),
                Style::default()
                    .fg(palette.secondary_fg)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        lines.push(Line::from(spans));
        lines.push(Line::from(vec![Span::styled(
            format!("     {}", detail_mode.description_for(ui_language)),
            Style::default().fg(palette.muted_fg),
        )]));
    }

    let widget_corner_start = themes.len() + tool_modes.len() + show_detail_modes.len();
    lines.push(Line::from(""));
    lines.push(Line::from(vec![Span::styled(
        ui_language.text("  Choose a widget corner style", "  選擇 Widget 邊角樣式"),
        Style::default()
            .fg(palette.title_fg)
            .add_modifier(Modifier::BOLD),
    )]));
    for (idx, corner_style) in widget_corner_styles.iter().enumerate() {
        let row_idx = widget_corner_start + idx;
        let selected = row_idx == selected_row;
        let marker = if selected { ">" } else { " " };
        let name_style = if selected {
            Style::default()
                .fg(palette.key_fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.primary_fg)
        };
        lines.push(Line::from(""));
        if selected {
            selected_line_idx = lines.len();
        }
        let mut spans = vec![Span::styled(
            format!(
                " {} [{}] {}",
                marker,
                row_idx + 1,
                corner_style.label_for(ui_language)
            ),
            name_style,
        )];
        if *corner_style == current_widget_corner_style {
            spans.push(Span::styled(
                ui_language.text("  [current]", "  [目前]"),
                Style::default()
                    .fg(palette.secondary_fg)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        lines.push(Line::from(spans));
        lines.push(Line::from(vec![Span::styled(
            format!("     {}", corner_style.description_for(ui_language)),
            Style::default().fg(palette.muted_fg),
        )]));
    }

    let sandbox_row = widget_corner_start + widget_corner_styles.len();
    let sandbox_selected = sandbox_row == selected_row;
    let sandbox_marker = if sandbox_selected { ">" } else { " " };
    let sandbox_name_style = if sandbox_selected {
        Style::default()
            .fg(palette.key_fg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.primary_fg)
    };
    lines.push(Line::from(""));
    lines.push(Line::from(vec![Span::styled(
        ui_language.text("  Command sandbox", "  指令沙盒"),
        Style::default()
            .fg(palette.title_fg)
            .add_modifier(Modifier::BOLD),
    )]));
    if sandbox_selected {
        selected_line_idx = lines.len();
    }
    lines.push(Line::from(vec![Span::styled(
        format!(
            " {} [{}] {}",
            sandbox_marker,
            sandbox_row + 1,
            ui_language.text(
                "Sandbox run_command and start_command",
                "用沙盒執行 run_command 和 start_command"
            )
        ),
        sandbox_name_style,
    )]));
    lines.push(Line::from(vec![
        Span::styled("     ", Style::default()),
        Span::styled(
            if sandbox_enabled {
                ui_language.text("[enabled]", "[已啟用]")
            } else {
                ui_language.text("[disabled]", "[已停用]")
            },
            Style::default().fg(if sandbox_enabled {
                palette.success_fg
            } else {
                palette.danger_fg
            }),
        ),
    ]));
    lines.push(Line::from(vec![Span::styled(
        if confirm_disable_sandbox {
            ui_language.text(
                "     Press Enter again to confirm disabling the sandbox.",
                "     再按一次 Enter 確認停用沙盒。",
            )
        } else {
            ui_language.text(
                "     On Linux, enabled uses bubblewrap with a memory limit; disabled runs directly through /bin/bash.",
                "     在 Linux 上，啟用時使用 bubblewrap 並限制記憶體；停用時直接透過 /bin/bash 執行。",
            )
        },
        Style::default().fg(if confirm_disable_sandbox {
            palette.danger_fg
        } else {
            palette.muted_fg
        }),
    )]));
    if confirm_disable_sandbox {
        lines.push(Line::from(vec![Span::styled(
            ui_language.text(
                "     Warning: Linux commands will run directly through /bin/bash, unconfined and without a memory limit.",
                "     警告：Linux 指令將直接透過 /bin/bash 執行，沒有隔離也沒有記憶體限制。",
            ),
            Style::default().fg(palette.danger_fg),
        )]));
    }

    let co_author_row = sandbox_row + 1;
    let co_author_selected = co_author_row == selected_row;
    let co_author_marker = if co_author_selected { ">" } else { " " };
    let co_author_name_style = if co_author_selected {
        Style::default()
            .fg(palette.key_fg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.primary_fg)
    };
    lines.push(Line::from(""));
    lines.push(Line::from(vec![Span::styled(
        ui_language.text("  Commit attribution", "  Commit 署名"),
        Style::default()
            .fg(palette.title_fg)
            .add_modifier(Modifier::BOLD),
    )]));
    if co_author_selected {
        selected_line_idx = lines.len();
    }
    lines.push(Line::from(vec![Span::styled(
        format!(
            " {} [{}] {}",
            co_author_marker,
            co_author_row + 1,
            ui_language.text("Set CatDesk as co-author", "將 CatDesk 設為共同作者")
        ),
        co_author_name_style,
    )]));
    lines.push(Line::from(vec![
        Span::styled("     ", Style::default()),
        Span::styled(
            if set_catdesk_as_co_author {
                ui_language.text("[enabled]", "[已啟用]")
            } else {
                ui_language.text("[disabled]", "[已停用]")
            },
            Style::default().fg(if set_catdesk_as_co_author {
                palette.success_fg
            } else {
                palette.muted_fg
            }),
        ),
    ]));

    lines.push(Line::from(vec![Span::styled(
        ui_language.text(
            "     When enabled, CatDesk automatically appends \"Co-Authored-By: CatDesk\" to git commits and blocks manually written CatDesk co-author trailers.",
            "     啟用後，CatDesk 會自動在 Git commit 加上 \"Co-Authored-By: CatDesk\"，並阻止手動加入重複的 CatDesk co-author trailer。",
        ),
        Style::default().fg(palette.muted_fg),
    )]));

    let handoff_row = sandbox_row + 2;
    let handoff_selected = handoff_row == selected_row;
    let handoff_marker = if handoff_selected { ">" } else { " " };
    let handoff_name_style = if handoff_selected {
        Style::default()
            .fg(palette.key_fg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.primary_fg)
    };
    lines.push(Line::from(""));
    lines.push(Line::from(vec![Span::styled(
        ui_language.text("  Library handoff", "  Library 交接"),
        Style::default()
            .fg(palette.title_fg)
            .add_modifier(Modifier::BOLD),
    )]));
    if handoff_selected {
        selected_line_idx = lines.len();
    }
    lines.push(Line::from(vec![Span::styled(
        format!(
            " {} [{}] {}",
            handoff_marker,
            handoff_row + 1,
            ui_language.text("Enable create_handoff", "啟用 create_handoff")
        ),
        handoff_name_style,
    )]));
    lines.push(Line::from(vec![
        Span::styled("     ", Style::default()),
        Span::styled(
            if handoff_enabled {
                ui_language.text("[enabled]", "[已啟用]")
            } else {
                ui_language.text("[disabled]", "[已停用]")
            },
            Style::default().fg(if handoff_enabled {
                palette.success_fg
            } else {
                palette.muted_fg
            }),
        ),
    ]));
    lines.push(Line::from(vec![Span::styled(
        ui_language.text(
            "     Requires ChatGPT Library Search. When enabled, create_handoff is listed and catdesk_instruction tells ChatGPT to look for and save handoffs in the Library. Re-add the connector after changing this.",
            "     需要 ChatGPT Library 搜尋。啟用後會列出 create_handoff，且 catdesk_instruction 會要求 ChatGPT 在 Library 中尋找並儲存交接。變更後請重新加入連接器。",
        ),
        Style::default().fg(palette.muted_fg),
    )]));

    let slug_keep_row = sandbox_row + 3;
    let slug_keep_selected = slug_keep_row == selected_row;
    let slug_keep_marker = if slug_keep_selected { ">" } else { " " };
    let slug_keep_name_style = if slug_keep_selected {
        Style::default()
            .fg(palette.key_fg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.primary_fg)
    };

    let slug_new_row = sandbox_row + 4;
    let slug_new_selected = slug_new_row == selected_row;
    let slug_new_marker = if slug_new_selected { ">" } else { " " };
    let slug_new_name_style = if slug_new_selected {
        Style::default()
            .fg(palette.key_fg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.primary_fg)
    };

    let domain_row = sandbox_row + 5;
    let domain_selected = domain_row == selected_row;
    let domain_marker = if domain_selected { ">" } else { " " };
    let domain_name_style = if domain_selected {
        Style::default()
            .fg(palette.key_fg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.primary_fg)
    };

    lines.push(Line::from(""));
    lines.push(Line::from(vec![Span::styled(
        ui_language.text("  Connection Security URL", "  連線安全 URL"),
        Style::default()
            .fg(palette.title_fg)
            .add_modifier(Modifier::BOLD),
    )]));
    if slug_keep_selected {
        selected_line_idx = lines.len();
    }
    lines.push(Line::from(vec![Span::styled(
        format!(
            " {} [{}] {}",
            slug_keep_marker,
            slug_keep_row + 1,
            ui_language.text("Keep current recorded slug", "保留目前記錄的 slug")
        ),
        slug_keep_name_style,
    )]));
    lines.push(Line::from(vec![
        Span::styled("     ", Style::default()),
        Span::styled(
            format!("[{}]", mcp_slug),
            Style::default().fg(palette.muted_fg),
        ),
    ]));
    if slug_new_selected {
        selected_line_idx = lines.len();
    }
    lines.push(Line::from(vec![Span::styled(
        format!(
            " {} [{}] {}",
            slug_new_marker,
            slug_new_row + 1,
            ui_language.text("Generate new random slug", "產生新的隨機 slug")
        ),
        slug_new_name_style,
    )]));
    if domain_selected {
        selected_line_idx = lines.len();
    }
    lines.push(Line::from(vec![Span::styled(
        format!(
            " {} [{}] {}",
            domain_marker,
            domain_row + 1,
            ui_language.text("Set ngrok static domain", "設定 ngrok 固定網域")
        ),
        domain_name_style,
    )]));
    lines.push(Line::from(vec![
        Span::styled("     ", Style::default()),
        Span::styled(
            if let Some(domain) = ngrok_domain {
                format!("[{}]", domain)
            } else {
                ui_language.text("[not set]", "[未設定]").to_string()
            },
            Style::default().fg(palette.muted_fg),
        ),
    ]));
    lines.push(Line::from(vec![Span::styled(
        ui_language.text(
            "     Pro tip: Your permanent ngrok-free.dev domain is auto-saved above.",
            "     提示：你的永久 ngrok-free.dev 網域會自動儲存在上方。",
        ),
        Style::default().fg(palette.muted_fg),
    )]));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        ui_language.text("  Token billing", "  Token 計費"),
        Style::default()
            .fg(palette.title_fg)
            .add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(vec![
        Span::styled(
            ui_language.text("  Input ", "  輸入 "),
            Style::default().fg(palette.muted_fg),
        ),
        Span::styled(
            usage_totals.tool_input_tokens.to_string(),
            Style::default().fg(palette.primary_fg),
        ),
        Span::styled(
            ui_language.text("   Output ", "   輸出 "),
            Style::default().fg(palette.muted_fg),
        ),
        Span::styled(
            usage_totals.tool_output_tokens.to_string(),
            Style::default().fg(palette.primary_fg),
        ),
    ]));
    lines.push(Line::from(vec![
        Span::styled(
            ui_language.text("  Total ", "  總計 "),
            Style::default().fg(palette.muted_fg),
        ),
        Span::styled(
            usage_totals.total_tokens.to_string(),
            Style::default()
                .fg(palette.secondary_fg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            ui_language.text("   Tool calls ", "   工具呼叫 "),
            Style::default().fg(palette.muted_fg),
        ),
        Span::styled(
            usage_totals.tool_call_count.to_string(),
            Style::default().fg(palette.primary_fg),
        ),
    ]));
    lines.push(Line::from(vec![
        Span::styled("  [r]", Style::default().fg(palette.warning_fg)),
        Span::styled(
            if confirm_reset_token_billing {
                ui_language.text(
                    " Press again to confirm token billing reset",
                    " 再按一次確認重設 Token 計費",
                )
            } else {
                ui_language.text(" Reset token billing totals", " 重設 Token 計費總計")
            },
            Style::default().fg(if confirm_reset_token_billing {
                palette.danger_fg
            } else {
                palette.muted_fg
            }),
        ),
    ]));

    let visible_height = chunks[1].height.saturating_sub(2);
    let max_scroll = (lines.len() as u16).saturating_sub(visible_height);
    let target_scroll = (selected_line_idx as u16).saturating_sub(visible_height / 2);
    let scroll_y = target_scroll.min(max_scroll);

    let body = Paragraph::new(lines).scroll((scroll_y, 0)).block(
        Block::default()
            .title(ui_language.text(" Theme, Tool Mode & Billing ", " 主題、工具模式與計費 "))
            .borders(Borders::ALL)
            .border_type(palette.border_type)
            .border_style(Style::default().fg(palette.border_fg)),
    );
    f.render_widget(body, chunks[1]);

    let keys = Paragraph::new(Line::from(vec![
        Span::styled("  [Up/Down]", Style::default().fg(palette.key_fg)),
        Span::raw(ui_language.text(" Select  ", " 選擇  ")),
        Span::styled("[Enter]", Style::default().fg(palette.success_fg)),
        Span::raw(ui_language.text(" Apply  ", " 套用  ")),
        Span::styled(
            "[r]",
            Style::default().fg(if confirm_reset_token_billing {
                palette.danger_fg
            } else {
                palette.warning_fg
            }),
        ),
        Span::raw(if confirm_reset_token_billing {
            ui_language.text(" Confirm reset  ", " 確認重設  ")
        } else {
            ui_language.text(" Reset token billing  ", " 重設 Token 計費  ")
        }),
        Span::styled("[q/Esc]", Style::default().fg(palette.danger_fg)),
        Span::raw(ui_language.text(" Back", " 返回")),
    ]))
    .block(
        Block::default()
            .title(ui_language.text(" Keys ", " 按鍵 "))
            .borders(Borders::ALL)
            .border_type(palette.border_type)
            .border_style(Style::default().fg(palette.border_fg)),
    );
    f.render_widget(keys, chunks[2]);
}

#[cfg(test)]
mod tests {
    use super::{press_sandbox_row, press_sandbox_row_with, sandbox_display_is_stale};
    use crate::state::AppState;
    use std::path::{Path, PathBuf};
    use uuid::Uuid;

    fn app_with_config(name: &str) -> (AppState, PathBuf) {
        let dir = std::env::temp_dir().join(format!("catdesk-settings-{name}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let config_path = dir.join("config.toml");
        let app = AppState::new_for_test(8787, dir.to_string_lossy().into_owned(), config_path)
            .expect("create app state");
        (app, dir)
    }

    fn last_log(app: &AppState) -> (&str, &str) {
        let last = app.logs.last().expect("a log entry");
        (last.level, &last.message)
    }

    fn block_config(dir: &Path) {
        let config_path = dir.join("config.toml");
        let _ = std::fs::remove_file(&config_path);
        std::fs::create_dir(&config_path).expect("block config path");
    }

    #[test]
    fn an_on_disk_sandbox_change_redraws_and_drops_a_pending_confirmation() {
        let mut confirm = true;
        assert!(sandbox_display_is_stale(None, true, &mut confirm));
        assert!(confirm, "the first draw keeps the state it starts with");

        assert!(!sandbox_display_is_stale(Some(true), true, &mut confirm));
        assert!(confirm);

        // Shown enabled, now disabled on disk: redraw and disarm.
        assert!(sandbox_display_is_stale(Some(true), false, &mut confirm));
        assert!(!confirm);

        let mut confirm = false;
        assert!(sandbox_display_is_stale(Some(false), true, &mut confirm));
        assert!(!confirm);
    }

    #[test]
    fn disabling_the_sandbox_needs_a_confirming_second_enter() {
        let (mut app, dir) = app_with_config("sandbox-confirm");
        assert!(app.effective_sandbox_enabled());

        // First Enter only arms the confirmation.
        assert!(press_sandbox_row(&mut app, false));
        assert!(app.effective_sandbox_enabled());

        // Navigating away resets the flag to false in the key loop; the next
        // Enter must arm again rather than disable.
        assert!(press_sandbox_row(&mut app, false));
        assert!(app.effective_sandbox_enabled());

        // The confirming Enter disables and saves.
        assert!(!press_sandbox_row(&mut app, true));
        assert!(!app.effective_sandbox_enabled());
        assert_eq!(last_log(&app), ("INFO", "Command sandbox: disabled"));

        // Re-enabling takes a single Enter.
        assert!(!press_sandbox_row(&mut app, false));
        assert!(app.effective_sandbox_enabled());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_toggle_starts_from_the_setting_on_disk() {
        let (mut app, dir) = app_with_config("sandbox-external");

        // Disabled on disk behind the TUI's back: one Enter re-enables.
        app.save_sandbox_enabled(false).expect("disable on disk");
        assert!(!press_sandbox_row(&mut app, false));
        assert!(app.effective_sandbox_enabled());

        // Enabled on disk again: disabling still needs the confirmation.
        app.save_sandbox_enabled(true).expect("enable on disk");
        assert!(press_sandbox_row(&mut app, false));
        assert!(app.effective_sandbox_enabled());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_save_failing_before_the_write_reports_the_unchanged_setting() {
        let (mut app, dir) = app_with_config("sandbox-save-before");
        assert!(!press_sandbox_row(&mut app, true));

        press_sandbox_row_with(&mut app, false, |_, _| {
            Err(std::io::Error::other("disk full"))
        });
        assert!(!app.effective_sandbox_enabled());
        let (level, message) = last_log(&app);
        assert_eq!(level, "ERROR");
        assert!(message.contains("in effect: disabled"), "{message}");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_save_failing_after_the_write_reports_the_new_setting() {
        let (mut app, dir) = app_with_config("sandbox-save-after");

        // The new file lands, then a later step (permissions, fsync) fails.
        press_sandbox_row_with(&mut app, true, |app, enabled| {
            app.save_sandbox_enabled(enabled)?;
            Err(std::io::Error::other("directory sync failed"))
        });
        assert!(!app.effective_sandbox_enabled());
        let (level, message) = last_log(&app);
        assert_eq!(level, "ERROR");
        assert!(message.contains("in effect: disabled"), "{message}");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_unreadable_config_reports_and_keeps_the_sandbox_fallback() {
        let (mut app, dir) = app_with_config("sandbox-unreadable");
        assert!(!press_sandbox_row(&mut app, true));
        assert!(!app.effective_sandbox_enabled());

        block_config(&dir);
        assert!(
            app.effective_sandbox_enabled(),
            "commands fall back to the sandbox, so the TUI must say enabled"
        );
        // Disabling needs the confirmation, then fails to save: still enabled.
        assert!(press_sandbox_row(&mut app, false));
        assert!(!press_sandbox_row(&mut app, true));
        assert!(app.effective_sandbox_enabled());
        let (level, message) = last_log(&app);
        assert_eq!(level, "ERROR");
        assert!(message.contains("in effect: enabled"), "{message}");

        let _ = std::fs::remove_dir_all(dir);
    }
}
