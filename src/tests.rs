use super::state::{AppState, ToolMode, UiLanguage, UsageTotals, WidgetCornerStyle};
use super::{
    draw_mode_select, draw_ui, normalize_ngrok_authtoken_input, parse_terminal_profile_choice,
    redraw_due,
};
use crate::build_info;
use crate::state::FlowDirection;
use crate::tui::chrome::draw_tui_header;
use crate::tui::connector_notice::draw_chatgpt_connector_refresh_notice;
use crate::tui::flow::flow_phase_lines;
use crate::tui::logs::{
    LogView, export_logs_to_dir, format_log_export_filename, localize_log_message,
    mask_mcp_path_in_log, wrap_log_message,
};
use crate::tui::settings::draw_settings;
use crate::tui::text::terminal_cell_width;
use crate::tui::text::{format_session_duration, pad_right_to_cell_width, trim_line};
use crate::usage_pricing::CostEstimate;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend, layout::Rect};
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn terminal_buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buffer = terminal.backend().buffer();
    let area = buffer.area;
    (0..area.height)
        .map(|row| {
            (0..area.width)
                .map(|column| buffer[(column, row)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The single rendered line holding a Status row label, e.g. `All-time`.
fn status_row<'a>(text: &'a str, label: &str) -> &'a str {
    text.lines()
        .find(|line| line.contains(label))
        .unwrap_or_else(|| panic!("missing status row {label}: {text}"))
}

/// The whitespace-separated cells after a USAGE table row label, up to the
/// Status panel border: `[REQS, CALLS, ↓REQ, ↑RES, Σ TOK, COST, $/CALL]`.
fn usage_cells(text: &str, label: &str) -> Vec<String> {
    let row = status_row(text, label);
    let after_label = &row[row.find(label).expect("label") + label.len()..];
    after_label
        .split('│')
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

#[test]
fn redraw_gate_skips_idle_frames_but_honors_dirty_and_timed_ticks() {
    let elapsed = Duration::from_millis(40);
    assert!(redraw_due(true, elapsed, None));
    assert!(!redraw_due(false, elapsed, None));
    assert!(!redraw_due(false, elapsed, Some(Duration::from_millis(50))));
    assert!(redraw_due(
        false,
        Duration::from_millis(50),
        Some(Duration::from_millis(50))
    ));
}

#[test]
fn session_duration_format_is_compact() {
    assert_eq!(format_session_duration(Duration::from_secs(12)), "12s");
    assert_eq!(
        format_session_duration(Duration::from_secs(8 * 60 + 14)),
        "8m 14s"
    );
    assert_eq!(
        format_session_duration(Duration::from_secs(60 * 60 + 23 * 60 + 45)),
        "1h 23m"
    );
}

#[test]
fn mode_select_renders_english_and_traditional_chinese() {
    let mut english = Terminal::new(TestBackend::new(100, 24)).expect("create terminal");
    english
        .draw(|frame| draw_mode_select(frame, ToolMode::MultiTools, UiLanguage::English))
        .expect("draw english mode selection");
    let english_text = terminal_buffer_text(&english);
    assert!(english_text.contains("Select mode"));
    assert!(english_text.contains("Control Computer"));
    assert!(english_text.contains("Language: English"));

    let mut chinese = Terminal::new(TestBackend::new(100, 24)).expect("create terminal");
    chinese
        .draw(|frame| draw_mode_select(frame, ToolMode::MultiTools, UiLanguage::TraditionalChinese))
        .expect("draw traditional chinese mode selection");
    let chinese_text = terminal_buffer_text(&chinese);
    let chinese_compact = chinese_text.replace(' ', "");
    assert!(chinese_compact.contains("選擇模式"));
    assert!(chinese_compact.contains("控制電腦"));
    assert!(chinese_compact.contains("控制瀏覽器"));
    assert!(chinese_compact.contains("語言：繁體中文"));
    assert!(!chinese_compact.contains("主題"));
    assert!(chinese_compact.contains("工具模式：多工具"));
    assert!(chinese_compact.contains("離開"));
}

#[test]
fn settings_has_no_theme_selection_and_starts_with_tool_modes() {
    for (language, retired, tool_heading, billing_title) in [
        (
            UiLanguage::English,
            "theme",
            "Choose a tool mode",
            "Tool Mode & Billing",
        ),
        (
            UiLanguage::TraditionalChinese,
            "主題",
            "選擇工具模式",
            "工具模式與計費",
        ),
    ] {
        let mut terminal = Terminal::new(TestBackend::new(140, 50)).expect("create terminal");
        terminal
            .draw(|frame| {
                draw_settings(
                    frame,
                    ToolMode::MultiTools,
                    crate::state::ShowDetailMode::Expanded,
                    WidgetCornerStyle::Rounded,
                    language,
                    false,
                    true,
                    false,
                    "test-slug",
                    None,
                    &UsageTotals::default(),
                    0,
                    false,
                    false,
                )
            })
            .expect("draw settings");

        let raw = terminal_buffer_text(&terminal);
        let text = raw.replace(' ', "");
        assert!(
            !raw.to_lowercase().contains(retired),
            "settings still mention themes: {raw}"
        );
        assert!(text.contains(&tool_heading.replace(' ', "")), "{raw}");
        assert!(text.contains(&billing_title.replace(' ', "")), "{raw}");
        assert!(
            text.contains(">[1]"),
            "the first row is the first tool mode, numbered 1: {raw}"
        );
    }
}

#[test]
fn ui_event_drain_yields_before_emptying_a_busy_queue() {
    let root = std::env::temp_dir().join(format!("catdesk-ui-drain-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let mut app = AppState::new_for_test(
        0,
        root.to_string_lossy().into_owned(),
        root.join("config.toml"),
    )
    .unwrap();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(crate::state::UI_EVENT_CAPACITY);
    for _ in 0..300 {
        sender
            .try_send(crate::state::ServerUiEvent::IncrementRequestCount)
            .unwrap();
    }
    super::drain_server_ui_events(&mut app, &mut receiver);
    assert!(app.request_count > 0 && app.request_count < 300);
    super::drain_server_ui_events(&mut app, &mut receiver);
    assert_eq!(app.request_count, 300);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn main_dashboard_renders_traditional_chinese() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!("catdesk-main-zh-{unique}"));
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let config_path = workspace.join("config.toml");
    let mut app =
        AppState::new_for_test(3200, workspace.to_string_lossy().into_owned(), config_path)
            .expect("create app");
    app.usage_history_visible = true;
    app.ui_language = UiLanguage::TraditionalChinese;
    app.log("WARN", "No local browser found in PATH".into());
    app.log("INFO", "MCP Server started on port 3200".into());

    let mut terminal = Terminal::new(TestBackend::new(180, 44)).expect("create terminal");
    let mut log_view = None;
    let revealed_logs = HashMap::new();
    terminal
        .draw(|frame| {
            draw_ui(
                frame,
                &app,
                0,
                Duration::ZERO,
                0,
                true,
                &mut log_view,
                None,
                None,
                &revealed_logs,
            )
        })
        .expect("draw main dashboard");

    let text = terminal_buffer_text(&terminal).replace(' ', "");
    for expected in [
        "讓ChatGPTWeb變成程式代理",
        "狀態",
        "系統",
        "活動",
        "聊天",
        "工作",
        "最後呼叫",
        "用量",
        "請求",
        "呼叫",
        "↓請求",
        "↑回應",
        "合計",
        "成本",
        "$/次",
        "最近60秒",
        "工作階段",
        "今日",
        "每日平均",
        "追蹤",
        "累計",
        "消耗速率",
        "本次",
        "最近7天",
        "尚無用量",
        "效能",
        "主機",
        "等待連線",
        "你的電腦",
        "按鍵",
        "離開",
        "捲動",
        "最新",
        "匯出紀錄",
        "紀錄",
        "在PATH中找不到本機瀏覽器",
        "MCP伺服器已啟動，連接埠3200",
    ] {
        assert!(
            text.contains(expected),
            "missing translated text: {expected}"
        );
    }

    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn main_dashboard_renders_live_telemetry() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!("catdesk-main-live-{unique}"));
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let config_path = workspace.join("config.toml");
    let mut app =
        AppState::new_for_test(3200, workspace.to_string_lossy().into_owned(), config_path)
            .expect("create app");
    app.usage_history_visible = true;
    app.record_flow(
        "session:a",
        &["tools/call:read".to_string()],
        FlowDirection::Forward,
    );
    app.record_flow(
        "session:b",
        &["tools/call:search".to_string()],
        FlowDirection::Forward,
    );
    app.usage_by_model
        .entry(super::usage_pricing::FALLBACK_USAGE_BUCKET.to_string())
        .or_default()
        .accumulate(0, 1_600_000, 20);
    app.record_turn_usage(super::usage_pricing::FALLBACK_USAGE_BUCKET, 0, 1_000_000);
    app.daily_usage_by_model
        .entry("1900-01-01".to_string())
        .or_default()
        .entry(super::usage_pricing::FALLBACK_USAGE_BUCKET.to_string())
        .or_default()
        .accumulate(0, 600_000, 3);
    app.request_count = 42;
    app.total_request_count = 142;
    app.daily_request_counts.insert(
        crate::state::local_usage_day_key(crate::state::local_now()),
        7,
    );

    let mut terminal = Terminal::new(TestBackend::new(180, 44)).expect("create terminal");
    let mut log_view = None;
    let revealed_logs = HashMap::new();
    terminal
        .draw(|frame| {
            draw_ui(
                frame,
                &app,
                3,
                Duration::from_secs(120),
                0,
                true,
                &mut log_view,
                None,
                None,
                &revealed_logs,
            )
        })
        .expect("draw main dashboard");

    let text = terminal_buffer_text(&terminal);
    for expected in [
        "SYSTEM",
        "ACTIVITY",
        "CHATS 2",
        "JOBS 3",
        "USAGE",
        "REQS",
        "CALLS",
        "↓REQ",
        "↑RES",
        "Σ TOK",
        "$/CALL",
        "BURN",
        "now $300/h · $5/min",
        "session $150/h · 2m 0s",
        "LAST 7 DAYS",
        "TRACKED",
    ] {
        assert!(
            text.contains(expected),
            "missing live telemetry text: {expected}"
        );
    }
    // Columns: REQS CALLS ↓REQ ↑RES Σ COST $/CALL.
    let cells = |values: [&str; 7]| values.map(str::to_string).to_vec();
    assert_eq!(
        usage_cells(&text, "Last 60s"),
        cells(["—", "1", "0", "1M", "1M", "$5", "$5"])
    );
    assert_eq!(
        usage_cells(&text, "Session"),
        cells(["42", "1", "0", "1M", "1M", "$5", "$5"])
    );
    assert_eq!(
        usage_cells(&text, "Today"),
        cells(["7", "1", "0", "1M", "1M", "$5", "$5"])
    );
    // Two tracked usage days ($3 + $5 over 4 calls) but one request day (7).
    assert_eq!(
        usage_cells(&text, "Avg/day"),
        cells(["7", "2", "0", "800K", "800K", "$4", "$2"])
    );
    assert_eq!(
        usage_cells(&text, "All-time"),
        cells(["142", "21", "0", "2.6M", "2.6M", "$13", "$0.619"])
    );
    let tracked = status_row(&text, "TRACKED");
    for expected in ["usage 2d Σ $8 · 1.6M tok", "req 1d Σ 7"] {
        assert!(
            tracked.contains(expected),
            "TRACKED missing {expected}: {tracked}"
        );
    }
    let sparkline = status_row(&text, "LAST 7 DAYS");
    assert!(
        sparkline.contains("······█") && sparkline.contains("peak 1M"),
        "only today has usage inside the 7-day window: {sparkline}"
    );
    for hidden in ["Workspace", "MCP Server URL"] {
        assert!(
            !text.contains(hidden),
            "normal status should hide low-priority field: {hidden}"
        );
    }
    for expected in [
        "PERF", "p50", "p95", "p99", "ACT", "DL", "HOST", "CACHE", "SCAN p95",
    ] {
        assert!(
            text.contains(expected),
            "missing perf dashboard text: {expected}"
        );
    }
    assert!(!text.contains("(tool input, llm output)"));

    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn main_dashboard_separates_legacy_total_from_tracked_daily_average() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!("catdesk-main-cost-history-{unique}"));
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let config_path = workspace.join("config.toml");
    let mut app =
        AppState::new_for_test(3200, workspace.to_string_lossy().into_owned(), config_path)
            .expect("create app");
    app.usage_history_visible = true;

    // $1,924.70 of legacy usage has no trustworthy per-day history.
    app.usage_by_model
        .entry(super::state::GPT_5_6_AND_EARLIER_USAGE_BUCKET.to_string())
        .or_default()
        .accumulate(0, 384_940_000, 1_000);
    // The new daily tracker knows only about this $0.30 call today.
    app.record_turn_usage(super::usage_pricing::FALLBACK_USAGE_BUCKET, 0, 60_000);

    let mut terminal = Terminal::new(TestBackend::new(180, 44)).expect("create terminal");
    let mut log_view = None;
    let revealed_logs = HashMap::new();
    terminal
        .draw(|frame| {
            draw_ui(
                frame,
                &app,
                0,
                Duration::from_secs(120),
                0,
                true,
                &mut log_view,
                None,
                None,
                &revealed_logs,
            )
        })
        .expect("draw main dashboard");

    let text = terminal_buffer_text(&terminal);
    let total_line = status_row(&text, "All-time");
    assert!(total_line.contains("$1925"), "{total_line}");

    // The per-day average only covers days the daily tracker has seen.
    let average = usage_cells(&text, "Avg/day");
    assert_eq!(average[5], "$0.3", "{average:?}");
    assert_eq!(average[6], "$0.3", "{average:?}");
    assert!(
        status_row(&text, "TRACKED").contains("usage 1d Σ $0.3"),
        "{text}"
    );

    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn main_dashboard_renders_unknown_usage_bucket_without_panicking() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!("catdesk-main-unknown-bucket-{unique}"));
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let config_path = workspace.join("config.toml");
    let mut app =
        AppState::new_for_test(3200, workspace.to_string_lossy().into_owned(), config_path)
            .expect("create app");
    app.usage_history_visible = true;

    // A model bucket with no registry entry: nothing can be priced, the draw
    // below must render instead of panicking.
    app.usage_by_model
        .entry("model:gpt-9-future".to_string())
        .or_default()
        .accumulate(1_000_000, 1_000_000, 2);

    let mut terminal = Terminal::new(TestBackend::new(180, 44)).expect("create terminal");
    let mut log_view = None;
    let revealed_logs = HashMap::new();
    terminal
        .draw(|frame| {
            draw_ui(
                frame,
                &app,
                0,
                Duration::from_secs(120),
                0,
                true,
                &mut log_view,
                None,
                None,
                &revealed_logs,
            )
        })
        .expect("unknown usage buckets must not panic the dashboard");

    let text = terminal_buffer_text(&terminal);
    let total_line = status_row(&text, "All-time");
    assert!(total_line.contains("N/A"), "{total_line}");
    assert!(!total_line.contains('$'), "{total_line}");

    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn tool_timeout_streak_counts_identical_504s_and_resets_on_other_outcomes() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!("catdesk-streak-unit-{unique}"));
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let config_path = workspace.join("config.toml");
    let mut app =
        AppState::new_for_test(3200, workspace.to_string_lossy().into_owned(), config_path)
            .expect("create app");

    let timeout = |reason| crate::state::ServerUiEvent::RecordToolCallOutcome {
        tool: "run_command".to_string(),
        gateway_timeout_reason: Some(reason),
    };

    // A single 504 is not yet a storm: the metric stays hidden.
    app.apply_server_ui_event(timeout("deadline_timeout@execution"));
    assert!(
        app.worst_tool_timeout_streak().is_none(),
        "one failure must not surface the streak"
    );

    // Repeats of the identical failure class grow the streak.
    app.apply_server_ui_event(timeout("deadline_timeout@execution"));
    app.apply_server_ui_event(timeout("deadline_timeout@execution"));
    let streak = app
        .worst_tool_timeout_streak()
        .expect("identical 504s must surface the streak");
    assert_eq!(streak.tool, "run_command");
    assert_eq!(streak.reason, "deadline_timeout@execution");
    assert_eq!(streak.count, 3);

    // A different failure class restarts the streak at one.
    app.apply_server_ui_event(timeout("deadline_timeout@queue"));
    let streak = app
        .tool_timeout_streaks
        .get("run_command")
        .expect("the new class keeps a tracked streak");
    assert_eq!(streak.reason, "deadline_timeout@queue");
    assert_eq!(streak.count, 1);
    assert!(
        app.worst_tool_timeout_streak().is_none(),
        "a single failure of the new class must hide the metric again"
    );

    // Any non-timeout outcome clears the tool's streak.
    app.apply_server_ui_event(timeout("deadline_timeout@execution"));
    app.apply_server_ui_event(timeout("deadline_timeout@execution"));
    app.apply_server_ui_event(crate::state::ServerUiEvent::RecordToolCallOutcome {
        tool: "run_command".to_string(),
        gateway_timeout_reason: None,
    });
    assert!(
        app.worst_tool_timeout_streak().is_none(),
        "a success must reset the streak"
    );

    // Streaks stay per tool: another tool failing never touches run_command.
    app.apply_server_ui_event(crate::state::ServerUiEvent::RecordToolCallOutcome {
        tool: "read".to_string(),
        gateway_timeout_reason: Some("deadline_timeout@execution"),
    });
    assert!(
        app.worst_tool_timeout_streak().is_none(),
        "a single failure on a different tool must stay hidden"
    );

    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn dashboard_504_streak_stays_fully_visible_at_120_columns() {
    // Sol rework: at the narrowest mascot layout (120 columns), the status
    // content is only ~72 cells wide, so an inlined streak warning on the REQ
    // SESSION line lost its class suffix — users could not tell @execution
    // from @queue. The full `504xN tool@class` must survive the render.
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!("catdesk-streak-120-{unique}"));
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let config_path = workspace.join("config.toml");
    let mut app =
        AppState::new_for_test(3200, workspace.to_string_lossy().into_owned(), config_path)
            .expect("create app");
    for _ in 0..4 {
        app.apply_server_ui_event(crate::state::ServerUiEvent::RecordToolCallOutcome {
            tool: "run_command".to_string(),
            gateway_timeout_reason: Some("deadline_timeout@execution"),
        });
    }

    let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("create terminal");
    terminal
        .draw(|frame| {
            draw_ui(
                frame,
                &app,
                0,
                Duration::from_secs(120),
                0,
                true,
                &mut None,
                None,
                None,
                &HashMap::new(),
            )
        })
        .expect("draw 120-column dashboard");

    let text = terminal_buffer_text(&terminal);
    assert!(
        text.contains("504×4"),
        "the storm count must be visible at 120 columns: {text}"
    );
    assert!(
        text.contains("run_command@deadline_timeout@execution"),
        "the full failure class must survive the 120-column mascot layout, \
         not be clipped mid-class: {text}"
    );

    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn dashboard_warns_on_consecutive_504_storm_with_dedicated_line() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!("catdesk-streak-storm-{unique}"));
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let config_path = workspace.join("config.toml");
    let mut app =
        AppState::new_for_test(3200, workspace.to_string_lossy().into_owned(), config_path)
            .expect("create app");
    app.request_count = 7;

    // Simulated retry storm: four identical run_command 504s in a row.
    for _ in 0..4 {
        app.apply_server_ui_event(crate::state::ServerUiEvent::RecordToolCallOutcome {
            tool: "run_command".to_string(),
            gateway_timeout_reason: Some("deadline_timeout@execution"),
        });
    }

    let mut terminal = Terminal::new(TestBackend::new(180, 44)).expect("create terminal");
    let draw = |terminal: &mut Terminal<TestBackend>, app: &AppState| {
        terminal
            .draw(|frame| {
                draw_ui(
                    frame,
                    app,
                    0,
                    Duration::from_secs(120),
                    0,
                    true,
                    &mut None,
                    None,
                    None,
                    &HashMap::new(),
                )
            })
            .expect("draw dashboard");
    };
    draw(&mut terminal, &app);

    let text = terminal_buffer_text(&terminal);
    let streak_line = text
        .lines()
        .find(|line| line.contains("504 STREAK"))
        .expect("dedicated 504 STREAK line");
    assert!(
        streak_line.contains("504×4"),
        "the storm count must surface on its own line: {streak_line}"
    );
    assert!(
        streak_line.contains("run_command@deadline_timeout@execution"),
        "the streak must name the tool and failure class: {streak_line}"
    );

    // The warning disappears as soon as the tool answers within its deadline.
    app.apply_server_ui_event(crate::state::ServerUiEvent::RecordToolCallOutcome {
        tool: "run_command".to_string(),
        gateway_timeout_reason: None,
    });
    draw(&mut terminal, &app);
    let text = terminal_buffer_text(&terminal);
    assert!(
        !text.contains("504×"),
        "a successful call must clear the warning: {text}"
    );

    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn main_dashboard_marks_partially_priced_usage_with_unpriced_tail() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!("catdesk-main-mixed-pricing-{unique}"));
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let config_path = workspace.join("config.toml");
    let mut app =
        AppState::new_for_test(3200, workspace.to_string_lossy().into_owned(), config_path)
            .expect("create app");
    app.usage_history_visible = true;

    // Legacy history prices at $65; the unknown future model adds unpriced
    // tokens that must surface as a "+N/A" tail instead of vanishing.
    app.usage_by_model
        .entry(super::state::GPT_5_6_AND_EARLIER_USAGE_BUCKET.to_string())
        .or_default()
        .accumulate(2_000_000, 1_000_000, 3);
    app.usage_by_model
        .entry("model:gpt-9-future".to_string())
        .or_default()
        .accumulate(4_000_000, 4_000_000, 2);

    let mut terminal = Terminal::new(TestBackend::new(180, 44)).expect("create terminal");
    let mut log_view = None;
    let revealed_logs = HashMap::new();
    terminal
        .draw(|frame| {
            draw_ui(
                frame,
                &app,
                0,
                Duration::from_secs(120),
                0,
                true,
                &mut log_view,
                None,
                None,
                &revealed_logs,
            )
        })
        .expect("draw mixed pricing dashboard");

    let text = terminal_buffer_text(&terminal);
    let total_line = status_row(&text, "All-time");
    assert!(total_line.contains("$65+N/A"), "{total_line}");

    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn main_dashboard_combines_priced_model_buckets_into_one_total() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!("catdesk-main-combined-{unique}"));
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let config_path = workspace.join("config.toml");
    let mut app =
        AppState::new_for_test(3200, workspace.to_string_lossy().into_owned(), config_path)
            .expect("create app");
    app.usage_history_visible = true;

    // Historic legacy usage ($65) plus current unattributed turns ($5): both
    // buckets are priced, so the total sums them without any N/A tail.
    app.usage_by_model
        .entry(super::state::GPT_5_6_AND_EARLIER_USAGE_BUCKET.to_string())
        .or_default()
        .accumulate(2_000_000, 1_000_000, 3);
    app.usage_by_model
        .entry(super::usage_pricing::FALLBACK_USAGE_BUCKET.to_string())
        .or_default()
        .accumulate(0, 1_000_000, 1);

    let mut terminal = Terminal::new(TestBackend::new(180, 44)).expect("create terminal");
    let mut log_view = None;
    let revealed_logs = HashMap::new();
    terminal
        .draw(|frame| {
            draw_ui(
                frame,
                &app,
                0,
                Duration::from_secs(120),
                0,
                true,
                &mut log_view,
                None,
                None,
                &revealed_logs,
            )
        })
        .expect("draw combined pricing dashboard");

    let text = terminal_buffer_text(&terminal);
    let total_line = status_row(&text, "All-time");
    assert!(total_line.contains("$70"), "{total_line}");
    assert!(!total_line.contains("N/A"), "{total_line}");

    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn main_dashboard_renders_only_latest_active_flow_row() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!("catdesk-main-flow-row-{unique}"));
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let config_path = workspace.join("config.toml");
    let mut app =
        AppState::new_for_test(3200, workspace.to_string_lossy().into_owned(), config_path)
            .expect("create app");
    app.server_running = true;
    app.ngrok_running = true;
    app.record_flow(
        "session:a",
        &["tools/call:run_command › echo dashboard".to_string()],
        FlowDirection::Forward,
    );
    app.record_flow_turn_usage("session:a", 45, 2_100, CostEstimate::default());
    app.record_flow(
        "session:b",
        &["tools/call:poll_command › job 123".to_string()],
        FlowDirection::Forward,
    );
    app.record_flow(
        "session:c",
        &["tools/call:search › dashboard status".to_string()],
        FlowDirection::Forward,
    );
    app.record_flow_turn_usage(
        "session:c",
        12,
        345,
        CostEstimate::for_tool_call("model:gpt-6.2-astra", 12, 345),
    );

    let mut terminal = Terminal::new(TestBackend::new(180, 44)).expect("create terminal");
    let mut log_view = None;
    let revealed_logs = HashMap::new();
    terminal
        .draw(|frame| {
            draw_ui(
                frame,
                &app,
                0,
                Duration::from_secs(120),
                0,
                true,
                &mut log_view,
                None,
                None,
                &revealed_logs,
            )
        })
        .expect("draw flow dashboard");

    let text = terminal_buffer_text(&terminal);
    let flow_rows = text
        .lines()
        .filter(|line| line.contains("Your computer"))
        .collect::<Vec<_>>();
    assert_eq!(
        flow_rows.len(),
        1,
        "normal status must collapse all active flows into one dashboard row: {flow_rows:?}"
    );
    let row = flow_rows[0];
    for expected in ["ChatGPT Web", "search", "↓REQ 12", "↑RES 345"] {
        assert!(
            row.contains(expected),
            "latest flow row missing {expected}: {row}"
        );
    }
    for stale in ["run_command", "poll_command"] {
        assert!(
            !row.contains(stale),
            "latest flow row must not show stale action {stale}: {row}"
        );
    }

    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn main_dashboard_keeps_requests_visible_without_flow_slots() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!("catdesk-main-requests-{unique}"));
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let config_path = workspace.join("config.toml");
    let mut app =
        AppState::new_for_test(3200, workspace.to_string_lossy().into_owned(), config_path)
            .expect("create app");
    app.request_count = 42;
    app.total_request_count = 142;

    let mut terminal = Terminal::new(TestBackend::new(180, 28)).expect("create terminal");
    let mut log_view = None;
    let revealed_logs = HashMap::new();
    terminal
        .draw(|frame| {
            draw_ui(
                frame,
                &app,
                0,
                Duration::from_secs(120),
                0,
                true,
                &mut log_view,
                None,
                None,
                &revealed_logs,
            )
        })
        .expect("draw compact dashboard");

    let text = terminal_buffer_text(&terminal);
    assert_eq!(
        usage_cells(&text, "Session")[0],
        "42",
        "session request counter must remain in the always-visible status area"
    );

    // The persisted total lives in the usage history view, which must fit too.
    app.usage_history_visible = true;
    terminal
        .draw(|frame| {
            draw_ui(
                frame,
                &app,
                0,
                Duration::from_secs(120),
                0,
                true,
                &mut None,
                None,
                None,
                &HashMap::new(),
            )
        })
        .expect("draw compact dashboard with usage history");
    let text = terminal_buffer_text(&terminal);
    assert_eq!(
        usage_cells(&text, "All-time")[0],
        "142",
        "persisted total request counter must remain visible in the usage history"
    );

    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn main_dashboard_defaults_to_live_and_session_usage() {
    // Day/all-time history is still persisted but hidden until `u` toggles
    // it: the default Status panel shows only the live and session rows.
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!("catdesk-usage-compact-{unique}"));
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let config_path = workspace.join("config.toml");
    let mut app =
        AppState::new_for_test(3200, workspace.to_string_lossy().into_owned(), config_path)
            .expect("create app");
    app.usage_by_model
        .entry(super::usage_pricing::FALLBACK_USAGE_BUCKET.to_string())
        .or_default()
        .accumulate(0, 1_600_000, 20);
    app.record_turn_usage(
        super::usage_pricing::FALLBACK_USAGE_BUCKET,
        2_000,
        1_000_000,
    );
    app.request_count = 42;
    app.total_request_count = 142;

    let draw = |app: &AppState| {
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("create terminal");
        terminal
            .draw(|frame| {
                draw_ui(
                    frame,
                    app,
                    0,
                    Duration::from_secs(120),
                    0,
                    true,
                    &mut None,
                    None,
                    None,
                    &HashMap::new(),
                )
            })
            .expect("draw dashboard");
        terminal_buffer_text(&terminal)
    };

    let text = draw(&app);
    // Columns: REQS CALLS TOKENS COST RATE (+ session duration).
    let cells = |values: &[&str]| {
        values
            .iter()
            .map(|value| value.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        usage_cells(&text, "Now (60s)"),
        cells(&["—", "1", "1M", "$5.06", "$304/h"])
    );
    assert_eq!(
        usage_cells(&text, "Session"),
        cells(&["42", "1", "1M", "$5.06", "$152/h", "2m", "0s"])
    );
    for hidden in [
        "Today",
        "Avg/day",
        "All-time",
        "TRACKED",
        "LAST 7 DAYS",
        "BURN",
    ] {
        assert!(
            !text.contains(hidden),
            "compact view must hide {hidden}: {text}"
        );
    }
    assert!(text.contains("[u] History"), "{text}");

    app.usage_history_visible = true;
    let text = draw(&app);
    assert_eq!(usage_cells(&text, "All-time")[0], "142");
    assert!(text.contains("LAST 7 DAYS"), "{text}");

    app.usage_history_visible = false;
    app.ui_language = UiLanguage::TraditionalChinese;
    let text = draw(&app).replace(' ', "");
    for expected in ["即時(60秒)", "工作階段", "速率", "用量歷史"] {
        assert!(
            text.contains(expected),
            "missing compact zh text {expected}: {text}"
        );
    }
    assert!(!text.contains("累計"), "{text}");

    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn usage_table_fits_the_120_column_mascot_layout() {
    // Worst realistic widths at the narrowest mascot layout: partially priced
    // cost tails in both cost columns and a long session in BURN. Every cell
    // must render whole and separated, in English and Traditional Chinese.
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!("catdesk-usage-120-{unique}"));
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let config_path = workspace.join("config.toml");
    let mut app =
        AppState::new_for_test(3200, workspace.to_string_lossy().into_owned(), config_path)
            .expect("create app");
    app.usage_history_visible = true;
    app.server_running = true;
    app.ngrok_running = true;
    app.record_flow(
        "session:a",
        &["tools/call:read".to_string()],
        FlowDirection::Forward,
    );
    app.usage_by_model
        .entry(super::usage_pricing::FALLBACK_USAGE_BUCKET.to_string())
        .or_default()
        .accumulate(0, 24_600, 9);
    app.usage_by_model
        .entry("model:gpt-9-future".to_string())
        .or_default()
        .accumulate(1_000, 1_000, 1);
    app.request_count = 123_456;
    app.total_request_count = 1_234_567;
    // $125 over the session, and 120 partially priced tracked days ($1 each
    // plus an unpriced tail) with 1,029 requests a day.
    app.session_usage_totals.accumulate(0, 25_000_000, 1);
    app.session_usage_cost =
        CostEstimate::for_tool_call(super::usage_pricing::FALLBACK_USAGE_BUCKET, 0, 25_000_000);
    let today = crate::state::local_now();
    for back in 200..320 {
        let day = crate::state::local_usage_day_key(today - time::Duration::days(back));
        let usage = app.daily_usage_by_model.entry(day.clone()).or_default();
        usage
            .entry(super::usage_pricing::FALLBACK_USAGE_BUCKET.to_string())
            .or_default()
            .accumulate(0, 200_000, 1);
        usage
            .entry("model:gpt-9-future".to_string())
            .or_default()
            .accumulate(1_000, 0, 1);
        app.daily_request_counts.insert(day, 1_029);
    }
    let session = Duration::from_secs(12 * 3600 + 34 * 60);

    for language in [UiLanguage::English, UiLanguage::TraditionalChinese] {
        app.ui_language = language;
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("create terminal");
        terminal
            .draw(|frame| {
                draw_ui(
                    frame,
                    &app,
                    0,
                    session,
                    0,
                    true,
                    &mut None,
                    None,
                    None,
                    &HashMap::new(),
                )
            })
            .expect("draw 120-column dashboard");
        let text = terminal_buffer_text(&terminal);
        // Wide CJK glyphs occupy two cells; the buffer dump shows the second
        // (continuation) cell as a space.
        let all_time = usage_cells(&text, language.text("All-time", "累 計"));
        assert_eq!(
            all_time,
            [
                "1234567",
                "10",
                "1K",
                "25.6K",
                "26.6K",
                "$0.123+N/A",
                "$0.0123+N/A"
            ]
            .map(str::to_string)
            .to_vec(),
            "{language:?}: {text}"
        );
        let burn = status_row(&text, language.text("BURN", "消 耗 速 率"));
        assert!(burn.contains("$9.95/h · 12h 34m"), "{language:?}: {burn}");
        let tracked = status_row(&text, language.text("TRACKED", "追 蹤"));
        for expected in ["$120+N/A", "24.1M", "Σ 123480"] {
            assert!(tracked.contains(expected), "{language:?}: {tracked}");
        }
        assert!(
            text.contains(language.text("Your computer", "你 的 電 腦")),
            "the flow row must still fit: {text}"
        );
    }

    // The default compact view must fit the same worst case: 6-digit session
    // requests, $125 over 12h 34m, and the trailing session duration.
    app.usage_history_visible = false;
    for language in [UiLanguage::English, UiLanguage::TraditionalChinese] {
        app.ui_language = language;
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("create terminal");
        terminal
            .draw(|frame| {
                draw_ui(
                    frame,
                    &app,
                    0,
                    session,
                    0,
                    true,
                    &mut None,
                    None,
                    None,
                    &HashMap::new(),
                )
            })
            .expect("draw 120-column compact dashboard");
        let text = terminal_buffer_text(&terminal);
        assert_eq!(
            usage_cells(&text, language.text("Session", "工 作 階 段")),
            ["123456", "1", "25M", "$125", "$9.95/h", "12h", "34m"]
                .map(str::to_string)
                .to_vec(),
            "{language:?}: {text}"
        );
    }

    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn usage_table_prices_live_and_session_rows_by_the_reported_model() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!("catdesk-usage-priced-{unique}"));
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let mut app = AppState::new_for_test(
        3200,
        workspace.to_string_lossy().into_owned(),
        workspace.join("config.toml"),
    )
    .expect("create app");
    app.server_running = true;
    app.ngrok_running = true;
    let render = |app: &AppState, label: &str| {
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("create terminal");
        terminal
            .draw(|frame| {
                draw_ui(
                    frame,
                    app,
                    0,
                    Duration::from_secs(60),
                    0,
                    true,
                    &mut None,
                    None,
                    None,
                    &HashMap::new(),
                )
            })
            .expect("draw dashboard");
        usage_cells(&terminal_buffer_text(&terminal), label)
    };
    let cost_cell = |cells: Vec<String>| cells[3].clone();

    // Only calls without a priced model: tokens, no dollars.
    app.record_turn_usage(crate::usage_pricing::UNPRICED_USAGE_BUCKET, 100, 50);
    assert_eq!(cost_cell(render(&app, "Session")), "N/A");
    assert_eq!(cost_cell(render(&app, "Now (60s)")), "N/A");

    // GPT-6 Sol: $2 per 1M tokens the model reads (tool results).
    app.record_turn_usage("model:gpt-6-sol", 0, 1_000_000);
    assert_eq!(cost_cell(render(&app, "Session")), "$2+N/A");
    assert_eq!(cost_cell(render(&app, "Now (60s)")), "$2+N/A");

    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn parses_terminal_profile_choice() {
    assert_eq!(parse_terminal_profile_choice(""), Some(true));
    assert_eq!(parse_terminal_profile_choice(" y "), Some(true));
    assert_eq!(parse_terminal_profile_choice("YES"), Some(true));
    assert_eq!(parse_terminal_profile_choice("n"), Some(false));
    assert_eq!(parse_terminal_profile_choice(" No "), Some(false));
    assert_eq!(parse_terminal_profile_choice("maybe"), None);
}

#[test]
fn normalizes_plain_ngrok_token() {
    assert_eq!(
        normalize_ngrok_authtoken_input("  test-token-123  "),
        "test-token-123"
    );
}

#[test]
fn extracts_token_from_ngrok_command() {
    assert_eq!(
        normalize_ngrok_authtoken_input("ngrok config add-authtoken test-token-123"),
        "test-token-123"
    );
}

#[test]
fn detects_ctrl_v_as_clipboard_paste() {
    assert!(crate::tui::clipboard::key_is_clipboard_paste(
        &KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL)
    ));
}

#[test]
fn detects_shift_insert_as_clipboard_paste() {
    assert!(crate::tui::clipboard::key_is_clipboard_paste(
        &KeyEvent::new(KeyCode::Insert, KeyModifiers::SHIFT)
    ));
}

#[test]
fn q_does_not_cancel_text_input() {
    assert!(!crate::tui::clipboard::text_input_key_is_cancel(
        KeyCode::Char('q')
    ));
    assert!(!crate::tui::clipboard::text_input_key_is_cancel(
        KeyCode::Char('Q')
    ));
    assert!(crate::tui::clipboard::text_input_key_is_cancel(
        KeyCode::Esc
    ));
}

#[test]
fn masks_slug_in_post_mcp_logs_until_revealed() {
    let message = "POST /secret-slug/mcp flow=stateless [tools/list(id=1)]";
    assert_eq!(
        mask_mcp_path_in_log(message, false),
        "POST /▓▓▓▓▓▓▓▓/mcp flow=stateless [tools/list(id=1)]"
    );
    assert_eq!(mask_mcp_path_in_log(message, true), message);

    let directional = "→ POST /secret-slug/mcp tools/list id=1";
    assert_eq!(
        mask_mcp_path_in_log(directional, false),
        "→ POST /▓▓▓▓▓▓▓▓/mcp tools/list id=1"
    );
}

#[test]
fn leaves_non_mcp_post_logs_unchanged() {
    let message = "POST /layout/show-detail ok";
    assert_eq!(mask_mcp_path_in_log(message, false), message);
}

#[test]
fn log_view_maps_wrapped_rows_back_to_the_same_log_id() {
    let view = LogView {
        max_scroll: 5,
        effective_scroll: 2,
        area: Rect::new(10, 20, 80, 5),
        visible_log_ids: vec![41, 41, 42],
    };

    assert_eq!(view.log_id_at(11, 21), Some(41));
    assert_eq!(view.log_id_at(11, 22), Some(41));
    assert_eq!(view.log_id_at(11, 23), Some(42));
    assert_eq!(view.log_id_at(11, 20), None);
    assert_eq!(view.log_id_at(10, 21), None);
}

#[test]
fn long_log_messages_wrap_without_losing_text() {
    let lines = wrap_log_message("alpha beta gamma delta", 10);
    assert_eq!(lines, vec!["alpha beta", "gamma", "delta"]);
    assert_eq!(lines.join(" "), "alpha beta gamma delta");

    let hard_wrapped = wrap_log_message("abcdefghijkl", 5);
    assert_eq!(hard_wrapped, vec!["abcde", "fghij", "kl"]);

    let cjk_wrapped = wrap_log_message("中文測試", 6);
    assert_eq!(cjk_wrapped, vec!["中文測", "試"]);
    assert!(
        cjk_wrapped
            .iter()
            .all(|line| terminal_cell_width(line) <= 6)
    );
}

#[test]
fn display_width_helpers_use_terminal_cells_for_cjk_text() {
    assert_eq!(terminal_cell_width("abc"), 3);
    assert_eq!(terminal_cell_width("繁中"), 4);
    assert_eq!(terminal_cell_width(" 已複製！ "), 10);

    let padded = pad_right_to_cell_width("繁中", 6);
    assert_eq!(terminal_cell_width(&padded), 6);
    assert_eq!(padded, "繁中  ");

    let trimmed = trim_line("繁體中文測試", 7);
    assert_eq!(trimmed, "繁體...");
    assert_eq!(terminal_cell_width(&trimmed), 7);
}

#[test]
fn traditional_chinese_runtime_logs_translate_operator_facing_messages() {
    let zh = UiLanguage::TraditionalChinese;
    for (english, expected) in [
        ("Mode: Both", "模式：兩者"),
        ("Tool mode: read-only", "工具模式：唯讀"),
        ("Widget detail mode: Expanded", "Widget 詳細模式：展開"),
        (
            "Set CatDesk as co-author: enabled",
            "將 CatDesk 設為共同作者：已啟用",
        ),
        (
            "Saved ngrok domain to /tmp/config.toml",
            "已儲存 ngrok 網域至 /tmp/config.toml",
        ),
        ("Local browsers: Google Chrome", "本機瀏覽器：Google Chrome"),
        (
            "Using browser: Google Chrome (/Applications/Google Chrome.app) -> launch new browser instance",
            "使用瀏覽器：Google Chrome (/Applications/Google Chrome.app) -> 啟動新的瀏覽器執行個體",
        ),
        (
            "Failed to launch Google Chrome with remote debugging: denied",
            "無法以遠端除錯模式啟動 Google Chrome：denied",
        ),
        ("ngrok tunnel exited", "ngrok 隧道已結束"),
        (
            "← JSON-RPC parse error bytes=12 message=bad",
            "← JSON-RPC 解析錯誤 bytes=12 message=bad",
        ),
    ] {
        assert_eq!(localize_log_message(english, zh), expected, "{english}");
    }

    assert_eq!(
        localize_log_message("Mode: Both", UiLanguage::English),
        "Mode: Both"
    );
}

#[tokio::test]
async fn reserved_mcp_listener_accepts_tcp_before_axum_serve_starts() {
    let listener = super::reserve_mcp_listener(0)
        .await
        .expect("reserve MCP listener");
    let address = listener.local_addr().expect("reserved listener address");
    let connected = tokio::time::timeout(
        Duration::from_millis(250),
        tokio::net::TcpStream::connect(address),
    )
    .await
    .expect("TCP connect timed out before axum started")
    .expect("reserved listener refused TCP connect before axum started");
    drop(connected);
    drop(listener);
}

#[test]
fn exported_log_filename_includes_utc_offset() {
    let utc = time::OffsetDateTime::from_unix_timestamp(0).expect("unix epoch");
    assert_eq!(
        format_log_export_filename(utc).expect("format UTC filename"),
        "catdesk-19700101-000000-000Z.log"
    );

    let seoul = utc.to_offset(time::UtcOffset::from_hms(9, 0, 0).expect("UTC+09"));
    assert_eq!(
        format_log_export_filename(seoul).expect("format local filename"),
        "catdesk-19700101-090000-000+0900.log"
    );
}

#[test]
fn exported_logs_are_plain_text_and_mask_secrets() {
    let root = std::env::temp_dir().join(format!(
        "catdesk-log-export-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let logs = vec![super::state::LogEntry {
        id: 1,
        time: "12:34:56".into(),
        level: "INFO",
        message: "MCP Server URL: https://example.ngrok.app/secret/mcp".into(),
    }];

    let path = export_logs_to_dir(&logs, &root).expect("export logs");
    let text = std::fs::read_to_string(&path).expect("read exported logs");
    assert!(text.contains("12:34:56 INFO"));
    assert!(text.contains(crate::tui::logs::MCP_URL_MASK));
    assert!(!text.contains("https://example.ngrok.app/secret/mcp"));

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn connector_refresh_notice_explains_remove_and_readd_flow() {
    let backend = TestBackend::new(100, 24);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|frame| {
            draw_chatgpt_connector_refresh_notice(
                frame,
                UiLanguage::English,
                Some("https://example.ngrok.app/secret/mcp"),
                None,
            )
        })
        .expect("draw connector refresh notice");

    let buffer = terminal.backend().buffer();
    let text = (0..24)
        .map(|row| {
            (0..100)
                .map(|column| buffer[(column, row)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert!(text.contains("CatDesk Connector Refresh Required"));
    assert!(text.contains("The connector changed in this update. Please folow below step:"));
    assert!(text.contains("https://chatgpt.com/#settings/Plugins"));
    assert!(text.contains("2. Find CatDesk and click it"));
    assert!(text.contains("3. Click the ... button on upper right corner"));
    assert!(text.contains("4. Click delete"));
    assert!(text.contains("5. Open connector settings:"));
    assert!(text.contains("6. Click Create app"));
    assert!(text.contains("7. Fill in the form:"));
    assert!(text.contains("8. Click I understand and want to continue"));
    assert!(text.contains("9. Click Create"));
    assert!(text.contains(crate::tui::logs::MCP_URL_MASK));
    assert!(text.contains("Click to reveal"));
    assert!(!text.contains("https://example.ngrok.app/secret/mcp"));
    assert!(!text.contains("[c]"));
    assert!(text.contains("I've re-added CatDesk"));
    assert!(text.contains("Remind me next launch"));
}

#[test]
fn connector_refresh_notice_renders_traditional_chinese() {
    let mut terminal = Terminal::new(TestBackend::new(120, 28)).expect("create terminal");
    terminal
        .draw(|frame| {
            draw_chatgpt_connector_refresh_notice(
                frame,
                UiLanguage::TraditionalChinese,
                Some("https://example.ngrok.app/secret/mcp"),
                None,
            )
        })
        .expect("draw chinese connector refresh notice");

    let text = terminal_buffer_text(&terminal).replace(' ', "");
    for expected in [
        "需要重新整理CatDeskConnector",
        "此更新變更了Connector",
        "移除CatDesk",
        "找到CatDesk並點擊它",
        "重新加入CatDesk",
        "開啟Connector設定",
        "填寫表單",
        "名稱│CatDesk",
        "MCP伺服器URL",
        "點擊顯示",
        "複製設定連結",
        "我已重新加入CatDesk",
        "下次啟動再提醒我",
    ] {
        assert!(
            text.contains(expected),
            "missing translated text: {expected}"
        );
    }
}

#[test]
fn connector_refresh_notice_reveals_mcp_url_with_same_security_ui() {
    let backend = TestBackend::new(100, 24);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let url = "https://example.ngrok.app/secret/mcp";

    terminal
        .draw(|frame| {
            draw_chatgpt_connector_refresh_notice(
                frame,
                UiLanguage::English,
                Some(url),
                Some(std::time::Duration::from_secs(10)),
            )
        })
        .expect("draw revealed connector refresh notice");

    let buffer = terminal.backend().buffer();
    let text = (0..24)
        .map(|row| {
            (0..100)
                .map(|column| buffer[(column, row)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert!(text.contains(url));
    assert!(text.contains("[ EXPOSED 10s ]"));
    assert!(!text.contains("Click to reveal"));
}

#[test]
fn bootstrap_phase_lines_follow_widget_detail_mode() {
    let palette = crate::palette::TUI_PALETTE;
    let status_style = ratatui::style::Style::default();

    let disabled = flow_phase_lines(
        None,
        crate::state::ShowDetailMode::Disable,
        &palette,
        status_style,
        UiLanguage::English,
        0,
    );
    let expanded = flow_phase_lines(
        None,
        crate::state::ShowDetailMode::Expanded,
        &palette,
        status_style,
        UiLanguage::English,
        0,
    );
    let collapsed = flow_phase_lines(
        None,
        crate::state::ShowDetailMode::Collapsed,
        &palette,
        status_style,
        UiLanguage::English,
        0,
    );

    assert_eq!(disabled.len(), 1);
    assert_eq!(expanded.len(), 2);
    assert_eq!(collapsed.len(), 2);
}

#[test]
fn bootstrap_phase_lines_render_traditional_chinese() {
    let palette = crate::palette::TUI_PALETTE;
    let lines = flow_phase_lines(
        None,
        crate::state::ShowDetailMode::Expanded,
        &palette,
        ratatui::style::Style::default(),
        UiLanguage::TraditionalChinese,
        0,
    );
    let text = lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .map(|span| span.content.as_ref())
        .collect::<String>()
        .replace(' ', "");
    assert!(text.contains("階段1連線中"));
    assert!(text.contains("階段2載入Widget"));
}

#[test]
fn tui_header_places_package_version_at_top_right() {
    let backend = TestBackend::new(60, 3);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let palette = crate::palette::TUI_PALETTE;

    terminal
        .draw(|frame| draw_tui_header(frame, frame.area(), &palette, "CatDesk"))
        .expect("draw header");

    let buffer = terminal.backend().buffer();
    let row = (0..60)
        .map(|column| buffer[(column, 1)].symbol())
        .collect::<String>();
    let version = build_info::version_label(build_info::VERSION, build_info::GIT_SHA);

    assert!(row.contains("CatDesk"));
    assert!(row.ends_with(&format!("{version} │")));
}

#[test]
fn settings_sandbox_row_shows_state_and_disable_warning() {
    let render = |sandbox_enabled: bool, confirm_disable_sandbox: bool| {
        let mut terminal = Terminal::new(TestBackend::new(200, 80)).expect("create terminal");
        terminal
            .draw(|frame| {
                draw_settings(
                    frame,
                    ToolMode::MultiTools,
                    crate::state::ShowDetailMode::Expanded,
                    WidgetCornerStyle::Rounded,
                    UiLanguage::English,
                    false,
                    sandbox_enabled,
                    false,
                    "test-slug",
                    None,
                    &UsageTotals::default(),
                    0,
                    false,
                    confirm_disable_sandbox,
                )
            })
            .expect("draw settings");
        terminal_buffer_text(&terminal)
    };

    let enabled = render(true, false);
    assert!(
        enabled.contains("Command sandbox"),
        "missing sandbox section"
    );
    assert!(enabled.contains("Sandbox run_command and start_command"));
    assert!(enabled.contains("uses bubblewrap"));
    assert!(!enabled.contains("Press Enter again to confirm"));

    let confirming = render(true, true);
    assert!(confirming.contains("Press Enter again to confirm"));

    let disabled = render(false, false);
    assert!(disabled.contains("[disabled]"));
}

fn detected_browser(
    name: &str,
    mcp_supported: bool,
    active: bool,
    target: Option<&str>,
) -> crate::browser::DetectedBrowser {
    crate::browser::DetectedBrowser {
        name: name.to_string(),
        binary: name.to_lowercase(),
        path: format!("/usr/bin/{}", name.to_lowercase()),
        remote_debugging: mcp_supported,
        remote_debug_hint: String::new(),
        mcp_supported,
        support_note: String::new(),
        remote_debug_active: active,
        remote_debug_target: target.map(str::to_string),
        remote_debug_pid: None,
    }
}

fn draw_dashboard_text(app: &AppState, width: u16, height: u16) -> (Terminal<TestBackend>, String) {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("create terminal");
    terminal
        .draw(|frame| {
            draw_ui(
                frame,
                app,
                0,
                Duration::ZERO,
                0,
                true,
                &mut None,
                None,
                None,
                &HashMap::new(),
            )
        })
        .expect("draw dashboard");
    let text = terminal_buffer_text(&terminal);
    (terminal, text)
}

fn browser_test_app(tag: &str) -> (AppState, std::path::PathBuf) {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!("catdesk-{tag}-{unique}"));
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let app = AppState::new_for_test(
        3200,
        workspace.to_string_lossy().into_owned(),
        workspace.join("config.toml"),
    )
    .expect("create app");
    (app, workspace)
}

/// Wide glyphs leave blank cells behind in the buffer; compare without spaces.
fn squash(text: &str) -> String {
    text.replace(' ', "")
}

/// First rendered row containing `label`, ignoring the blank cells wide glyphs leave.
fn row_with<'a>(text: &'a str, label: &str) -> &'a str {
    text.lines()
        .find(|line| squash(line).contains(&squash(label)))
        .unwrap_or_else(|| panic!("missing row {label}: {text}"))
}

/// The Browsers status row: its label followed by a state dot. (The zh label
/// "瀏覽器" is also the Browser mode value on the SYSTEM row, so the dot disambiguates.)
fn is_browsers_row(line: &str, label: &str) -> bool {
    let line = squash(line);
    line.contains(&format!("{}●", squash(label))) || line.contains(&format!("{}○", squash(label)))
}

fn browsers_row<'a>(text: &'a str, label: &str) -> &'a str {
    text.lines()
        .find(|line| is_browsers_row(line, label))
        .unwrap_or_else(|| panic!("missing Browsers row: {text}"))
}

/// Foreground colour of the first `symbol` cell on the Browsers row labelled `row_label`.
fn cell_color_at(
    terminal: &Terminal<TestBackend>,
    text: &str,
    row_label: &str,
    symbol: &str,
) -> ratatui::style::Color {
    let (row_index, row) = text
        .lines()
        .enumerate()
        .find(|(_, line)| is_browsers_row(line, row_label))
        .unwrap_or_else(|| panic!("missing row {row_label}: {text}"));
    let buffer = terminal.backend().buffer();
    let column = (0..buffer.area.width)
        .find(|column| buffer[(*column, row_index as u16)].symbol() == symbol)
        .unwrap_or_else(|| panic!("no {symbol} on row {row}"));
    buffer[(column, row_index as u16)].fg
}

#[test]
fn dashboard_shows_one_consolidated_browsers_row_at_all_sizes() {
    use crate::state::Mode;
    use ratatui::style::Color;

    for language in [UiLanguage::English, UiLanguage::TraditionalChinese] {
        let label = language.text("Browsers", "瀏覽器");
        for (width, height) in [(180, 44), (120, 40), (80, 24)] {
            let case = format!("{language:?} {width}x{height}");
            let (mut app, workspace) = browser_test_app("browsers-row");
            app.ui_language = language;
            app.detected_browsers = vec![
                detected_browser("Chrome", true, true, Some("127.0.0.1:9222")),
                detected_browser("Brave", true, false, None),
                detected_browser("Safari", false, false, None),
            ];
            app.selected_browser = Some(app.detected_browsers[0].clone());

            // Browser mode off: hollow muted dot.
            app.mode = Mode::Computer;
            let (terminal, text) = draw_dashboard_text(&app, width, height);
            let row = browsers_row(&text, label).to_string();
            assert!(row.contains('○'), "{case}: {text}");
            assert_eq!(
                cell_color_at(&terminal, &text, label, "○"),
                crate::palette::TUI_PALETTE.muted_fg,
                "{case}"
            );
            assert!(!text.contains("DEVTOOLS"), "{case}: {text}");
            assert!(!squash(&text).contains("Remoteconnected") && !text.contains("遠端已連線"));
            assert_eq!(
                squash(&text).matches(&squash(label)).count(),
                1,
                "{case}: {text}"
            );
            // MCP / tunnel / mode info stays on its own row.
            let system = row_with(&text, language.text("SYSTEM", "系統"));
            assert!(
                system.contains("MCP") && system.contains("NGROK"),
                "{case}: {system}"
            );
            assert!(!is_browsers_row(system, label), "{case}: {system}");
            // The tail of the status panel must not be pushed out.
            assert!(
                squash(&text).contains(language.text("HOST", "主機")),
                "{case}: {text}"
            );

            // Browser mode enabled but the bridge is down: amber hollow dot.
            app.mode = Mode::Browser;
            let (terminal, text) = draw_dashboard_text(&app, width, height);
            assert_eq!(
                cell_color_at(&terminal, &text, label, "○"),
                Color::Rgb(188, 141, 94),
                "{case}"
            );

            // Running: filled green dot.
            app.devtools_running = true;
            let (terminal, text) = draw_dashboard_text(&app, width, height);
            let row = browsers_row(&text, label).to_string();
            assert!(row.contains('●') && !row.contains('○'), "{case}: {row}");
            assert_eq!(
                cell_color_at(&terminal, &text, label, "●"),
                Color::Rgb(115, 165, 135),
                "{case}"
            );
            let compact = squash(&row);
            assert!(compact.contains("Chrome(127.0.0.1:9222)"), "{case}: {row}");
            assert!(compact.contains("Brave"), "{case}: {row}");
            let _ = std::fs::remove_dir_all(workspace);
        }
    }
}

#[test]
fn browsers_line_formats_selection_target_and_collapses_the_rest() {
    use crate::tui::dashboard::status_browsers_line;
    let palette = crate::palette::TUI_PALETTE;
    let style = ratatui::style::Style::default();
    let (mut app, workspace) = browser_test_app("browsers-line");
    let line_text = |app: &AppState, width: usize| {
        status_browsers_line(app, &palette, width, style)
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
    };

    // Nothing detected or selected.
    let empty = line_text(&app, 60);
    assert!(
        empty.contains("Browsers") && empty.trim_end().ends_with("--"),
        "{empty}"
    );

    app.detected_browsers = vec![
        detected_browser("Chrome", true, true, Some("pipe")),
        detected_browser("Brave", true, false, None),
        detected_browser("Safari", false, false, None),
        detected_browser("Vivaldi", true, false, None),
    ];
    // A "pipe" target is not a port target: the name stays bare.
    app.selected_browser = Some(app.detected_browsers[0].clone());
    let pipe = line_text(&app, 80);
    assert!(pipe.contains("Chrome") && !pipe.contains("pipe"), "{pipe}");
    assert!(pipe.contains("Brave") && pipe.contains("Safari") && pipe.contains("Vivaldi"));

    // Remote debugging without an active port target also stays bare.
    app.detected_browsers[0].remote_debug_active = false;
    app.detected_browsers[0].remote_debug_target = Some("127.0.0.1:9222".into());
    app.selected_browser = Some(app.detected_browsers[0].clone());
    assert!(!line_text(&app, 80).contains("9222"));

    app.detected_browsers[0].remote_debug_active = true;
    app.selected_browser = Some(app.detected_browsers[0].clone());
    let active = line_text(&app, 80);
    assert!(active.contains("Chrome (127.0.0.1:9222)"), "{active}");

    // Out of room: the tail collapses to " +N" and never overflows.
    let tight = line_text(&app, 49);
    assert!(tight.contains(" +"), "{tight}");
    assert!(terminal_cell_width(&tight) <= 49, "{tight}");
    assert!(!tight.contains("Vivaldi"), "{tight}");

    // The label pads to the shared status label width when there is room.
    let roomy = line_text(&app, 80);
    assert!(roomy.starts_with("  Browsers      "), "{roomy:?}");

    // Unsupported browsers are dimmed, supported ones are not.
    let line = status_browsers_line(&app, &palette, 80, style);
    let modifier_of = |name: &str| {
        line.spans
            .iter()
            .find(|span| span.content == name)
            .unwrap_or_else(|| panic!("no span for {name}"))
            .style
            .add_modifier
    };
    assert!(modifier_of("Safari").contains(ratatui::style::Modifier::DIM));
    assert!(!modifier_of("Brave").contains(ratatui::style::Modifier::DIM));

    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn dashboard_chat_count_replaces_remote_connected_indicator() {
    // The fork never had the upstream "Remote connected V/X" row; ACTIVITY
    // CHATS counts live flows (an accurate metric) and must stay, while the
    // remote flag only drives the flow-row placeholder.
    for language in [UiLanguage::English, UiLanguage::TraditionalChinese] {
        let (mut app, workspace) = browser_test_app("no-remote-indicator");
        app.ui_language = language;
        let idle = draw_dashboard_text(&app, 180, 44).1;
        assert!(squash(&idle).contains(&squash(language.text("awaiting connection", "等待連線"))));
        assert!(squash(&idle).contains(&squash(language.text("CHATS", "聊天"))));
        app.remote_connected = true;
        let connected = draw_dashboard_text(&app, 180, 44).1;
        assert!(
            squash(&connected).contains(&squash(language.text("awaiting request", "等待請求")))
        );
        for text in [&idle, &connected] {
            assert!(
                !squash(text).contains("Remoteconnected") && !squash(text).contains("遠端已連線")
            );
        }
        let _ = std::fs::remove_dir_all(workspace);
    }
}

#[test]
fn dashboard_version_moves_from_header_to_keys_footer() {
    let bare = build_info::version_label(build_info::VERSION, build_info::GIT_SHA);
    let version = format!("CatDesk {bare}");
    for language in [UiLanguage::English, UiLanguage::TraditionalChinese] {
        for (width, height) in [(180, 44), (120, 40), (80, 24)] {
            let case = format!("{language:?} {width}x{height}");
            let (mut app, workspace) = browser_test_app("version-footer");
            app.ui_language = language;
            let (_, text) = draw_dashboard_text(&app, width, height);
            // The header row no longer carries the version, and it never
            // appears twice.
            let header = text.lines().nth(1).expect("header row");
            assert!(!header.contains(&bare), "{case}: {header}");
            assert!(text.matches(&bare).count() <= 1, "{case}: {text}");
            let keys_row = row_with(&text, language.text("Quit", "離開"));
            if width >= 120 {
                // Right-aligned inside the Keys box with a 2-cell inset.
                assert!(
                    keys_row.ends_with(&format!("{version}  │")),
                    "{case}: {keys_row}"
                );
            }
            // Never overlapping the shortcut hints.
            assert!(
                squash(keys_row).contains(&squash(language.text("[u] History", "[u] 用量歷史"))),
                "{case}: {keys_row}"
            );
            let _ = std::fs::remove_dir_all(workspace);
        }
    }
}

fn draw_launcher_text(language: UiLanguage, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("create terminal");
    terminal
        .draw(|frame| draw_mode_select(frame, ToolMode::MultiTools, language))
        .expect("draw launcher");
    terminal_buffer_text(&terminal)
}

#[test]
fn launcher_frames_the_terminal_with_a_footer_and_right_aligned_version() {
    let version = format!(
        "CatDesk {}",
        build_info::version_label(build_info::VERSION, build_info::GIT_SHA)
    );
    for (language, title, hints) in [
        (
            UiLanguage::English,
            " Select mode ",
            "[s] Settings   [l] Language: English   [q] Quit",
        ),
        (
            UiLanguage::TraditionalChinese,
            " 選擇模式 ",
            "[s] 設定   [l] 語言：繁體中文   [q] 離開",
        ),
    ] {
        for (width, height) in [(180, 44), (120, 40), (80, 24)] {
            let case = format!("{language:?} {width}x{height}");
            let text = draw_launcher_text(language, width, height);
            let rows: Vec<&str> = text.lines().collect();
            assert_eq!(rows.len(), usize::from(height), "{case}");
            // The frame fills the terminal and the old 3-row header is gone.
            assert!(
                rows[0].starts_with('┌') && rows[0].ends_with('┐'),
                "{case}: {}",
                rows[0]
            );
            assert!(
                squash(rows[0]).contains(&squash(title)),
                "{case}: {}",
                rows[0]
            );
            assert!(rows[usize::from(height) - 1].starts_with('└'), "{case}");
            assert!(
                !text.contains("Turns ChatGPT Web") && !squash(&text).contains("成為程式開發代理")
            );
            assert!(
                rows[1].starts_with('│') && !rows[2].starts_with('└'),
                "{case}"
            );
            for choice in ["[1]", "[2]", "[3]"] {
                assert!(squash(&text).contains(choice), "{case}: {text}");
            }
            // Footer on the last inner row: full shortcuts on the left, the
            // version flush right, both with the 2-cell inset.
            let footer = rows[usize::from(height) - 2];
            assert!(footer.starts_with("│  ["), "{case}: {footer:?}");
            assert!(squash(footer).contains(&squash(hints)), "{case}: {footer}");
            assert!(
                footer.ends_with(&format!("{version}  │")),
                "{case}: {footer:?}"
            );
        }
    }
}

#[test]
fn launcher_footer_degrades_from_full_to_compact_to_keys() {
    let render = |language: UiLanguage, width: u16| {
        let text = draw_launcher_text(language, width, 12);
        let rows: Vec<&str> = text.lines().collect();
        rows[rows.len() - 2].to_string()
    };
    let full = render(UiLanguage::English, 60);
    assert!(
        full.contains("[s] Settings   [l] Language: English   [q] Quit"),
        "{full}"
    );
    assert!(!full.contains("CatDesk v"), "{full}");
    let plain = render(UiLanguage::English, 46);
    assert!(
        plain.contains("[s] Settings   [l] Language   [q] Quit"),
        "{plain}"
    );
    let compact = render(UiLanguage::English, 40);
    assert!(
        compact.contains("[s] Settings [l] Language [q] Quit"),
        "{compact}"
    );
    let keys = render(UiLanguage::English, 20);
    assert!(
        keys.contains("[s] [l] [q]") && !keys.contains("Settings"),
        "{keys}"
    );
    let zh_compact = render(UiLanguage::TraditionalChinese, 34);
    assert!(
        zh_compact
            .replace(' ', "")
            .contains("[s]設定[l]語言[q]離開"),
        "{zh_compact}"
    );
    // Degenerate sizes must not panic.
    for (width, height) in [(1, 1), (2, 2), (3, 3), (10, 3), (30, 1), (80, 2)] {
        for language in [UiLanguage::English, UiLanguage::TraditionalChinese] {
            let _ = draw_launcher_text(language, width, height);
        }
    }
}

#[test]
fn dashboard_keeps_perf_and_host_visible_when_status_rows_overflow() {
    // Priority order when the mandatory rows exceed the status panel: blank
    // separators and the flow row go first, then the Browsers row folds into
    // a compact dot + name on the SYSTEM row, then the USAGE tail is cut.
    // SYSTEM, ACTIVITY, the 504 streak and PERF/HOST are never dropped.
    use crate::state::Mode;

    for language in [UiLanguage::English, UiLanguage::TraditionalChinese] {
        for (width, height) in [(80, 28), (80, 24), (120, 40)] {
            for (expanded, streak) in [(false, false), (true, false), (false, true), (true, true)] {
                let case =
                    format!("{language:?} {width}x{height} expanded={expanded} streak={streak}");
                let (mut app, workspace) = browser_test_app("status-overflow");
                app.ui_language = language;
                app.usage_history_visible = expanded;
                app.mode = Mode::Browser;
                app.devtools_running = true;
                app.detected_browsers = vec![
                    detected_browser("Chrome", true, true, Some("127.0.0.1:9222")),
                    detected_browser("Brave", true, false, None),
                ];
                app.selected_browser = Some(app.detected_browsers[0].clone());
                if streak {
                    for _ in 0..4 {
                        app.apply_server_ui_event(
                            crate::state::ServerUiEvent::RecordToolCallOutcome {
                                tool: "run_command".to_string(),
                                gateway_timeout_reason: Some("deadline_timeout@execution"),
                            },
                        );
                    }
                }
                let (terminal, text) = draw_dashboard_text(&app, width, height);
                let squashed = squash(&text);
                for label in [
                    language.text("SYSTEM", "系統"),
                    language.text("ACTIVITY", "活動"),
                    language.text("PERF", "效能"),
                    language.text("HOST", "主機"),
                ] {
                    assert!(
                        squashed.contains(&squash(label)),
                        "{case}: missing {label}\n{text}"
                    );
                }
                if streak {
                    assert!(squashed.contains("504×4"), "{case}\n{text}");
                }
                // The browser state stays visible, as its own row or folded
                // onto the SYSTEM row, with the running colour.
                let system = row_with(&text, language.text("SYSTEM", "系統"));
                let browsers_row = text
                    .lines()
                    .find(|line| is_browsers_row(line, language.text("Browsers", "瀏覽器")));
                assert!(
                    browsers_row.is_some() || system.contains('●'),
                    "{case}\n{text}"
                );
                assert_eq!(
                    cell_color_at_row(&terminal, &text, system_or_browsers(&text, language), "●"),
                    ratatui::style::Color::Rgb(115, 165, 135),
                    "{case}"
                );
                let _ = std::fs::remove_dir_all(workspace);
            }
        }
    }
}

fn system_or_browsers(text: &str, language: UiLanguage) -> usize {
    let label = language.text("Browsers", "瀏覽器");
    text.lines()
        .position(|line| is_browsers_row(line, label))
        .or_else(|| {
            text.lines()
                .position(|line| squash(line).contains(&squash(language.text("SYSTEM", "系統"))))
        })
        .expect("system or browsers row")
}

fn cell_color_at_row(
    terminal: &Terminal<TestBackend>,
    _text: &str,
    row_index: usize,
    symbol: &str,
) -> ratatui::style::Color {
    let buffer = terminal.backend().buffer();
    let column = (0..buffer.area.width)
        .find(|column| buffer[(*column, row_index as u16)].symbol() == symbol)
        .unwrap_or_else(|| panic!("no {symbol} on row {row_index}"));
    buffer[(column, row_index as u16)].fg
}

#[test]
fn browsers_line_reports_the_exact_hidden_browser_count_at_boundary_widths() {
    use crate::tui::dashboard::status_browsers_line;
    let palette = crate::palette::TUI_PALETTE;
    let (mut app, workspace) = browser_test_app("browsers-hidden");
    app.detected_browsers = vec![
        detected_browser("Chrome", true, true, Some("127.0.0.1:9222")),
        detected_browser("Brave", true, false, None),
        detected_browser("Safari", false, false, None),
        detected_browser("Vivaldi", true, false, None),
    ];
    app.selected_browser = Some(app.detected_browsers[0].clone());
    let text = |width: usize| {
        status_browsers_line(&app, &palette, width, ratatui::style::Style::default())
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
    };
    // (width, names still shown, hidden count shown as " +N" or none)
    let cases: [(usize, &[&str], Option<usize>); 6] = [
        (65, &["Brave", "Safari", "Vivaldi"], None),
        (60, &["Brave", "Safari", "Vivaldi"], None),
        (59, &["Brave", "Safari"], Some(1)),
        (50, &["Brave"], Some(2)),
        (44, &[], Some(3)),
        (38, &[], None),
    ];
    for (width, shown, hidden) in cases {
        let line = text(width);
        assert!(terminal_cell_width(&line) <= width, "{width}: {line}");
        for name in ["Brave", "Safari", "Vivaldi"] {
            assert_eq!(
                line.contains(name),
                shown.contains(&name),
                "{width}: {line}"
            );
        }
        match hidden {
            Some(count) => assert!(line.ends_with(&format!(" +{count}")), "{width}: {line}"),
            None => assert!(!line.contains(" +"), "{width}: {line}"),
        }
    }
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn dashboard_chats_row_shows_the_connected_chat_count() {
    for language in [UiLanguage::English, UiLanguage::TraditionalChinese] {
        let (mut app, workspace) = browser_test_app("chats-count");
        app.ui_language = language;
        for flow in ["session:a", "session:b"] {
            app.record_flow(
                flow,
                &["tools/call:search › status".to_string()],
                crate::state::FlowDirection::Forward,
            );
        }
        assert_eq!(app.connected_chat_count(), 2);
        let (_, text) = draw_dashboard_text(&app, 180, 44);
        let activity = squash(row_with(&text, language.text("ACTIVITY", "活動")));
        assert!(
            activity.contains(&format!("{}2", squash(language.text("CHATS", "聊天")))),
            "{activity}"
        );
        let _ = std::fs::remove_dir_all(workspace);
    }
}
