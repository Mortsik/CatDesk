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
fn redraw_interval_follows_the_mascot_that_was_drawn_not_the_terminal_width() {
    use super::{UI_IDLE_REDRAW_INTERVAL, UI_POLL_INTERVAL, UI_TIMED_REDRAW_INTERVAL};
    let interval = super::dashboard_redraw_interval;
    let frame = Duration::from_millis(50);
    // A detached mascot panel on a narrow terminal still animates.
    assert_eq!(interval(false, true, 4, 50, false, false), frame);
    // Hidden mascot (even on a wide terminal) leaves the idle cadence alone.
    assert_eq!(
        interval(false, false, 4, 50, false, false),
        UI_IDLE_REDRAW_INTERVAL
    );
    // Classic attached mascot at >= 120 columns animates.
    assert_eq!(interval(false, true, 4, 50, false, false), frame);
    // A single-frame mascot has nothing to animate.
    assert_eq!(
        interval(false, true, 1, 50, false, false),
        UI_IDLE_REDRAW_INTERVAL
    );
    // Flow animation outranks everything; overlays and the editor pulse tick
    // at the timed interval without a mascot, and never slower with one.
    assert_eq!(interval(true, true, 4, 50, true, true), UI_POLL_INTERVAL);
    assert_eq!(
        interval(false, false, 4, 50, true, false),
        UI_TIMED_REDRAW_INTERVAL
    );
    assert_eq!(
        interval(false, false, 4, 50, false, true),
        UI_TIMED_REDRAW_INTERVAL
    );
    assert_eq!(
        interval(false, true, 4, 400, false, true),
        UI_TIMED_REDRAW_INTERVAL
    );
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
                None,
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
                None,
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
                None,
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
                None,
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
                None,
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
                    None,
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
                None,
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
                None,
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
                None,
            )
        })
        .expect("draw flow dashboard");

    let text = terminal_buffer_text(&terminal);
    // The sessions graph shows every active session as a lane, and only the
    // latest flow's call and turn telemetry under it.
    assert_eq!(
        text.lines().filter(|line| line.contains('┤')).count(),
        3,
        "one lane per active session: {text}"
    );
    assert!(!text.contains("Your computer"), "{text}");
    let tool_rows = text
        .lines()
        .filter(|line| line.contains("search"))
        .collect::<Vec<_>>();
    assert_eq!(tool_rows.len(), 1, "{text}");
    let telemetry = text
        .lines()
        .find(|line| line.contains("↓REQ 12"))
        .unwrap_or_else(|| panic!("latest telemetry row missing: {text}"));
    assert!(telemetry.contains("↑RES 345"), "{telemetry}");
    for stale in ["run_command", "poll_command"] {
        assert!(
            !text.contains(stale),
            "the graph must not show stale action {stale}: {text}"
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
                None,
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
                None,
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
                    None,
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
                    None,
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
            text.contains("┤ CatDesk ├"),
            "the sessions graph must still fit: {text}"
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
                    None,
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
                    None,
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
                None,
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

// ── Dashboard layout: wiring, editor keys and mouse ─────────────────────

mod dashboard_layout_wiring {
    use super::{
        AppState, HashMap, KeyCode, KeyModifiers, Rect, Terminal, TestBackend, UiLanguage,
        browser_test_app, draw_ui, squash, terminal_buffer_text,
    };
    use crate::state::save_dashboard_layout_at_path;
    use crate::tui::layout::{DashboardLayout, DashboardPreference, Dock, Panel, SplitAxis};
    use crate::tui::layout_editor::{
        DashboardDrag, DashboardEditor, DashboardPresentation, DashboardView, EditorKey,
        LAYOUT_HANDLE_PULSE_MS, draw_layout_editor_handles,
    };
    use crate::tui::logs::LogView;
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use std::time::{Duration, Instant};

    struct Frame {
        text: String,
        view: DashboardView,
        logs: Option<LogView>,
    }

    fn render(
        app: &AppState,
        width: u16,
        height: u16,
        saved: Option<&DashboardPreference>,
        editor: Option<&DashboardEditor>,
    ) -> Frame {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut logs = None;
        let mut view = DashboardView::default();
        terminal
            .draw(|frame| {
                draw_ui(
                    frame,
                    app,
                    0,
                    Duration::ZERO,
                    0,
                    true,
                    &mut logs,
                    None,
                    None,
                    &HashMap::new(),
                    Some(DashboardPresentation {
                        saved,
                        editor,
                        view: &mut view,
                    }),
                );
            })
            .unwrap();
        Frame {
            text: terminal_buffer_text(&terminal),
            view,
            logs,
        }
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    const DOWN: MouseEventKind = MouseEventKind::Down(MouseButton::Left);
    const DRAG: MouseEventKind = MouseEventKind::Drag(MouseButton::Left);
    const UP: MouseEventKind = MouseEventKind::Up(MouseButton::Left);

    fn click(editor: &mut DashboardEditor, view: &DashboardView, column: u16, row: u16) {
        editor.mouse(view, mouse(DOWN, column, row));
        editor.mouse(view, mouse(UP, column, row));
    }

    fn app(tag: &str) -> (AppState, std::path::PathBuf) {
        let (mut app, workspace) = browser_test_app(tag);
        app.ui_language = UiLanguage::English;
        app.log("INFO", "Fixture log line".into());
        (app, workspace)
    }

    fn tiled_default() -> DashboardPreference {
        DashboardPreference::Tiled(DashboardLayout::default())
    }

    fn row_text(text: &str, row: u16) -> &str {
        text.lines().nth(usize::from(row)).unwrap_or_default()
    }

    /// The left part of every row; the animated mascot lives on the right.
    fn without_mascot(text: &str, width: usize) -> String {
        text.lines()
            .map(|line| line.chars().take(width).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn no_saved_layout_renders_the_classic_dashboard() {
        let (app, workspace) = app("layout-classic");
        let plain = {
            let (_, text) = super::draw_dashboard_text(&app, 180, 44);
            text
        };
        let frame = render(&app, 180, 44, None, None);
        // The mascot animates; everything left of it must match the plain draw.
        assert_eq!(
            without_mascot(&frame.text, 130),
            without_mascot(&plain, 130)
        );
        assert!(frame.view.tiled.is_none() && frame.view.classic.is_none());
        // Header, status (with the flow row inside), the keys box, then logs.
        let keys_row = frame
            .text
            .lines()
            .position(|line| line.contains(" Keys "))
            .expect("keys box") as u16;
        let logs = frame.logs.as_ref().expect("log view").area;
        assert_eq!(keys_row + 3, logs.y, "{}", frame.text);
        let status_flow = frame
            .text
            .lines()
            .position(|line| line.contains("awaiting connection"))
            .expect("flow row") as u16;
        assert!((3..keys_row).contains(&status_flow), "{}", frame.text);
        assert!(frame.text.contains("[l] Layout"), "{}", frame.text);
        assert!(frame.text.contains("Binagotchy"), "{}", frame.text);
        assert!(!frame.text.contains("Router"), "{}", frame.text);
        let _ = std::fs::remove_dir_all(workspace);
    }

    /// Overwrite one screen row with the connect-guide text, as the real
    /// screen would hold it when a panel shows that row.
    fn screen_with_row(text: &str, row: u16, content: &str) -> Vec<String> {
        text.lines()
            .enumerate()
            .map(|(index, line)| {
                if index == usize::from(row) {
                    format!("{content:<width$}", width = line.chars().count())
                } else {
                    line.to_string()
                }
            })
            .collect()
    }

    #[test]
    fn status_click_reveals_the_url_only_inside_a_moved_status_panel() {
        use crate::tui::input::{StatusRowAction, classify_status_row, status_click_line};

        let (mut app, workspace) = app("layout-click");
        app.is_returning_user = true;
        app.server_running = true;
        app.ngrok_running = true;
        app.ngrok_url = Some("https://example.ngrok.app".to_string());
        app.remote_connected = true;
        // Status sits below the logs, nowhere near the top of the screen.
        let mut layout = DashboardLayout::default();
        assert!(layout.dock(Panel::Status, Panel::Logs, Dock::Bottom));
        let saved = DashboardPreference::Tiled(layout);
        let frame = render(&app, 150, 50, Some(&saved), None);
        let status = frame.view.status;
        let router = frame.view.panel(Panel::Router).expect("router");
        let logs = frame.view.panel(Panel::Logs).expect("logs");
        assert!(status.y > logs.bottom(), "{}", frame.text);

        let url = "https://example.ngrok.app/mcp";
        let url_row = "     MCP Server URL │ https://example.ngrok.app/mcp  Click to reveal";
        let classify = |row: u16, column: u16| {
            let screen = screen_with_row(&frame.text, row, url_row);
            let line = status_click_line(status, &screen, column, row);
            (line.clone(), classify_status_row(&line, Some(url)))
        };

        // Inside Status: the URL row is recognised.
        let row = status.y + 1;
        let (line, action) = classify(row, status.x + 10);
        assert!(line.contains("MCP Server URL"), "{line}");
        assert_eq!(action, Some(StatusRowAction::RevealMcpUrl));
        // The zh-TW label and the URL itself are recognised as well.
        assert_eq!(
            classify_status_row("     MCP 伺服器 URL │ hidden", Some(url)),
            Some(StatusRowAction::RevealMcpUrl)
        );
        assert_eq!(
            classify_status_row("https://example.ngrok.app/mcp", Some(url)),
            Some(StatusRowAction::RevealMcpUrl)
        );
        // The same text under the Router and Logs panels does nothing.
        for (name, panel) in [("router", router), ("logs", logs)] {
            let row = panel.y + 1;
            let (line, action) = classify(row, panel.x + 10);
            assert!(line.is_empty(), "{name}: {line}");
            assert_eq!(action, None, "{name}");
        }
        // Left and right of the Status rect, and on its border row above.
        for (column, row) in [
            (status.x - 1, status.y + 1),
            (status.right(), status.y + 1),
            (status.x + 10, status.y - 1),
            (status.x + 10, status.bottom()),
        ] {
            let (line, action) = classify(row, column);
            assert!(line.is_empty(), "{column},{row}: {line}");
            assert_eq!(action, None, "{column},{row}");
        }
        // Without an MCP URL the row is not a reveal target.
        assert_eq!(classify_status_row(url_row, None), None);
        assert_eq!(
            classify_status_row("  1. https://chatgpt.com/apps#settings", Some(url)),
            Some(StatusRowAction::OpenConnectorSettings)
        );
        assert_eq!(
            classify_status_row("   Name           │ CatDesk", None),
            Some(StatusRowAction::Copy("CatDesk"))
        );
        assert_eq!(
            classify_status_row("   Authentication │ None", None),
            Some(StatusRowAction::Copy("None"))
        );
        assert_eq!(classify_status_row("", Some(url)), None);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn log_scroll_keys_and_wheel_are_ignored_while_logs_are_hidden() {
        use crate::tui::input::{LogScrollInput, apply_log_scroll};
        use crossterm::event::{KeyCode, MouseEventKind};

        let inputs = [
            LogScrollInput::Up,
            LogScrollInput::Down,
            LogScrollInput::End,
        ];
        for (scroll, follow) in [(0usize, true), (7, false), (3, true), (12, false)] {
            for input in inputs {
                let (mut s, mut f) = (scroll, follow);
                apply_log_scroll(input, None, &mut s, &mut f);
                assert_eq!((s, f), (scroll, follow), "{input:?}");
            }
        }
        // Keys and the wheel map to the same inputs.
        assert_eq!(
            LogScrollInput::from_key(KeyCode::Up),
            Some(LogScrollInput::Up)
        );
        assert_eq!(
            LogScrollInput::from_key(KeyCode::Down),
            Some(LogScrollInput::Down)
        );
        assert_eq!(
            LogScrollInput::from_key(KeyCode::End),
            Some(LogScrollInput::End)
        );
        assert_eq!(LogScrollInput::from_key(KeyCode::Char('q')), None);
        assert_eq!(
            LogScrollInput::from_mouse(MouseEventKind::ScrollUp),
            Some(LogScrollInput::Up)
        );
        assert_eq!(
            LogScrollInput::from_mouse(MouseEventKind::ScrollDown),
            Some(LogScrollInput::Down)
        );
        assert_eq!(LogScrollInput::from_mouse(MouseEventKind::Moved), None);
    }

    #[test]
    fn log_scroll_moves_as_before_while_logs_are_visible() {
        use crate::tui::input::{LogScrollInput, apply_log_scroll};

        let view = LogView {
            max_scroll: 10,
            effective_scroll: 10,
            area: Rect::new(0, 0, 40, 8),
            visible_log_ids: Vec::new(),
        };
        let run = |input, mut scroll: usize, mut follow: bool, view: &LogView| {
            apply_log_scroll(input, Some(view), &mut scroll, &mut follow);
            (scroll, follow)
        };
        // Up while following leaves the tail one line above the shown position.
        assert_eq!(run(LogScrollInput::Up, 10, true, &view), (9, false));
        // Up while paused moves one line, saturating at the top.
        assert_eq!(run(LogScrollInput::Up, 5, false, &view), (4, false));
        assert_eq!(run(LogScrollInput::Up, 0, false, &view), (0, false));
        // Down while following does nothing.
        assert_eq!(run(LogScrollInput::Down, 10, true, &view), (10, true));
        // Down while paused moves one line and re-follows at the end.
        assert_eq!(run(LogScrollInput::Down, 5, false, &view), (6, false));
        assert_eq!(run(LogScrollInput::Down, 9, false, &view), (10, true));
        assert_eq!(run(LogScrollInput::Down, 10, false, &view), (10, true));
        // End jumps to the tail from anywhere.
        assert_eq!(run(LogScrollInput::End, 2, false, &view), (10, true));
        // A scrolled view that does not yet follow uses its own effective offset.
        let shown = LogView {
            effective_scroll: 4,
            ..view.clone()
        };
        assert_eq!(run(LogScrollInput::Up, 10, true, &shown), (3, false));
        assert_eq!(run(LogScrollInput::Up, 0, true, &shown), (3, false));
    }

    #[test]
    fn keys_bar_offers_layout_and_degrades_with_the_width() {
        let (mut app, workspace) = app("layout-keys");
        for language in [UiLanguage::English, UiLanguage::TraditionalChinese] {
            app.ui_language = language;
            for width in [180u16, 120, 100, 80, 70, 60, 50] {
                let text = render(&app, width, 30, None, None).text;
                let keys_row = text
                    .lines()
                    .find(|line| squash(line).contains("[q]"))
                    .unwrap_or_else(|| panic!("{language:?} {width}: no keys row\n{text}"));
                assert!(
                    squash(keys_row).contains("[l]"),
                    "{language:?} {width}: {keys_row}"
                );
            }
            let wide = render(&app, 180, 44, None, None).text;
            let label = language.text("[l] Layout", "[l] 版面");
            assert!(squash(&wide).contains(&squash(label)), "{wide}");
        }
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn saved_tiled_layout_renders_through_the_geometry() {
        let (app, workspace) = app("layout-tiled");
        let saved = tiled_default();
        for (width, height) in [(180u16, 44u16), (120, 40)] {
            let frame = render(&app, width, height, Some(&saved), None);
            let case = format!("{width}x{height}\n{}", frame.text);
            assert!(frame.view.tiled.is_some(), "{case}");
            let status = frame.view.panel(Panel::Status).expect("status panel");
            let router = frame.view.panel(Panel::Router).expect("router panel");
            let logs = frame.view.panel(Panel::Logs).expect("logs panel");
            assert_eq!(frame.logs.as_ref().expect("log view").area, logs, "{case}");
            assert_eq!(status.y, router.y, "{case}");
            assert!(logs.y > status.bottom() - 1, "{case}");
            // Header on top, keys box below the whole body.
            assert_eq!(status.y, 3, "{case}");
            assert_eq!(logs.bottom(), height - 3, "{case}");
            assert!(
                row_text(&frame.text, height - 3).contains(" Keys "),
                "{case}"
            );
            // The router panel owns the flow row; the status text no longer has it.
            let flow_row = frame
                .text
                .lines()
                .enumerate()
                .filter(|(_, line)| line.contains("awaiting connection"))
                .map(|(row, _)| row as u16)
                .collect::<Vec<_>>();
            assert_eq!(flow_row.len(), 1, "{case}");
            assert!((router.y..router.bottom()).contains(&flow_row[0]), "{case}");
            assert!(frame.text.contains("Fixture log line"), "{case}");
            assert!(frame.text.contains(" Sessions "), "{case}");
        }
        assert_eq!(saved, tiled_default());

        // A detached mascot panel next to Status, scaled to its box.
        let mut layout = DashboardLayout::default();
        assert!(layout.add_attached_mascot(Rect::new(0, 3, 180, 38), 40));
        let saved = DashboardPreference::Tiled(layout);
        let frame = render(&app, 180, 44, Some(&saved), None);
        let mascot = frame.view.panel(Panel::Mascot).expect("mascot panel");
        assert!(mascot.width >= 30 && mascot.width <= 41, "{mascot:?}");
        assert!(frame.text.contains("Binagotchy"), "{}", frame.text);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn saved_classic_height_moves_the_logs_and_keeps_the_keys_between() {
        let (app, workspace) = app("layout-classic-height");
        let default = render(&app, 120, 44, None, None);
        let body_height = default.view.body.height;
        let saved = DashboardPreference::classic_from_height(body_height, 14).unwrap();
        let frame = render(&app, 120, 44, Some(&saved), None);
        assert!(frame.view.tiled.is_none());
        assert_eq!(frame.view.classic_height, Some(14));
        let keys_row = frame
            .text
            .lines()
            .position(|line| line.contains(" Keys "))
            .unwrap() as u16;
        assert_eq!(keys_row, 3 + 14, "{}", frame.text);
        let logs = frame.logs.unwrap().area;
        assert!(logs.y < default.logs.unwrap().area.y);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn a_layout_that_does_not_fit_renders_classic_without_losing_the_preference() {
        let (app, workspace) = app("layout-small");
        let saved = tiled_default();
        let frame = render(&app, 50, 24, Some(&saved), None);
        assert!(frame.view.tiled.is_none(), "{}", frame.text);
        assert!(frame.view.available);
        assert!(frame.text.contains(" Status ") && frame.text.contains(" Logs "));
        assert!(frame.text.contains(" Keys "), "{}", frame.text);
        assert!(frame.logs.is_some());
        // The preference itself is untouched, and a bigger terminal uses it again.
        assert_eq!(saved, tiled_default());
        assert!(
            render(&app, 120, 40, Some(&saved), None)
                .view
                .tiled
                .is_some()
        );

        let editor = DashboardEditor::open(Some(&saved), true, Instant::now());
        let frame = render(&app, 45, 22, Some(&saved), Some(&editor));
        assert!(frame.view.tiled.is_none());
        assert!(frame.text.contains("Edit layout"), "{}", frame.text);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn layout_is_ignored_on_the_connect_guide_and_the_editor_pauses() {
        let (mut app, workspace) = app("layout-guide");
        app.is_returning_user = false;
        app.server_running = true;
        app.ngrok_running = true;
        app.ngrok_url = Some("https://example.ngrok.app".to_string());
        app.remote_connected = false;
        let saved = tiled_default();
        let frame = render(&app, 120, 40, Some(&saved), None);
        assert!(frame.text.contains("What to do next?"), "{}", frame.text);
        assert!(!frame.view.available);
        assert!(frame.view.tiled.is_none());
        assert!(!frame.text.contains(" Sessions "), "{}", frame.text);
        assert!(!frame.text.contains("[l] Layout"), "{}", frame.text);
        // Same as without any saved layout.
        let plain = render(&app, 120, 40, None, None);
        assert_eq!(
            frame.logs.as_ref().unwrap().area,
            plain.logs.as_ref().unwrap().area
        );

        // An editor left open while the guide shows is paused, not broken.
        let editor = DashboardEditor::open(Some(&saved), true, Instant::now());
        let paused = render(&app, 120, 40, Some(&saved), Some(&editor));
        assert!(
            paused.text.contains("Layout editing paused"),
            "{}",
            paused.text
        );
        let mut editor = editor;
        assert!(!editor.restore_panel(&paused.view, Panel::Router));
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn editor_key_flow_opens_resets_saves_and_discards() {
        let (app, workspace) = app("layout-keys-flow");
        let config = workspace.join("config.toml");
        let frame = render(&app, 122, 42, None, None);
        let view = &frame.view;
        assert!(view.available);

        // Nothing changed: l just closes, nothing is written.
        let mut editor = DashboardEditor::open(None, false, Instant::now());
        assert!(editor.title_hint_started_at.is_some());
        assert_eq!(editor.key(view, KeyCode::Char('l'), None), EditorKey::Close);
        assert_eq!(app.saved_dashboard_layout(), None);

        // Esc discards the edits.
        editor.draft = Some(tiled_default());
        assert_eq!(editor.key(view, KeyCode::Esc, None), EditorKey::Close);
        assert_eq!(app.saved_dashboard_layout(), None);

        // l hands the draft to the dedicated saver, which writes only that key.
        editor.draft = Some(tiled_default());
        let EditorKey::Save(draft) = editor.key(view, KeyCode::Char('L'), None) else {
            panic!("a changed draft must be saved");
        };
        assert_eq!(draft, Some(tiled_default()));
        save_dashboard_layout_at_path(&config, draft).unwrap();
        assert_eq!(app.saved_dashboard_layout(), Some(tiled_default()));

        // Reopened on the saved layout: unchanged l closes; r resets to the
        // default, and saving the reset removes the preference again.
        let saved = app.saved_dashboard_layout();
        let mut editor = DashboardEditor::open(saved.as_ref(), true, Instant::now());
        assert!(
            editor.title_hint_started_at.is_none(),
            "a saved tiled layout counts as dragged"
        );
        assert_eq!(editor.draft, saved);
        assert_eq!(
            editor.key(view, KeyCode::Char('l'), saved.as_ref()),
            EditorKey::Close
        );
        assert_eq!(
            editor.key(view, KeyCode::Char('r'), saved.as_ref()),
            EditorKey::Handled
        );
        assert_eq!(editor.draft, None);
        let EditorKey::Save(draft) = editor.key(view, KeyCode::Char('l'), saved.as_ref()) else {
            panic!("resetting a saved layout is a change");
        };
        assert_eq!(draft, None);
        save_dashboard_layout_at_path(&config, draft).unwrap();
        assert_eq!(app.saved_dashboard_layout(), None);

        // Other keys are swallowed; q does not quit from inside the editor.
        assert_eq!(
            editor.key(view, KeyCode::Char('q'), None),
            EditorKey::Handled
        );
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn hiding_and_restoring_panels_keeps_one_visible() {
        let (app, workspace) = app("layout-hide");
        let mut editor = DashboardEditor::open(Some(&tiled_default()), true, Instant::now());
        let frame = render(&app, 122, 42, None, Some(&editor));
        let view = &frame.view;
        let close = view.close_area(Panel::Router).expect("router [x]");
        click(&mut editor, view, close.x + 1, close.y);
        assert_eq!(editor.hidden_panels(), vec![Panel::Router]);
        let frame = render(&app, 122, 42, None, Some(&editor));
        assert!(frame.view.panel(Panel::Router).is_none());
        assert!(!frame.text.contains(" Sessions "), "{}", frame.text);
        assert!(
            frame.text.contains("Fixture log line"),
            "hiding logs panel must not matter"
        );
        // Its flow content goes with it: it does not move into Status.
        assert_eq!(
            frame.text.matches("Your computer").count(),
            0,
            "{}",
            frame.text
        );

        // The add-panel menu restores it (1 = first hidden panel).
        assert_eq!(
            editor.key(&frame.view, KeyCode::Char('a'), None),
            EditorKey::Handled
        );
        assert!(editor.add_panel_menu);
        let menu = render(&app, 122, 42, None, Some(&editor));
        assert!(
            menu.text.contains("Add panel") && menu.text.contains("[1] Sessions"),
            "{}",
            menu.text
        );
        assert_eq!(
            editor.key(&menu.view, KeyCode::Char('1'), None),
            EditorKey::Handled
        );
        assert!(!editor.add_panel_menu);
        let restored = render(&app, 122, 42, None, Some(&editor));
        assert!(restored.view.panel(Panel::Router).is_some());
        assert_eq!(
            restored.text.matches("Your computer").count(),
            1,
            "{}",
            restored.text
        );

        // The temporary classic fallback of an undersized terminal still
        // embeds the flow row in Status, exactly once.
        let fallback = render(&app, 50, 40, Some(&tiled_default()), None);
        assert!(fallback.view.tiled.is_none());
        assert_eq!(
            fallback.text.matches("Your computer").count(),
            1,
            "{}",
            fallback.text
        );

        // Hiding and restoring Logs keeps the log view and its content.
        let mut logs_editor = DashboardEditor::open(Some(&tiled_default()), true, Instant::now());
        let frame = render(&app, 122, 42, None, Some(&logs_editor));
        let close = frame.view.close_area(Panel::Logs).expect("logs [x]");
        click(&mut logs_editor, &frame.view, close.x + 1, close.y);
        let frame = render(&app, 122, 42, None, Some(&logs_editor));
        assert!(frame.logs.is_none() && !frame.text.contains("Fixture log line"));
        assert!(logs_editor.restore_panel(&frame.view, Panel::Logs));
        let frame = render(&app, 122, 42, None, Some(&logs_editor));
        let logs = frame.view.panel(Panel::Logs).expect("logs panel");
        let view = frame.logs.as_ref().expect("log view");
        assert_eq!(view.area, logs);
        assert!(view.log_id_at(logs.x + 1, logs.y + 1).is_some());
        assert!(frame.text.contains("Fixture log line"));

        // Hide down to one panel: the last one has no [x]. (The restored
        // Router sits under a full-width Status, so Binagotchy detaches to
        // its own panel when Status goes; it has to be hidden too.)
        loop {
            let frame = render(&app, 122, 42, None, Some(&editor));
            let Some(panel) = [Panel::Status, Panel::Router, Panel::Mascot]
                .into_iter()
                .find(|&panel| frame.view.close_area(panel).is_some())
            else {
                break;
            };
            let close = frame.view.close_area(panel).unwrap();
            click(&mut editor, &frame.view, close.x + 1, close.y);
        }
        let frame = render(&app, 122, 42, None, Some(&editor));
        for panel in [Panel::Status, Panel::Router, Panel::Logs, Panel::Mascot] {
            assert!(
                frame.view.close_area(panel).is_none(),
                "{panel:?} {:?}\n{}",
                editor.draft,
                frame.text
            );
        }
        assert!(frame.view.panel(Panel::Logs).is_some());
        assert!(frame.text.contains("Fixture log line"), "{}", frame.text);
        assert_eq!(
            editor.hidden_panels(),
            vec![Panel::Status, Panel::Router, Panel::Mascot]
        );

        // The mascot attached to a classic status can be hidden and restored.
        let mut classic = DashboardEditor::open(None, true, Instant::now());
        let frame = render(&app, 122, 42, None, Some(&classic));
        let close = frame.view.close_area(Panel::Mascot).expect("mascot [x]");
        click(&mut classic, &frame.view, close.x + 1, close.y);
        assert_eq!(classic.hidden_panels(), vec![Panel::Mascot]);
        let frame = render(&app, 122, 42, None, Some(&classic));
        assert!(!frame.text.contains("Binagotchy"), "{}", frame.text);
        assert!(classic.restore_panel(&frame.view, Panel::Mascot));
        assert!(
            render(&app, 122, 42, None, Some(&classic))
                .text
                .contains("Binagotchy")
        );
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn divider_drag_resizes_live_and_a_resize_event_cancels_it() {
        let (app, workspace) = app("layout-divider");
        let mut editor = DashboardEditor::open(Some(&tiled_default()), true, Instant::now());
        let frame = render(&app, 122, 42, None, Some(&editor));
        let before = frame.view.panel(Panel::Status).unwrap();
        let divider = frame
            .view
            .tiled
            .as_ref()
            .unwrap()
            .1
            .dividers
            .iter()
            .find(|divider| divider.axis == SplitAxis::Horizontal)
            .unwrap()
            .area;
        let delta = 7;
        editor.mouse(&frame.view, mouse(DOWN, divider.x, divider.y + 1));
        assert!(matches!(editor.drag, Some(DashboardDrag::Resize { .. })));
        editor.mouse(&frame.view, mouse(DRAG, divider.x + delta, divider.y + 1));
        // Live: the very next frame already shows the new width.
        let moved = render(&app, 122, 42, None, Some(&editor));
        assert_eq!(
            moved.view.panel(Panel::Status).unwrap().width,
            before.width + delta
        );
        assert!(editor.draft.is_some());

        // A terminal resize cancels the drag and drops the half-made change.
        editor.cancel_drag();
        assert!(editor.drag.is_none());
        assert_eq!(editor.draft, Some(tiled_default()));

        editor.mouse(&frame.view, mouse(DOWN, divider.x, divider.y + 1));
        editor.mouse(&frame.view, mouse(UP, divider.x + delta, divider.y + 1));
        assert!(editor.drag.is_none());
        let released = render(&app, 122, 42, None, Some(&editor));
        assert_eq!(
            released.view.panel(Panel::Status).unwrap().width,
            before.width + delta
        );
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn title_drag_docks_swaps_and_ends_the_title_hint() {
        let (app, workspace) = app("layout-dock");
        let mut editor = DashboardEditor::open(None, false, Instant::now());
        // Classic start: dragging a title seeds the tiled layout from it.
        let frame = render(&app, 122, 42, None, Some(&editor));
        assert!(frame.view.can_dock(), "{}", frame.text);
        let geometry = frame.view.editable_geometry().unwrap();
        let logs = geometry.panel(Panel::Logs).unwrap();
        let status = geometry.panel(Panel::Status).unwrap();
        let title = (logs.x + 3, logs.y);
        let target = (status.right() - 1, status.y + status.height / 2);
        assert!(!editor.mouse(&frame.view, mouse(DOWN, title.0, title.1)));
        assert!(
            editor.title_hint_started_at.is_some(),
            "a click alone is not a title drag"
        );
        assert!(matches!(
            editor.drag,
            Some(DashboardDrag::Move(Panel::Logs))
        ));
        assert!(editor.mouse(&frame.view, mouse(DRAG, target.0, target.1)));
        assert!(editor.title_hint_started_at.is_none());
        assert!(editor.draft.is_none(), "docking commits only on release");
        editor.mouse(&frame.view, mouse(UP, target.0, target.1));
        assert!(matches!(editor.draft, Some(DashboardPreference::Tiled(_))));
        let docked = render(&app, 122, 42, None, Some(&editor));
        let status = docked.view.panel(Panel::Status).unwrap();
        let logs = docked.view.panel(Panel::Logs).unwrap();
        assert_eq!(status.y, logs.y, "{}", docked.text);
        assert!(status.right() < logs.x);

        // Dropping on the centre of another panel swaps the two.
        let mut editor = DashboardEditor::open(Some(&tiled_default()), true, Instant::now());
        let frame = render(&app, 122, 42, None, Some(&editor));
        let status = frame.view.panel(Panel::Status).unwrap();
        let logs = frame.view.panel(Panel::Logs).unwrap();
        editor.mouse(&frame.view, mouse(DOWN, logs.x + 3, logs.y));
        editor.mouse(
            &frame.view,
            mouse(
                UP,
                status.x + status.width / 2,
                status.y + status.height / 2,
            ),
        );
        let swapped = render(&app, 122, 42, None, Some(&editor));
        assert_eq!(swapped.view.panel(Panel::Logs).unwrap().y, status.y);
        assert!(swapped.view.panel(Panel::Status).unwrap().y > status.y);
        let mut expected = DashboardLayout::default();
        assert!(expected.dock(Panel::Logs, Panel::Status, Dock::Center));
        assert_eq!(editor.draft, Some(DashboardPreference::Tiled(expected)));
        let _ = std::fs::remove_dir_all(workspace);
    }

    /// The router panel's rows (borders included) as text, cell-aligned.
    fn router_rows(frame: &Frame, router: Rect) -> Vec<String> {
        (router.y..router.bottom())
            .map(|row| {
                row_text(&frame.text, row)
                    .chars()
                    .skip(usize::from(router.x))
                    .take(usize::from(router.width))
                    .collect()
            })
            .collect()
    }

    /// A tiled layout whose router is as close to this width as the ratio
    /// scale and the layout minimum allow.
    fn tiled_with_router_width(body: Rect, width: u16) -> DashboardPreference {
        let mut layout = DashboardLayout::default();
        let divider = layout
            .geometry(body)
            .unwrap()
            .dividers
            .iter()
            .find(|divider| divider.axis == SplitAxis::Horizontal)
            .unwrap()
            .clone();
        layout.resize(&divider, body.right() - width - 1, divider.area.y);
        DashboardPreference::Tiled(layout)
    }

    /// Adds `count` active sessions; the first works in project "repo-a".
    fn add_sessions(app: &mut AppState, count: usize) {
        use crate::session_context::SessionRef;
        use crate::state::FlowDirection;
        for index in 0..count {
            let flow_id = format!(
                "session:{:016x}",
                0x9e37_79b9_u64.wrapping_mul(index as u64 + 1)
            );
            app.record_flow(
                &flow_id,
                &["tools/call:read".to_string()],
                FlowDirection::Forward,
            );
            if index == 0 {
                app.session_contexts.set_active_project(
                    SessionRef {
                        namespace: Some(flow_id.as_str()),
                        flow_id: Some(flow_id.as_str()),
                    },
                    std::path::PathBuf::from("/work/repo-a"),
                );
            }
        }
    }

    fn lane_row_count(text: &str) -> usize {
        text.lines().filter(|line| line.contains('┤')).count()
    }

    #[test]
    fn classic_default_embeds_the_sessions_graph_when_the_status_panel_has_room() {
        for (width, height) in [(180u16, 44u16), (120, 40), (80, 24)] {
            for sessions in [0usize, 1, 3] {
                let (mut app, workspace) = app("classic-graph");
                add_sessions(&mut app, sessions);
                let frame = render(&app, width, height, None, None);
                let case = format!("{width}x{height} sessions={sessions}\n{}", frame.text);
                // The status tail is never given up for the graph.
                assert!(frame.text.contains("PERF"), "{case}");
                assert!(frame.text.contains("HOST"), "{case}");
                if height >= 40 {
                    // Room: the graph, with a lane per session under the status rows.
                    assert_eq!(lane_row_count(&frame.text), sessions, "{case}");
                    assert!(
                        frame.text.contains("MCP") && frame.text.contains("NGROK"),
                        "{case}"
                    );
                    if sessions > 0 {
                        assert!(frame.text.contains("┤ CatDesk ├"), "{case}");
                        assert!(frame.text.contains("repo-a"), "{case}");
                        assert!(frame.text.contains("read"), "{case}");
                    } else {
                        assert!(frame.text.contains("Your computer"), "{case}");
                        assert!(frame.text.contains("awaiting connection"), "{case}");
                    }
                    // Nothing leaks out of the status panel: the graph sits above the keys box.
                    let graph_row = frame
                        .text
                        .lines()
                        .position(|line| line.contains("NGROK") && !line.contains("MCP ×"))
                        .expect("graph header row") as u16;
                    let keys_row = frame
                        .text
                        .lines()
                        .position(|line| line.contains(" Keys "))
                        .expect("keys box") as u16;
                    assert!(graph_row < keys_row, "{case}");
                } else {
                    // A short terminal keeps the old behaviour: no graph.
                    assert_eq!(lane_row_count(&frame.text), 0, "{case}");
                }
                let _ = std::fs::remove_dir_all(workspace);
            }
        }
    }

    /// The one-line flow row: both endpoints on the lane's own line.
    fn flow_row_of(text: &str) -> bool {
        text.lines()
            .any(|line| line.contains("Your computer") && line.contains("ChatGPT Web"))
    }

    #[test]
    fn classic_graph_is_the_first_thing_to_shrink_then_the_flow_row_stays() {
        // Walk the status panel from tall to short: PERF/HOST never go, the
        // graph disappears before the single flow row, and the row before nothing.
        let (app, workspace) = app("classic-shrink");
        let mut seen_graph = false;
        let mut seen_flow_row = false;
        let mut seen_neither = false;
        let body_height = render(&app, 120, 44, None, None).view.body.height;
        for status_height in (11..=30u16).rev() {
            let Some(saved) = DashboardPreference::classic_from_height(body_height, status_height)
            else {
                continue;
            };
            let frame = render(&app, 120, 44, Some(&saved), None);
            let case = format!("status={status_height}\n{}", frame.text);
            assert!(
                frame.text.contains("PERF") && frame.text.contains("HOST"),
                "{case}"
            );
            // The graph has its own telemetry row; the flow row carries the
            // call on the lane's line.
            let graph = frame.text.contains("↓REQ -- ↑RES");
            let flow_row = flow_row_of(&frame.text) && !graph;
            // A layout without the graph keeps the one-line row, and the
            // states are ordered: graph, then row, then nothing.
            if graph {
                assert!(!seen_flow_row && !seen_neither, "{case}");
                seen_graph = true;
            } else if flow_row {
                assert!(!seen_neither, "{case}");
                seen_flow_row = true;
            } else {
                seen_neither = true;
            }
        }
        assert!(seen_graph && seen_flow_row && seen_neither);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn tiled_sessions_panel_draws_the_graph_and_falls_back_below_its_minimum() {
        let body = Rect::new(0, 3, 122, 36);
        let (mut app, workspace) = app("tiled-sessions");
        add_sessions(&mut app, 3);
        for requested in [29u16, 40, 80] {
            let saved = tiled_with_router_width(body, requested);
            let frame = render(&app, 122, 42, Some(&saved), None);
            let router = frame.view.panel(Panel::Router).expect("router panel");
            let case = format!("router={}\n{}", router.width, frame.text);
            assert!(frame.text.contains(" Sessions "), "{case}");
            assert!(!frame.text.contains(" Router "), "{case}");
            let rows = router_rows(&frame, router);
            // Whatever is drawn stays inside the panel.
            assert!(
                rows.iter()
                    .all(|row| row.chars().count() == usize::from(router.width)),
                "{case}"
            );
            let inner = rows.join("\n");
            if router.width < 40 {
                // Below the graph's routed minimum: the wrapped compact path
                // (Computer/Web/PC lane, then the call), no routed box.
                assert!(!inner.contains("CatDesk"), "{case}");
                assert!(squash(&inner).contains("read"), "{case}");
                assert!(inner.contains("Web"), "{case}");
            } else {
                // The panel may be too short for every lane; the rest fold into "+N".
                let lanes = lane_row_count(&inner);
                assert!(lanes >= 1, "{case}");
                assert!(
                    lanes == 3 || inner.contains(&format!("+{}", 3 - lanes)),
                    "{case}"
                );
                assert!(
                    inner.contains("CatDesk") && inner.contains("read"),
                    "{case}"
                );
                if router.width >= 80 {
                    assert!(
                        inner.contains("repo-a") && inner.contains("Project"),
                        "{case}"
                    );
                }
            }
        }
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn sessions_panel_is_localised_and_keeps_the_router_config_name() {
        let body = Rect::new(0, 3, 122, 36);
        let (mut app, workspace) = app("tiled-sessions-zh");
        app.ui_language = UiLanguage::TraditionalChinese;
        add_sessions(&mut app, 2);
        let saved = tiled_with_router_width(body, 80);
        let frame = render(&app, 122, 42, Some(&saved), None);
        let router = frame.view.panel(Panel::Router).expect("router panel");
        let squashed = squash(&frame.text);
        assert!(squashed.contains("工作階段"), "{}", frame.text);
        assert!(!frame.text.contains("Router"), "{}", frame.text);
        let panel = squash(&router_rows(&frame, router).join("\n"));
        assert!(
            panel.contains("專案") && panel.contains("CatDesk"),
            "{}",
            frame.text
        );
        // The saved layout still names the panel "router".
        let DashboardPreference::Tiled(layout) = &saved else {
            unreachable!()
        };
        assert!(
            serde_json::to_string(layout).unwrap().contains("router"),
            "saved layouts must keep the panel's config name"
        );
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn a_glowing_lane_keeps_the_dashboard_redrawing_at_the_animation_cadence() {
        use crate::state::FlowDirection;
        use crate::tui::flow::has_flow_animation;
        let (mut app, workspace) = app("glow-redraw");
        let interval = crate::dashboard_redraw_interval;
        // Idle: nothing glows, the dashboard ticks slowly.
        assert!(!has_flow_animation(&app));
        assert_eq!(
            interval(has_flow_animation(&app), false, 1, 50, false, false),
            crate::UI_IDLE_REDRAW_INTERVAL
        );
        // A request lights the lane: redraw at the animation cadence.
        add_sessions(&mut app, 2);
        assert!(has_flow_animation(&app));
        assert_eq!(
            interval(has_flow_animation(&app), false, 1, 50, false, false),
            crate::UI_POLL_INTERVAL
        );
        // The graph draws while the queue holds the sweep (its glow follows the
        // same flow animation the redraw cadence above is tied to).
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let view = crate::tui::sessions_graph::SessionsGraphView::pull(&app, now);
        let lines = crate::tui::sessions_graph::sessions_graph_lines(&view, 100, 12, now);
        assert!(!lines.is_empty());
        // A closing lane keeps animating until it is gone.
        let (mut closing, closing_workspace) = self::app("glow-closing");
        closing.record_flow(
            "session:a",
            &["tools/call:read".to_string()],
            FlowDirection::Forward,
        );
        closing.flows[0].anim_queue.clear();
        assert!(!has_flow_animation(&closing));
        closing.begin_flow_close("session:a");
        assert!(has_flow_animation(&closing));
        let _ = std::fs::remove_dir_all(workspace);
        let _ = std::fs::remove_dir_all(closing_workspace);
    }

    #[test]
    fn router_flow_fits_every_width_the_layout_allows() {
        use crate::state::FlowDirection;
        let body = Rect::new(0, 3, 122, 36);
        for language in [UiLanguage::English, UiLanguage::TraditionalChinese] {
            for active in [false, true] {
                let (mut app, workspace) = app("layout-router-width");
                app.ui_language = language;
                if active {
                    app.record_flow(
                        "session:a",
                        &["tools/call:read".to_string()],
                        FlowDirection::Forward,
                    );
                }
                let mut seen_min = false;
                for requested in [29u16, 30, 33, 36, 40, 45, 50, 60, 70] {
                    let saved = tiled_with_router_width(body, requested);
                    let frame = render(&app, 122, 42, Some(&saved), None);
                    let router = frame.view.panel(Panel::Router).expect("router panel");
                    assert!(router.width >= 29, "{requested}: {router:?}");
                    seen_min |= router.width == 29;
                    let case = format!(
                        "{language:?} active={active} router={}\n{}",
                        router.width, frame.text
                    );
                    let rows = router_rows(&frame, router);
                    if rows.iter().any(|row| row.contains("CatDesk")) {
                        // Wide enough for the routed sessions graph: its
                        // header, box and the call are inside the panel.
                        assert!(active, "{case}");
                        let flat = squash(&rows.join("\n"));
                        assert!(flat.contains("NGROK") || flat.contains("N"), "{case}");
                        assert!(flat.contains("read"), "{case}");
                        assert!(
                            rows.iter()
                                .all(|row| row.chars().count() == usize::from(router.width)),
                            "{case}"
                        );
                        continue;
                    }
                    // The lane row ends in the (possibly shortened) right
                    // endpoint, fully visible inside the panel.
                    let lane_row = rows
                        .iter()
                        .find(|row| row.contains('─') && !row.starts_with('┌'))
                        .unwrap_or_else(|| panic!("no lane row: {case}"));
                    let inner = lane_row
                        .trim_start_matches('│')
                        .trim_end_matches('│')
                        .trim_end();
                    assert!(inner.ends_with("Web"), "{case}");
                    // The left endpoint is there too, in some form.
                    let left_label = ["Your computer", "Computer", "PC", "你的電腦", "電腦"];
                    assert!(
                        left_label
                            .iter()
                            .any(|label| squash(inner).contains(&squash(label))),
                        "{case}"
                    );
                    // The call (or its idle placeholder) is on the router too.
                    let detail = if active {
                        "read"
                    } else {
                        language.text("awaiting connection", "等待連線")
                    };
                    assert!(squash(&rows.join("\n")).contains(&squash(detail)), "{case}");
                }
                assert!(seen_min, "the 29-column minimum was never exercised");
                let _ = std::fs::remove_dir_all(workspace);
            }
        }
    }

    #[test]
    fn narrow_router_shows_the_whole_call_and_turn_usage() {
        use crate::state::FlowDirection;
        use crate::tui::flow::flow_turn_usage_spans;
        use crate::usage_pricing::CostEstimate;
        let body = Rect::new(0, 3, 122, 36);
        let tool = "search_workspace_files_for_symbols";
        for language in [UiLanguage::English, UiLanguage::TraditionalChinese] {
            let (mut app, workspace) = app("layout-router-call");
            app.ui_language = language;
            app.record_flow(
                "session:a",
                &[format!("tools/call:{tool}")],
                FlowDirection::Forward,
            );
            app.record_flow_turn_usage(
                "session:a",
                1_234,
                56_789,
                CostEstimate::for_tool_call("model:gpt-6.2-astra", 1_234, 56_789),
            );
            let usage =
                flow_turn_usage_spans(&app.flows[0], language, &crate::palette::TUI_PALETTE)
                    .iter()
                    .map(|span| span.content.to_string())
                    .collect::<String>();
            assert!(usage.contains("1.2K") && usage.contains("56.8K"), "{usage}");
            for requested in [29u16, 33, 40] {
                let saved = tiled_with_router_width(body, requested);
                let frame = render(&app, 122, 42, Some(&saved), None);
                let router = frame.view.panel(Panel::Router).expect("router panel");
                let case = format!("{language:?} router={}\n{}", router.width, frame.text);
                // Inside the borders, spaces dropped: wrapping may move the
                // break but never loses a character.
                let inner = router_rows(&frame, router)
                    .iter()
                    .map(|row| {
                        let cells: Vec<char> = row.chars().collect();
                        cells[1..cells.len() - 1].iter().collect::<String>()
                    })
                    .collect::<Vec<_>>();
                let flat = squash(&inner.join("\n")).replace('\n', "");
                assert!(flat.contains(tool), "{case}");
                for word in usage.split_whitespace() {
                    assert!(flat.contains(&squash(word)), "{word}: {case}");
                }
            }
            let _ = std::fs::remove_dir_all(workspace);
        }
    }

    #[test]
    fn router_shows_a_long_call_name_in_full_and_shortens_only_when_short() {
        use crate::state::FlowDirection;
        // Over 3 x 36 cells: too long to wrap into the shortest router.
        let tool = "search_workspace_files_for_symbols_in_all_modules_of_the_repository_".repeat(2);
        let tool = tool.as_str();
        assert!(tool.len() > 108);
        let (mut app, workspace) = app("layout-router-long-call");
        app.record_flow(
            "session:a",
            &[format!("tools/call:{tool}")],
            FlowDirection::Forward,
        );
        let body = Rect::new(0, 3, 122, 36);
        let flat = |frame: &Frame| {
            let router = frame.view.panel(Panel::Router).expect("router panel");
            let inner = router_rows(frame, router)
                .iter()
                .map(|row| {
                    let cells: Vec<char> = row.chars().collect();
                    cells[1..cells.len() - 1].iter().collect::<String>()
                })
                .collect::<Vec<_>>();
            squash(&inner.join("\n")).replace('\n', "")
        };
        for requested in [29u16, 33, 40] {
            // Tall router: the whole name, wrapped, with nothing cut.
            let saved = tiled_with_router_width(body, requested);
            let frame = render(&app, 122, 42, Some(&saved), None);
            if flat(&frame).contains("CatDesk") {
                // Wide enough for the routed graph: its tool line is trimmed
                // to the graph's columns with an ellipsis, never mid-glyph.
                let graph = flat(&frame);
                assert!(!graph.contains(tool), "{requested}\n{}", frame.text);
                assert!(graph.contains("search_workspace_files"), "{requested}");
                assert!(graph.contains("..."), "{requested}");
                continue;
            }
            assert!(flat(&frame).contains(tool), "{requested}\n{}", frame.text);

            // Shortest router (4 content rows): lane plus a shortened call.
            let DashboardPreference::Tiled(mut layout) = saved else {
                unreachable!()
            };
            let divider = layout
                .geometry(body)
                .unwrap()
                .dividers
                .iter()
                .find(|divider| divider.axis == SplitAxis::Vertical)
                .unwrap()
                .clone();
            layout.resize(&divider, 0, body.y);
            let saved = DashboardPreference::Tiled(layout);
            let frame = render(&app, 122, 42, Some(&saved), None);
            let router = frame.view.panel(Panel::Router).unwrap();
            assert_eq!(router.height, 6, "{}", frame.text);
            let short = flat(&frame);
            assert!(!short.contains(tool), "{short}");
            assert!(short.contains("..."), "{short}");
            assert!(short.contains("Web"), "{short}");
        }
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn mascot_is_restorable_on_its_own_when_status_is_hidden() {
        for (hide_at, restore_at) in [(100u16, 100u16), (100, 122)] {
            let (app, workspace) = app("layout-mascot-alone");
            let mut editor = DashboardEditor::open(None, true, Instant::now());
            let frame = render(&app, hide_at, 42, None, Some(&editor));
            assert!(!frame.text.contains("Binagotchy"), "no room beside Status");
            let close = frame.view.close_area(Panel::Status).expect("status [x]");
            click(&mut editor, &frame.view, close.x + 1, close.y);
            // No Status left to attach to: the mascot is hidden, not "shown".
            assert_eq!(
                editor.hidden_panels(),
                vec![Panel::Status, Panel::Mascot],
                "{hide_at}"
            );
            let frame = render(&app, restore_at, 42, None, Some(&editor));
            assert!(frame.view.panel(Panel::Status).is_none());
            assert_eq!(
                editor.key(&frame.view, KeyCode::Char('a'), None),
                EditorKey::Handled
            );
            // Menu order follows hidden_panels(): 1 = Status, 2 = Mascot.
            assert_eq!(
                editor.key(&frame.view, KeyCode::Char('2'), None),
                EditorKey::Handled
            );
            assert!(!editor.add_panel_menu);
            assert_eq!(editor.hidden_panels(), vec![Panel::Status]);
            let restored = render(&app, restore_at, 42, None, Some(&editor));
            let mascot = restored.view.panel(Panel::Mascot).expect("own mascot pane");
            assert!(restored.text.contains("Binagotchy"), "{}", restored.text);
            assert!(restored.view.panel(Panel::Status).is_none());
            assert!(mascot.width >= 30);
            let _ = std::fs::remove_dir_all(workspace);
        }
    }

    #[test]
    fn frame_reports_whether_a_mascot_was_actually_drawn() {
        let (app, workspace) = app("layout-mascot-rendered");
        // Classic: attached from 120 columns, absent below.
        assert!(render(&app, 120, 40, None, None).view.mascot_rendered);
        assert!(!render(&app, 100, 40, None, None).view.mascot_rendered);
        // A detached mascot panel shows below 120 columns.
        let mut layout = DashboardLayout::default();
        assert!(layout.add_attached_mascot(Rect::new(0, 3, 100, 31), 36));
        let saved = DashboardPreference::Tiled(layout);
        let frame = render(&app, 100, 40, Some(&saved), None);
        assert!(frame.view.panel(Panel::Mascot).is_some(), "{}", frame.text);
        assert!(frame.view.mascot_rendered);
        // Hidden above 120 columns: nothing is drawn.
        let hidden = DashboardPreference::with_attached_mascot_hidden(None, true).unwrap();
        let frame = render(&app, 140, 40, Some(&hidden), None);
        assert!(!frame.text.contains("Binagotchy"));
        assert!(!frame.view.mascot_rendered);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn classic_mascot_is_only_restored_where_it_can_be_shown() {
        let (app, workspace) = app("layout-mascot-restore");
        let mut editor = DashboardEditor::open(None, true, Instant::now());
        let frame = render(&app, 122, 42, None, Some(&editor));
        let close = frame.view.close_area(Panel::Mascot).expect("mascot [x]");
        click(&mut editor, &frame.view, close.x + 1, close.y);
        assert_eq!(editor.hidden_panels(), vec![Panel::Mascot]);
        let hidden_draft = editor.draft.clone();

        // At 100 columns the attached mascot cannot be shown: restoring is
        // refused, the draft is untouched and the menu stays open.
        let narrow = render(&app, 100, 42, None, Some(&editor));
        assert!(!narrow.text.contains("Binagotchy"));
        assert_eq!(
            editor.key(&narrow.view, KeyCode::Char('a'), None),
            EditorKey::Handled
        );
        assert_eq!(
            editor.key(&narrow.view, KeyCode::Char('1'), None),
            EditorKey::CannotRestore
        );
        assert!(editor.add_panel_menu);
        assert_eq!(editor.draft, hidden_draft);

        // After enlarging the terminal the same menu entry works.
        let wide = render(&app, 122, 42, None, Some(&editor));
        assert_eq!(
            editor.key(&wide.view, KeyCode::Char('1'), None),
            EditorKey::Handled
        );
        assert!(!editor.add_panel_menu);
        assert!(editor.hidden_panels().is_empty());
        assert!(
            render(&app, 122, 42, None, Some(&editor))
                .text
                .contains("Binagotchy")
        );
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn classic_divider_and_mascot_drags_resize_without_tiling() {
        let (app, workspace) = app("layout-classic-drag");
        let mut editor = DashboardEditor::open(None, true, Instant::now());
        let frame = render(&app, 122, 42, None, Some(&editor));
        let classic = frame.view.classic.as_ref().expect("classic handles");
        let status_bottom = classic.divider.y;
        editor.mouse(
            &frame.view,
            mouse(DOWN, classic.divider.x + 5, status_bottom),
        );
        editor.mouse(
            &frame.view,
            mouse(UP, classic.divider.x + 5, status_bottom - 3),
        );
        assert!(matches!(
            editor.draft,
            Some(DashboardPreference::Classic { .. })
        ));
        let resized = render(&app, 122, 42, None, Some(&editor));
        assert!(resized.view.tiled.is_none());
        assert_eq!(
            resized.logs.as_ref().unwrap().area.y + 3,
            frame.logs.as_ref().unwrap().area.y
        );

        let divider = frame
            .view
            .attached_divider
            .as_ref()
            .expect("mascot divider");
        let width = divider.mascot_width;
        let (x, y) = (divider.area.x + 1, divider.area.y + 2);
        let mut editor = DashboardEditor::open(None, true, Instant::now());
        editor.mouse(&frame.view, mouse(DOWN, x, y));
        editor.mouse(&frame.view, mouse(UP, x - 6, y));
        let wider = render(&app, 122, 42, None, Some(&editor));
        assert_eq!(
            wider.view.attached_divider.as_ref().unwrap().mascot_width,
            width + 6
        );
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn title_brackets_pulse_until_the_first_title_drag() {
        let (app, workspace) = app("layout-pulse");
        let now = Instant::now();
        let next = now + Duration::from_millis(LAYOUT_HANDLE_PULSE_MS as u64);
        let mut editor = DashboardEditor::open(Some(&tiled_default()), false, now);
        editor.draft = Some(tiled_default());
        assert!(editor.title_hint_is_bright(now));
        assert!(!editor.title_hint_is_bright(next));
        assert!(
            editor
                .title_hint_is_bright(next + Duration::from_millis(LAYOUT_HANDLE_PULSE_MS as u64))
        );

        let frame = render(&app, 100, 30, None, Some(&editor));
        let logs = frame.view.panel(Panel::Logs).unwrap();
        let sample = |editor: &DashboardEditor, when: Instant| {
            let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
            terminal
                .draw(|f| {
                    draw_layout_editor_handles(f, &frame.view, editor, UiLanguage::English, when);
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            (
                terminal_buffer_text(&terminal),
                buffer[(logs.x + 1, logs.y)].style(),
                buffer[(logs.x + 3, logs.y)].style(),
            )
        };
        let (bright, bright_border, bright_text) = sample(&editor, now);
        let (dim, dim_border, dim_text) = sample(&editor, next);
        for title in ["[ Status ]", "[ Sessions ]", "[ Logs ]"] {
            assert!(bright.contains(title) && dim.contains(title), "{bright}");
        }
        assert_ne!(bright_border, dim_border, "only the brackets pulse");
        assert_eq!(bright_text, dim_text, "the title text never pulses");

        // Dragging a title ends the pulse for good.
        editor.mouse(&frame.view, mouse(DOWN, logs.x + 3, logs.y));
        assert!(editor.mouse(&frame.view, mouse(DRAG, logs.x + 4, logs.y)));
        editor.mouse(&frame.view, mouse(UP, logs.x + 4, logs.y));
        assert!(editor.title_hint_started_at.is_none());
        assert_eq!(sample(&editor, now).1, dim_border);
        assert_eq!(sample(&editor, next).1, dim_border);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn editor_chrome_has_traditional_chinese_labels() {
        let (mut app, workspace) = app("layout-zh");
        app.ui_language = UiLanguage::TraditionalChinese;
        let mut editor = DashboardEditor::open(Some(&tiled_default()), true, Instant::now());
        let text = squash(&render(&app, 140, 42, None, Some(&editor)).text);
        for expected in [
            "編輯版面",
            "[l]儲存",
            "[Esc]取消",
            "[r]還原",
            "[狀態]",
            "[紀錄]",
            "[工作階段]",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        assert!(!text.contains("EditlayoutKeys"));

        let frame = render(&app, 140, 42, None, Some(&editor));
        let close = frame.view.close_area(Panel::Router).unwrap();
        click(&mut editor, &frame.view, close.x + 1, close.y);
        let frame = render(&app, 140, 42, None, Some(&editor));
        let hint = squash(&frame.text);
        assert!(hint.contains("[a]加回面板"), "{hint}");
        editor.key(&frame.view, KeyCode::Char('a'), None);
        let menu = squash(&render(&app, 140, 42, None, Some(&editor)).text);
        assert!(
            menu.contains("加回面板") && menu.contains("[1]工作階段") && menu.contains("[Esc]返回"),
            "{menu}"
        );

        let mut busy = DashboardEditor::open(None, true, Instant::now());
        busy.drag = None;
        let paused = squash(&render(&app, 30, 12, None, Some(&busy)).text);
        assert!(paused.contains("編輯版面"), "{paused}");
        let _ = std::fs::remove_dir_all(workspace);
    }
}
