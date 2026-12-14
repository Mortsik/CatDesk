use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::SystemTime;
use time::{OffsetDateTime, UtcOffset};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::browser::DetectedBrowser;
use crate::command_jobs::CommandJobManager;
use crate::tui::layout::DashboardPreference;
use crate::usage_persistence::UsagePersistence;
use crate::usage_pricing::CostEstimate;

// UI telemetry is best-effort. A stalled terminal must not grow an unbounded
// queue of request events in memory or block the server trying to publish them.
pub(crate) const UI_EVENT_CAPACITY: usize = 2048;
static APP_CONFIG_IO_LOCK: StdMutex<()> = StdMutex::new(());
use crate::mascot::{self, MascotPack};

/// Log entry displayed in the TUI.
#[derive(Clone)]
pub struct LogEntry {
    pub id: u64,
    pub time: String,
    pub level: &'static str,
    pub message: String,
}

/// MCP request flow rendered as a single timeline line.
#[derive(Clone)]
pub struct FlowLane {
    pub flow_id: String,
    pub short_id: String,
    pub events: Vec<String>,
    pub turn_usage: Option<UsageTotals>,
    /// Estimate for [`Self::turn_usage`], priced by the session's reported model.
    pub turn_cost: Option<CostEstimate>,
    pub bootstrap_status_active: bool,
    pub bootstrap_progress: FlowBootstrapProgress,
    pub bootstrap_status_close_deadline_ms: Option<u128>,
    pub anim_queue: VecDeque<FlowAnimSegment>,
    pub last_direction: FlowDirection,
    pub closing_started_ms: Option<u128>,
    pub closing_step_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlowBootstrapWidget {
    pub uri: String,
    pub tool_name: String,
    pub label: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FlowBootstrapProgress {
    pub discover_complete: bool,
    pub tools_list_complete: bool,
    pub expected_widgets: Vec<FlowBootstrapWidget>,
    pub loaded_widget_tool_names: HashSet<String>,
}

impl FlowBootstrapProgress {
    pub fn widgets_complete(&self) -> bool {
        self.expected_widgets
            .iter()
            .all(|widget| self.loaded_widget_tool_names.contains(&widget.tool_name))
    }

    pub fn is_complete(&self) -> bool {
        self.discover_complete && self.tools_list_complete && self.widgets_complete()
    }
}

const APP_CONFIG_DIR_NAME: &str = ".catdesk";
const APP_CONFIG_FILE_NAME: &str = "config.toml";
/// Re-exported so existing `state::` import paths keep resolving after the pricing
/// registry moved the canonical definition to `usage_pricing`.
pub use crate::usage_pricing::GPT_5_6_AND_EARLIER_USAGE_BUCKET;

/// Bump only when an existing ChatGPT connector must be removed and added again.
/// 9: read paths gained the line-range object form and budgetable tools'
/// outputSchemas declare the outputRef/outputBytes/outputTruncated retrieval
/// hint (catdesk-t05) — both are model-visible schema changes.
/// 10: read cuts files at a line boundary to an inline budget; the cached
/// read descriptions said budgetTruncated was always false and oversized
/// reads errored, which a model would take as "this text is complete".
/// 11: create_handoff is opt-in (`handoff_enabled`, default off) and leaves
/// tools/list unless the TUI setting enables it.
/// 12: catdesk_instruction requires model_id, variant and environment, a
/// model-visible input schema change.
pub const CURRENT_CHATGPT_CONNECTOR_REVISION: u32 = 12;

/// Token totals for one usage bucket.
///
/// The axis is the tool-call boundary, not the LLM I/O boundary:
/// `tool_input_tokens` are tool call arguments — text the LLM *produced*, charged
/// at the LLM output rate — while `tool_output_tokens` are tool results — text
/// the LLM *consumed*, charged at the LLM input rate. Pricing lives in
/// [`crate::usage_pricing`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTotals {
    pub tool_input_tokens: u64,
    pub tool_output_tokens: u64,
    pub total_tokens: u64,
    pub tool_call_count: u64,
}

pub type DailyUsageByModel = BTreeMap<String, BTreeMap<String, UsageTotals>>;
pub type DailyRequestCounts = BTreeMap<String, u64>;

impl UsageTotals {
    pub fn accumulate(
        &mut self,
        tool_input_tokens: u64,
        tool_output_tokens: u64,
        tool_call_count: u64,
    ) {
        self.tool_input_tokens = self.tool_input_tokens.saturating_add(tool_input_tokens);
        self.tool_output_tokens = self.tool_output_tokens.saturating_add(tool_output_tokens);
        self.total_tokens = self
            .tool_input_tokens
            .saturating_add(self.tool_output_tokens);
        self.tool_call_count = self.tool_call_count.saturating_add(tool_call_count);
    }

    pub fn merge(&mut self, other: &Self) {
        self.accumulate(
            other.tool_input_tokens,
            other.tool_output_tokens,
            other.tool_call_count,
        );
    }

    fn normalized(mut self) -> Self {
        self.total_tokens = self
            .tool_input_tokens
            .saturating_add(self.tool_output_tokens);
        self
    }
}

pub(crate) const LIVE_USAGE_WINDOW_MS: u128 = 60_000;

#[derive(Clone, Debug)]
struct UsageRateSample {
    recorded_at_ms: u128,
    tool_input_tokens: u64,
    tool_output_tokens: u64,
    cost: CostEstimate,
}

/// The project a session works in, as the TUI may see it: the sanitized root
/// basename plus a 64-bit hash of the canonical root path, never the path
/// itself. The hash is the project's identity; only when two projects share a
/// basename does the display add its last four hex digits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionProject {
    pub label: String,
    pub id: u64,
}

impl SessionProject {
    /// `None` when the root has no usable basename. May touch the disk to
    /// resolve the canonical root.
    pub(crate) fn from_path(path: &Path) -> Option<Self> {
        use std::hash::{Hash, Hasher};
        let label = project_display_label(path)?;
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        canonical.hash(&mut hasher);
        Some(Self {
            label,
            id: hasher.finish(),
        })
    }

    /// The short, display-only form of an identity: its last four hex digits.
    pub(crate) fn short_id(id: u64) -> String {
        format!("{:04x}", id & 0xffff)
    }
}

/// Longest project label kept; the TUI trims further to its column.
const MAX_PROJECT_LABEL_CHARS: usize = 48;

/// Strips controls, path separators and bidi overrides so a directory name is
/// safe to draw in the TUI.
fn sanitize_display_label(name: &str) -> Option<String> {
    let clean: String = name
        .chars()
        .filter(|&ch| {
            !ch.is_control()
                && !matches!(
                    ch,
                    '/' | '\\'
                        | '\u{061c}'
                        | '\u{200e}'
                        | '\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2066}'..='\u{2069}'
                )
        })
        .collect();
    let clean = clean.trim();
    (!clean.is_empty()).then(|| clean.chars().take(MAX_PROJECT_LABEL_CHARS).collect())
}

/// Display label for a session's active project: the project root's basename.
pub(crate) fn project_display_label(project: &Path) -> Option<String> {
    sanitize_display_label(&project.file_name()?.to_string_lossy())
}

/// Display label for the workspace root. A root directly inside a home
/// directory is named for the user, so it gets no label.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn workspace_display_label(workspace: &Path) -> Option<String> {
    if workspace
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|parent| {
            parent == "home" || parent == "Users" || parent == "Documents and Settings"
        })
    {
        return None;
    }
    project_display_label(workspace)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyUsageTotals {
    input_tokens: u64,
    output_tokens: u64,
    total_tokens: u64,
    tool_call_count: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageConfigMigration {
    usage_totals: Option<LegacyUsageTotals>,
    usage_by_model: Option<BTreeMap<String, UsageTotals>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentsPathMode {
    #[default]
    Default,
    Workspace,
    Catdesk,
    Codex,
    Disabled,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenStatsLayout {
    Disable,
    #[default]
    Right,
    Bottom,
}

impl TokenStatsLayout {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Right => "right",
            Self::Bottom => "bottom",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WidgetCornerStyle {
    #[default]
    Rounded,
    Square,
}

impl WidgetCornerStyle {
    pub fn all() -> &'static [WidgetCornerStyle] {
        const STYLES: [WidgetCornerStyle; 2] =
            [WidgetCornerStyle::Rounded, WidgetCornerStyle::Square];
        &STYLES
    }

    pub fn label_for(self, language: UiLanguage) -> &'static str {
        match (self, language) {
            (Self::Rounded, UiLanguage::English) => "Rounded",
            (Self::Square, UiLanguage::English) => "Square",
            (Self::Rounded, UiLanguage::TraditionalChinese) => "圓角",
            (Self::Square, UiLanguage::TraditionalChinese) => "方角",
        }
    }

    pub fn description_for(self, language: UiLanguage) -> &'static str {
        if language == UiLanguage::English {
            return self.description();
        }
        match self {
            Self::Rounded => "Widget 邊角使用圓角樣式。",
            Self::Square => "Widget 邊角使用直角樣式。",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Rounded => "Use rounded corners for the web widget.",
            Self::Square => "Use square corners for the web widget.",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rounded => "rounded",
            Self::Square => "square",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShowDetailMode {
    Disable,
    #[default]
    Expanded,
    Collapsed,
}

impl ShowDetailMode {
    pub fn all() -> &'static [ShowDetailMode] {
        const MODES: [ShowDetailMode; 3] = [
            ShowDetailMode::Disable,
            ShowDetailMode::Expanded,
            ShowDetailMode::Collapsed,
        ];
        &MODES
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Disable => "Disable",
            Self::Expanded => "Expanded",
            Self::Collapsed => "Collapsed",
        }
    }

    pub fn label_for(self, language: UiLanguage) -> &'static str {
        match (self, language) {
            (Self::Disable, UiLanguage::English) => "Disable",
            (Self::Expanded, UiLanguage::English) => "Expanded",
            (Self::Collapsed, UiLanguage::English) => "Collapsed",
            (Self::Disable, UiLanguage::TraditionalChinese) => "停用",
            (Self::Expanded, UiLanguage::TraditionalChinese) => "展開",
            (Self::Collapsed, UiLanguage::TraditionalChinese) => "收合",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Disable => "Completely disable the web widget. Fastest and uses least memory.",
            Self::Expanded => "Show the full web widget with syntax-highlighted diffs.",
            Self::Collapsed => "Show the web widget but keep code changes collapsed by default.",
        }
    }

    pub fn description_for(self, language: UiLanguage) -> &'static str {
        if language == UiLanguage::English {
            return self.description();
        }
        match self {
            Self::Disable => "完全停用網頁 Widget，速度最快且最省記憶體。",
            Self::Expanded => "顯示完整網頁 Widget 與語法高亮差異。",
            Self::Collapsed => "顯示網頁 Widget，但預設收合程式碼變更。",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Expanded => "expanded",
            Self::Collapsed => "collapsed",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiLanguage {
    #[default]
    English,
    TraditionalChinese,
}

impl UiLanguage {
    pub fn toggled(self) -> Self {
        match self {
            Self::English => Self::TraditionalChinese,
            Self::TraditionalChinese => Self::English,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::English => "English",
            Self::TraditionalChinese => "繁體中文",
        }
    }

    pub fn is_traditional_chinese(self) -> bool {
        matches!(self, Self::TraditionalChinese)
    }

    pub fn text<'a>(self, english: &'a str, traditional_chinese: &'a str) -> &'a str {
        if self.is_traditional_chinese() {
            traditional_chinese
        } else {
            english
        }
    }
}
pub fn app_config_path() -> std::io::Result<PathBuf> {
    Ok(user_home_dir()?
        .join(APP_CONFIG_DIR_NAME)
        .join(APP_CONFIG_FILE_NAME))
}

pub fn save_widget_corner_style(style: WidgetCornerStyle) -> std::io::Result<PathBuf> {
    let path = app_config_path()?;
    let mut config = AppConfig::load_from_path(&path)?;
    config.widget_corner_style = style;
    config.save_to_path(&path)?;
    Ok(path)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    pub ngrok_authtoken: Option<String>,
    pub mcp_slug: Option<String>,
    pub ngrok_domain: Option<String>,
    #[serde(default)]
    pub last_started_version: Option<String>,
    #[serde(default)]
    pub chatgpt_connector_revision: Option<u32>,
    #[serde(default)]
    pub agents_path_mode: AgentsPathMode,
    #[serde(default)]
    pub token_stats_layout: TokenStatsLayout,
    #[serde(default)]
    pub show_detail_mode: ShowDetailMode,
    #[serde(default)]
    pub widget_corner_style: WidgetCornerStyle,
    #[serde(default)]
    pub macos_terminal_profile: Option<bool>,
    #[serde(default)]
    pub ui_language: UiLanguage,
    #[serde(default)]
    pub partner_binagotchy_seed: Option<String>,
    #[serde(default)]
    pub set_catdesk_as_co_author: bool,
    #[serde(default)]
    pub handoff_enabled: bool,
    /// Runs run_command/start_command inside the Linux bubblewrap sandbox.
    /// Missing in older configs means enabled: confinement stays the default.
    #[serde(default = "default_sandbox_enabled")]
    pub sandbox_enabled: bool,
    /// Customised dashboard layout. Absent means the built-in layout; an
    /// invalid stored layout is dropped on load. Written only by
    /// `save_dashboard_layout`, never by `persist_state`.
    #[serde(
        default,
        deserialize_with = "tolerant_dashboard_layout",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) dashboard_layout: Option<DashboardPreference>,
    pub mode: Mode,
    pub tool_mode: ToolMode,
    #[serde(default)]
    pub usage_by_model: BTreeMap<String, UsageTotals>,
    #[serde(default)]
    pub daily_usage_by_model: DailyUsageByModel,
    #[serde(default)]
    pub total_request_count: u64,
    /// MCP requests per local calendar day (`YYYY-MM-DD`). Starts empty on
    /// existing installs: `total_request_count` has no per-day history.
    #[serde(default)]
    pub daily_request_counts: DailyRequestCounts,
    pub selected_browser: Option<DetectedBrowser>,
}

/// A malformed `dashboardLayout` (wrong type, out-of-range or negative
/// integer, garbage table) reads as absent instead of failing the whole
/// config. Only this field is lenient: errors in other keys still surface.
fn tolerant_dashboard_layout<'de, D>(
    deserializer: D,
) -> Result<Option<DashboardPreference>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = toml::Value::deserialize(deserializer)?;
    Ok(DashboardPreference::deserialize(value).ok())
}

fn default_sandbox_enabled() -> bool {
    true
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            ngrok_authtoken: None,
            mcp_slug: None,
            ngrok_domain: None,
            last_started_version: None,
            chatgpt_connector_revision: None,
            agents_path_mode: AgentsPathMode::Default,
            token_stats_layout: TokenStatsLayout::Right,
            show_detail_mode: ShowDetailMode::Expanded,
            widget_corner_style: WidgetCornerStyle::Rounded,
            macos_terminal_profile: None,
            ui_language: UiLanguage::English,
            partner_binagotchy_seed: None,
            set_catdesk_as_co_author: false,
            handoff_enabled: false,
            sandbox_enabled: true,
            dashboard_layout: None,
            mode: Mode::Both,
            tool_mode: ToolMode::MultiTools,
            usage_by_model: BTreeMap::new(),
            daily_usage_by_model: DailyUsageByModel::new(),
            total_request_count: 0,
            daily_request_counts: DailyRequestCounts::new(),
            selected_browser: None,
        }
    }
}

impl AppConfig {
    fn normalized(mut self) -> Self {
        self.dashboard_layout = self.dashboard_layout.filter(DashboardPreference::is_valid);
        self.ngrok_authtoken = self
            .ngrok_authtoken
            .take()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        self.ngrok_domain = self
            .ngrok_domain
            .take()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        self.partner_binagotchy_seed = self
            .partner_binagotchy_seed
            .take()
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty());
        self.usage_by_model = self
            .usage_by_model
            .into_iter()
            .map(|(bucket, usage)| (bucket, usage.normalized()))
            .collect();
        self.daily_usage_by_model = self
            .daily_usage_by_model
            .into_iter()
            .map(|(day, usage_by_model)| {
                let usage_by_model = usage_by_model
                    .into_iter()
                    .map(|(bucket, usage)| (bucket, usage.normalized()))
                    .collect();
                (day, usage_by_model)
            })
            .collect();
        self
    }

    fn load_from_path(path: &Path) -> std::io::Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        let mut config = toml::from_str::<Self>(&text).map_err(std::io::Error::other)?;
        let migration =
            toml::from_str::<UsageConfigMigration>(&text).map_err(std::io::Error::other)?;

        match (migration.usage_totals, migration.usage_by_model) {
            (Some(_), Some(_)) => Err(std::io::Error::other(
                "config contains both legacy usageTotals and usageByModel",
            )),
            (Some(legacy), None) => {
                let _legacy_total_tokens = legacy.total_tokens;
                config.usage_by_model.insert(
                    GPT_5_6_AND_EARLIER_USAGE_BUCKET.to_string(),
                    UsageTotals {
                        tool_input_tokens: legacy.input_tokens,
                        tool_output_tokens: legacy.output_tokens,
                        total_tokens: legacy.input_tokens.saturating_add(legacy.output_tokens),
                        tool_call_count: legacy.tool_call_count,
                    },
                );
                let config = config.normalized();
                config.save_to_path(path)?;
                Ok(config)
            }
            (None, _) => Ok(config.normalized()),
        }
    }

    fn save_to_path(&self, path: &Path) -> std::io::Result<()> {
        let config = self.clone().normalized();
        let parent = path.parent().ok_or_else(|| {
            std::io::Error::other("failed to resolve config directory for config.toml")
        })?;
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }

        let text = toml::to_string_pretty(&config).map_err(std::io::Error::other)?;
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("config.toml");
        let temp_path = parent.join(format!(
            ".{file_name}.tmp-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let write_result = (|| -> std::io::Result<()> {
            let mut file = options.open(&temp_path)?;
            use std::io::Write as _;
            file.write_all(text.as_bytes())?;
            file.flush()?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp_path, path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
                fs::File::open(parent)?.sync_all()?;
            }
            Ok(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        write_result
    }
}

/// Direction for flow animation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FlowDirection {
    Forward,  // request: Your computer -> ChatGPT Web
    Backward, // response: ChatGPT Web -> Your computer
}

/// Live telemetry for one tool's streak of consecutive identical 504s.
/// `reason` distinguishes failure classes (`deadline_timeout@execution` vs
/// `deadline_timeout@queue`), so a streak only grows while every 504 fails
/// the same way; any other outcome resets the tool's streak.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolTimeoutStreak {
    pub tool: String,
    pub reason: &'static str,
    pub count: u32,
}

pub enum ServerUiEvent {
    IncrementRequestCount,
    RecordToolCallOutcome {
        tool: String,
        /// `Some(reason)` marks a 504 whose class is `terminal_reason@stage`;
        /// `None` marks any other outcome and resets the tool's streak.
        gateway_timeout_reason: Option<&'static str>,
    },
    RecordBootstrapDiscoverResponse {
        flow_id: String,
        success: bool,
    },
    RecordBootstrapToolsListResponse {
        flow_id: String,
        success: bool,
        widgets: Vec<FlowBootstrapWidget>,
    },
    RecordBootstrapWidgetReadResponse {
        flow_id: String,
        tool_name: String,
        success: bool,
    },
    RecordTurnUsage {
        flow_id: String,
        tool_input_tokens: u64,
        tool_output_tokens: u64,
        /// Priced by the session's reported model; unpriced when it has none.
        cost: CostEstimate,
    },
    Log {
        level: &'static str,
        message: String,
    },
}

/// Per-flow queued animation segment.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FlowAnimKind {
    Move,
    Turn,
}

#[derive(Clone, Copy)]
pub struct FlowAnimSegment {
    pub kind: FlowAnimKind,
    pub direction: FlowDirection,
    pub started_ms: u128,
    pub ends_ms: u128,
    pub step_ms: u64,
    pub start_cells: usize,
    pub end_cells: usize,
}

/// Which MCP backends to enable.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    Computer, // run_command only
    Browser,  // chrome-devtools-mcp only
    Both,     // both
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Computer => "Computer",
            Mode::Browser => "Browser",
            Mode::Both => "Both",
        }
    }

    pub fn label_for(self, language: UiLanguage) -> &'static str {
        match (self, language) {
            (Mode::Computer, UiLanguage::English) => "Computer",
            (Mode::Browser, UiLanguage::English) => "Browser",
            (Mode::Both, UiLanguage::English) => "Both",
            (Mode::Computer, UiLanguage::TraditionalChinese) => "電腦",
            (Mode::Browser, UiLanguage::TraditionalChinese) => "瀏覽器",
            (Mode::Both, UiLanguage::TraditionalChinese) => "兩者",
        }
    }

    pub fn computer_enabled(self) -> bool {
        matches!(self, Mode::Computer | Mode::Both)
    }
    pub fn browser_enabled(self) -> bool {
        matches!(self, Mode::Browser | Mode::Both)
    }
}

/// Which local toolset to expose in MCP.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolMode {
    MultiTools, // codex/claude-style workspace tools
    ReadOnly,   // read-only safe tools only
}

impl ToolMode {
    pub fn all() -> &'static [Self] {
        const TOOL_MODES: [ToolMode; 2] = [ToolMode::MultiTools, ToolMode::ReadOnly];
        &TOOL_MODES
    }

    pub fn label(self) -> &'static str {
        match self {
            ToolMode::MultiTools => "multi-tools",
            ToolMode::ReadOnly => "read-only",
        }
    }

    pub fn label_for(self, language: UiLanguage) -> &'static str {
        match (self, language) {
            (ToolMode::MultiTools, UiLanguage::English) => "multi-tools",
            (ToolMode::ReadOnly, UiLanguage::English) => "read-only",
            (ToolMode::MultiTools, UiLanguage::TraditionalChinese) => "多工具",
            (ToolMode::ReadOnly, UiLanguage::TraditionalChinese) => "唯讀",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            ToolMode::MultiTools => "Expose workspace read/write tools plus run_command.",
            ToolMode::ReadOnly => "Expose safe read-only workspace tools only.",
        }
    }

    pub fn description_for(self, language: UiLanguage) -> &'static str {
        if language == UiLanguage::English {
            return self.description();
        }
        match self {
            ToolMode::MultiTools => "提供工作區讀寫工具與 run_command。",
            ToolMode::ReadOnly => "只提供安全的唯讀工作區工具。",
        }
    }

    pub fn run_command_enabled(self) -> bool {
        matches!(self, ToolMode::MultiTools)
    }

    pub fn write_tools_enabled(self) -> bool {
        matches!(self, ToolMode::MultiTools)
    }

    pub fn read_only(self) -> bool {
        matches!(self, ToolMode::ReadOnly)
    }
}

/// Shared application state across server, ngrok, and TUI.
pub struct AppState {
    pub mode: Mode,
    pub tool_mode: ToolMode,
    pub show_detail_mode: ShowDetailMode,
    pub ui_language: UiLanguage,
    pub mcp_slug: String,
    pub ngrok_domain: Option<String>,
    pub is_returning_user: bool,
    pub chatgpt_connector_refresh_required: bool,
    pub chatgpt_connector_revision: Option<u32>,
    pub server_running: bool,
    pub ngrok_running: bool,
    pub ngrok_url: Option<String>,
    pub remote_connected: bool,
    pub last_remote_activity_ms: Option<u128>,
    pub devtools_running: bool,
    pub port: u16,
    pub workspace_root: String,
    pub mascot_seed: u64,
    pub partner_binagotchy_seed: Option<String>,
    pub set_catdesk_as_co_author: bool,
    pub handoff_enabled: bool,
    pub mascot: MascotPack,
    pub detected_browsers: Vec<DetectedBrowser>,
    pub selected_browser: Option<DetectedBrowser>,
    pub logs: Vec<LogEntry>,
    next_log_id: u64,
    pub flows: Vec<FlowLane>,
    pub flow_bootstrap_progress: HashMap<String, FlowBootstrapProgress>,
    connected_chat_ids: HashSet<String>,
    pub request_count: u64,
    pub total_request_count: u64,
    pub daily_request_counts: DailyRequestCounts,
    /// When the last tool call was observed, for stream-failure correlation:
    /// a stream error long after this is unlikely to be CatDesk's fault.
    pub last_tool_call_ms: Option<u128>,
    /// Per-tool consecutive identical 504 streaks, fed by
    /// [`ServerUiEvent::RecordToolCallOutcome`]. Bounded by the number of
    /// known tool names; session telemetry only, never persisted.
    pub tool_timeout_streaks: HashMap<String, ToolTimeoutStreak>,
    /// Status panel shows the full usage history (today, per-day average,
    /// all time, 7 days) instead of only the live and session rows. Toggled
    /// with `u`; session-only view state, never persisted.
    pub usage_history_visible: bool,
    pub usage_by_model: BTreeMap<String, UsageTotals>,
    pub daily_usage_by_model: DailyUsageByModel,
    pub session_usage_totals: UsageTotals,
    pub session_usage_cost: CostEstimate,
    /// The server's per-session contexts (project, reported model), shared
    /// with the server's instruction gate. The TUI reads them straight from
    /// here (see [`Self::session_views`]); nothing is pushed through events.
    pub(crate) session_contexts: crate::session_context::SessionContextStore,
    usage_rate_samples: VecDeque<UsageRateSample>,
    usage_persistence: UsagePersistence,
    pub command_jobs: CommandJobManager,
    config_path: PathBuf,
    pub server_handle: Option<tokio::task::JoinHandle<()>>,
    pub ngrok_task: Option<tokio::task::JoinHandle<()>>,
    pub remote_browser_child: Option<tokio::process::Child>,
    pub devtools_child: Option<tokio::process::Child>,
}

pub type SharedState = Arc<Mutex<AppState>>;

pub const FLOW_ANIM_CELLS: usize = 48;
const FLOW_LINK_CELLS: u64 = FLOW_ANIM_CELLS as u64;
const FLOW_CHAIN_DELAY_CELLS: u64 = 0;
const FLOW_FORWARD_ANIMATION_DURATION_MS: u64 = 125;
const FLOW_BACKWARD_ANIMATION_DURATION_MS: u64 = 125;
const FLOW_STEP_FIXED_MS: u64 =
    (FLOW_FORWARD_ANIMATION_DURATION_MS + FLOW_LINK_CELLS - 1) / FLOW_LINK_CELLS;
const FLOW_TURN_TRANSITION_MS: u64 = 24;
const FLOW_CLOSE_PRUNE_MULTIPLIER: u64 = 3;
const FLOW_BOOTSTRAP_STATUS_CLOSE_DELAY_MS: u128 = 3_000;

fn short_flow_id(flow_id: &str) -> String {
    flow_id[..flow_id.len().min(8)].to_string()
}

#[cfg(test)]
pub fn user_home_dir() -> std::io::Result<PathBuf> {
    Ok(std::env::temp_dir().join(format!("catdesk-test-home-{}", std::process::id())))
}

#[cfg(not(test))]
pub fn user_home_dir() -> std::io::Result<PathBuf> {
    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(home));
    }

    #[cfg(windows)]
    {
        if let Some(user_profile) =
            std::env::var_os("USERPROFILE").filter(|value| !value.is_empty())
        {
            return Ok(PathBuf::from(user_profile));
        }

        let home_drive = std::env::var_os("HOMEDRIVE").filter(|value| !value.is_empty());
        let home_path = std::env::var_os("HOMEPATH").filter(|value| !value.is_empty());
        if let (Some(home_drive), Some(home_path)) = (home_drive, home_path) {
            let mut path = PathBuf::from(home_drive);
            path.push(home_path);
            return Ok(path);
        }
    }

    Err(std::io::Error::other(
        "could not resolve the user home directory from HOME, USERPROFILE, or HOMEDRIVE/HOMEPATH",
    ))
}

pub fn load_app_config() -> std::io::Result<AppConfig> {
    AppConfig::load_from_path(&app_config_path()?)
}

/// The command sandbox setting in effect for a config result: an unreadable
/// or invalid config keeps the shipped default, sandboxed.
pub(crate) fn sandbox_enabled_from(config: std::io::Result<AppConfig>) -> bool {
    config.map_or(true, |config| config.sandbox_enabled)
}

/// Reads the sandbox setting straight from disk, never from a cache: a
/// cached copy could outlive a config that stopped being readable.
pub(crate) fn sandbox_enabled_at(path: &Path) -> bool {
    sandbox_enabled_from(AppConfig::load_from_path(path))
}

pub fn load_ngrok_authtoken() -> std::io::Result<Option<String>> {
    Ok(load_app_config()?.ngrok_authtoken)
}

fn update_app_config_at_path<F>(path: &Path, update: F) -> std::io::Result<()>
where
    F: FnOnce(&mut AppConfig),
{
    let _guard = APP_CONFIG_IO_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut config = AppConfig::load_from_path(path)?;
    update(&mut config);
    config.save_to_path(path)
}

/// Read-modify-write of the `dashboardLayout` key alone under the config
/// lock. A layout that fails validation is an error and nothing is written.
pub(crate) fn save_dashboard_layout_at_path(
    path: &Path,
    layout: Option<DashboardPreference>,
) -> std::io::Result<()> {
    if layout.as_ref().is_some_and(|layout| !layout.is_valid()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Invalid dashboard layout",
        ));
    }
    update_app_config_at_path(path, |config| config.dashboard_layout = layout)
}

pub(crate) fn persist_usage_by_model_at_path_if_current(
    path: &Path,
    usage_by_model: BTreeMap<String, UsageTotals>,
    daily_usage_by_model: DailyUsageByModel,
    total_request_count: u64,
    daily_request_counts: DailyRequestCounts,
    expected_generation: u64,
    current_generation: &AtomicU64,
) -> std::io::Result<bool> {
    let _guard = APP_CONFIG_IO_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if current_generation.load(AtomicOrdering::Acquire) != expected_generation {
        return Ok(false);
    }
    let mut config = AppConfig::load_from_path(path)?;
    config.usage_by_model = usage_by_model;
    config.daily_usage_by_model = daily_usage_by_model;
    config.total_request_count = total_request_count;
    config.daily_request_counts = daily_request_counts;
    config.save_to_path(path)?;
    Ok(true)
}

pub fn save_ngrok_authtoken(token: &str) -> std::io::Result<PathBuf> {
    let path = app_config_path()?;
    update_app_config_at_path(&path, |config| {
        config.ngrok_authtoken = Some(token.to_string());
    })?;
    Ok(path)
}

pub fn load_ngrok_domain() -> std::io::Result<Option<String>> {
    Ok(load_app_config()?.ngrok_domain)
}

pub fn save_ngrok_domain(domain: &str) -> std::io::Result<PathBuf> {
    let path = app_config_path()?;
    update_app_config_at_path(&path, |config| {
        config.ngrok_domain = Some(domain.to_string());
    })?;
    Ok(path)
}

pub fn save_agents_path_mode(mode: AgentsPathMode) -> std::io::Result<PathBuf> {
    let path = app_config_path()?;
    update_app_config_at_path(&path, |config| config.agents_path_mode = mode)?;
    Ok(path)
}

pub fn save_token_stats_layout(layout: TokenStatsLayout) -> std::io::Result<PathBuf> {
    let path = app_config_path()?;
    update_app_config_at_path(&path, |config| config.token_stats_layout = layout)?;
    Ok(path)
}

pub fn save_show_detail_mode(mode: ShowDetailMode) -> std::io::Result<PathBuf> {
    let path = app_config_path()?;
    update_app_config_at_path(&path, |config| config.show_detail_mode = mode)?;
    Ok(path)
}

pub fn load_macos_terminal_profile() -> std::io::Result<Option<bool>> {
    Ok(load_app_config()?.macos_terminal_profile)
}

pub fn save_macos_terminal_profile(enabled: bool) -> std::io::Result<PathBuf> {
    let path = app_config_path()?;
    update_app_config_at_path(&path, |config| {
        config.macos_terminal_profile = Some(enabled)
    })?;
    Ok(path)
}

pub(crate) fn parse_seed_hex(seed: &str) -> std::io::Result<u64> {
    u64::from_str_radix(seed, 16).map_err(|error| {
        std::io::Error::other(format!("invalid partner Binagotchy seed `{seed}`: {error}"))
    })
}

pub(crate) fn local_now() -> OffsetDateTime {
    let now = OffsetDateTime::now_utc();
    let offset = UtcOffset::local_offset_at(now).unwrap_or(UtcOffset::UTC);
    now.to_offset(offset)
}

pub(crate) fn local_usage_day_key(now: OffsetDateTime) -> String {
    now.date().to_string()
}

fn format_hms(now: OffsetDateTime) -> String {
    format!("{:02}:{:02}:{:02}", now.hour(), now.minute(), now.second())
}

fn now_hms() -> String {
    format_hms(local_now())
}

fn now_unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn derive_flow_step_ms() -> u64 {
    FLOW_STEP_FIXED_MS
}

fn prune_finished_segments(queue: &mut VecDeque<FlowAnimSegment>, now_ms: u128) {
    while let Some(seg) = queue.front() {
        if seg.ends_ms <= now_ms {
            queue.pop_front();
        } else {
            break;
        }
    }
}

fn current_queue_segment(
    queue: &VecDeque<FlowAnimSegment>,
    now_ms: u128,
) -> Option<FlowAnimSegment> {
    if let Some(seg) = queue
        .iter()
        .find(|seg| seg.started_ms <= now_ms && now_ms < seg.ends_ms)
    {
        return Some(*seg);
    }
    queue.front().copied()
}

pub(crate) fn flow_anim_lit_count(seg: FlowAnimSegment, now_ms: u128) -> usize {
    if seg.started_ms >= seg.ends_ms {
        return seg.end_cells;
    }
    if now_ms <= seg.started_ms {
        return seg.start_cells;
    }
    if now_ms >= seg.ends_ms {
        return seg.end_cells;
    }

    let duration_ms = seg.ends_ms.saturating_sub(seg.started_ms);
    if duration_ms == 0 {
        return seg.end_cells;
    }

    let elapsed_ms = now_ms.saturating_sub(seg.started_ms);
    let distance = seg.end_cells.abs_diff(seg.start_cells) as u128;
    let progressed = ((distance * elapsed_ms) / duration_ms) as usize;

    if seg.end_cells >= seg.start_cells {
        (seg.start_cells + progressed).min(seg.end_cells)
    } else {
        seg.start_cells
            .saturating_sub(progressed.min(seg.start_cells - seg.end_cells))
    }
}

fn move_segment_duration_ms(
    direction: FlowDirection,
    _step_ms: u64,
    start_cells: usize,
    end_cells: usize,
) -> u128 {
    let cells_to_travel = end_cells.abs_diff(start_cells) as u128;
    if cells_to_travel == 0 {
        return 0;
    }
    let base_duration_ms = match direction {
        FlowDirection::Forward => FLOW_FORWARD_ANIMATION_DURATION_MS as u128,
        FlowDirection::Backward => FLOW_BACKWARD_ANIMATION_DURATION_MS as u128,
    };
    ((cells_to_travel + FLOW_CHAIN_DELAY_CELLS as u128) * base_duration_ms)
        .div_ceil(FLOW_LINK_CELLS as u128)
}

fn enqueue_flow_segment(
    queue: &mut VecDeque<FlowAnimSegment>,
    direction: FlowDirection,
    now_ms: u128,
    step_ms: u64,
) {
    prune_finished_segments(queue, now_ms);

    let current_seg = current_queue_segment(queue, now_ms);
    let current_direction = current_seg
        .map(|seg| seg.direction)
        .or_else(|| queue.back().map(|seg| seg.direction));
    let current_cells = current_seg
        .map(|seg| flow_anim_lit_count(seg, now_ms))
        .or_else(|| queue.back().map(|seg| seg.end_cells))
        .unwrap_or(0)
        .min(FLOW_ANIM_CELLS);

    queue.clear();

    let mut start_ms = now_ms;
    let mut move_start_cells = 0usize;

    if let Some(current_direction) = current_direction {
        if current_direction == direction {
            move_start_cells = current_cells;
        } else if current_cells > 0 {
            let turn_end = start_ms + FLOW_TURN_TRANSITION_MS as u128;
            queue.push_back(FlowAnimSegment {
                kind: FlowAnimKind::Turn,
                direction: current_direction,
                started_ms: start_ms,
                ends_ms: turn_end,
                step_ms,
                start_cells: current_cells,
                end_cells: 0,
            });
            start_ms = turn_end;
        }
    }

    let move_end =
        start_ms + move_segment_duration_ms(direction, step_ms, move_start_cells, FLOW_ANIM_CELLS);
    if move_end > start_ms {
        queue.push_back(FlowAnimSegment {
            kind: FlowAnimKind::Move,
            direction,
            started_ms: start_ms,
            ends_ms: move_end,
            step_ms,
            start_cells: move_start_cells,
            end_cells: FLOW_ANIM_CELLS,
        });
    }
}

fn events_start_bootstrap_status(events: &[String]) -> bool {
    events.iter().any(|event| event == "server/discover")
}

fn is_bootstrap_status_event(event: &str) -> bool {
    event == "server/discover" || event == "tools/list" || event.starts_with("resources/read:")
}

fn events_are_bootstrap_status_events(events: &[String]) -> bool {
    events.iter().all(|event| is_bootstrap_status_event(event))
}

impl AppState {
    pub fn new(port: u16, workspace_root: String) -> std::io::Result<Self> {
        let config_path = app_config_path()?;
        Self::from_config_path(port, workspace_root, config_path)
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        port: u16,
        workspace_root: String,
        config_path: PathBuf,
    ) -> std::io::Result<Self> {
        Self::from_config_path(port, workspace_root, config_path)
    }

    fn from_config_path(
        port: u16,
        workspace_root: String,
        config_path: PathBuf,
    ) -> std::io::Result<Self> {
        let config = AppConfig::load_from_path(&config_path)?;
        let partner_binagotchy_seed = config.partner_binagotchy_seed.clone();
        let mascot_seed = if let Some(seed) = partner_binagotchy_seed.as_deref() {
            parse_seed_hex(seed)?
        } else {
            rand::random::<u64>()
        };
        let mascot = mascot::build_workspace_mascot(mascot_seed);
        #[cfg(not(test))]
        if partner_binagotchy_seed.is_none() {
            mascot::archive_startup_mascot(mascot_seed)?;
        }
        let is_returning_user = config.mcp_slug.is_some() && config.ngrok_domain.is_some();
        let stored_connector_revision = config.chatgpt_connector_revision;
        let chatgpt_connector_refresh_required = is_returning_user
            && stored_connector_revision.unwrap_or(0) < CURRENT_CHATGPT_CONNECTOR_REVISION;
        let chatgpt_connector_revision = if is_returning_user {
            stored_connector_revision
        } else {
            Some(CURRENT_CHATGPT_CONNECTOR_REVISION)
        };
        let mcp_slug = match config.mcp_slug {
            Some(slug) if !slug.is_empty() => slug,
            _ => generate_mcp_slug(),
        };

        Ok(Self {
            mode: config.mode,
            tool_mode: config.tool_mode,
            show_detail_mode: config.show_detail_mode,
            ui_language: config.ui_language,
            mcp_slug,
            ngrok_domain: config.ngrok_domain.clone(),
            is_returning_user,
            chatgpt_connector_refresh_required,
            chatgpt_connector_revision,
            server_running: false,
            ngrok_running: false,
            ngrok_url: None,
            remote_connected: false,
            last_remote_activity_ms: None,
            devtools_running: false,
            port,
            mascot_seed,
            partner_binagotchy_seed,
            set_catdesk_as_co_author: config.set_catdesk_as_co_author,
            handoff_enabled: config.handoff_enabled,
            mascot,
            workspace_root,
            detected_browsers: Vec::new(),
            selected_browser: config.selected_browser,
            logs: Vec::new(),
            next_log_id: 0,
            flows: Vec::new(),
            flow_bootstrap_progress: HashMap::new(),
            connected_chat_ids: HashSet::new(),
            request_count: 0,
            total_request_count: config.total_request_count,
            daily_request_counts: config.daily_request_counts,
            last_tool_call_ms: None,
            tool_timeout_streaks: HashMap::new(),
            usage_history_visible: false,
            usage_by_model: config.usage_by_model,
            daily_usage_by_model: config.daily_usage_by_model,
            session_usage_totals: UsageTotals::default(),
            session_usage_cost: CostEstimate::default(),
            session_contexts: crate::session_context::SessionContextStore::with_anonymous(false),
            usage_rate_samples: VecDeque::new(),
            usage_persistence: UsagePersistence::new(config_path.clone()),
            command_jobs: crate::job_store::JobStore::default_dir()
                .map(CommandJobManager::with_store)
                .unwrap_or_else(CommandJobManager::new),
            config_path,
            server_handle: None,
            ngrok_task: None,
            remote_browser_child: None,
            devtools_child: None,
        })
    }

    pub fn mcp_path(&self) -> String {
        format!("/{}/mcp", self.mcp_slug)
    }

    pub fn public_mcp_url(&self) -> Option<String> {
        self.ngrok_url
            .as_ref()
            .map(|url| format!("{url}{}", self.mcp_path()))
    }

    pub fn log(&mut self, level: &'static str, message: String) {
        let now = now_hms();
        let id = self.next_log_id;
        self.next_log_id = self.next_log_id.checked_add(1).expect("log id exhausted");
        self.logs.push(LogEntry {
            id,
            time: now,
            level,
            message,
        });
        if self.logs.len() > 500 {
            self.logs.remove(0);
        }
    }

    fn app_config(&self) -> std::io::Result<AppConfig> {
        let mut config = AppConfig::load_from_path(&self.config_path)?;
        config.mcp_slug = Some(self.mcp_slug.clone());
        config.ngrok_domain = self.ngrok_domain.clone();
        config.last_started_version = Some(env!("CARGO_PKG_VERSION").to_string());
        config.chatgpt_connector_revision = self.chatgpt_connector_revision;
        config.partner_binagotchy_seed = self.partner_binagotchy_seed.clone();
        config.set_catdesk_as_co_author = self.set_catdesk_as_co_author;
        config.handoff_enabled = self.handoff_enabled;
        // sandboxEnabled is deliberately not copied from memory: the copy on
        // disk is what commands use, and only save_sandbox_enabled writes it.
        config.mode = self.mode;
        config.tool_mode = self.tool_mode;
        config.show_detail_mode = self.show_detail_mode;
        config.ui_language = self.ui_language;
        config.usage_by_model = self.usage_by_model.clone();
        config.daily_usage_by_model = self.daily_usage_by_model.clone();
        config.total_request_count = self.total_request_count;
        config.daily_request_counts = self.daily_request_counts.clone();
        config.selected_browser = self.selected_browser.clone();
        Ok(config.normalized())
    }

    pub fn regenerate_mcp_slug(&mut self) {
        self.mcp_slug = generate_mcp_slug();
    }

    pub fn acknowledge_chatgpt_connector_refresh(&mut self) {
        self.chatgpt_connector_revision = Some(CURRENT_CHATGPT_CONNECTOR_REVISION);
        self.chatgpt_connector_refresh_required = false;
    }

    pub fn persist_state(&self) -> std::io::Result<()> {
        self.usage_persistence.supersede_pending();
        let result = (|| -> std::io::Result<()> {
            let _guard = APP_CONFIG_IO_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.app_config()?.save_to_path(&self.config_path)
        })();
        if result.is_err() {
            self.usage_persistence.schedule(
                self.usage_by_model.clone(),
                self.daily_usage_by_model.clone(),
                self.total_request_count,
                self.daily_request_counts.clone(),
            );
        }
        result
    }

    /// The sandbox setting production commands will actually use, read from
    /// disk: there is no in-memory copy that could drift from it.
    pub(crate) fn effective_sandbox_enabled(&self) -> bool {
        sandbox_enabled_at(&self.config_path)
    }

    /// Saves only `sandboxEnabled`, leaving every other key as it is on disk.
    pub(crate) fn save_sandbox_enabled(&self, enabled: bool) -> std::io::Result<()> {
        update_app_config_at_path(&self.config_path, |config| {
            config.sandbox_enabled = enabled;
        })
    }

    /// Where the app config lives, for work that must leave the state lock
    /// (saving the layout from a blocking task).
    pub(crate) fn config_path(&self) -> PathBuf {
        self.config_path.clone()
    }

    /// The saved dashboard layout, read from disk (invalid layouts are
    /// already dropped by `load_from_path`). Unreadable config means none.
    pub(crate) fn saved_dashboard_layout(&self) -> Option<DashboardPreference> {
        AppConfig::load_from_path(&self.config_path)
            .ok()
            .and_then(|config| config.dashboard_layout)
    }

    /// Saves only `dashboardLayout` (`None` removes the key), leaving every
    /// other key as it is on disk. Invalid layouts are rejected unwritten.
    /// The dashboard saves through `save_dashboard_layout_at_path` from a
    /// blocking task; this method form is for tests.
    #[cfg(test)]
    pub(crate) fn save_dashboard_layout(
        &self,
        layout: Option<DashboardPreference>,
    ) -> std::io::Result<()> {
        save_dashboard_layout_at_path(&self.config_path, layout)
    }

    pub fn persist_state_with_log(&mut self) {
        if let Err(e) = self.persist_state() {
            self.log("WARN", format!("Failed to persist app state: {e}"));
        }
    }

    pub fn all_time_usage_totals(&self) -> UsageTotals {
        let mut totals = UsageTotals::default();
        for usage in self.usage_by_model.values() {
            totals.merge(usage);
        }
        totals
    }

    pub fn today_usage_by_model(&self) -> Option<&BTreeMap<String, UsageTotals>> {
        let day_key = local_usage_day_key(local_now());
        self.daily_usage_by_model.get(&day_key)
    }

    pub fn today_request_count(&self) -> u64 {
        let day_key = local_usage_day_key(local_now());
        self.daily_request_counts
            .get(&day_key)
            .copied()
            .unwrap_or_default()
    }

    pub fn tracked_request_day_count(&self) -> usize {
        self.daily_request_counts
            .values()
            .filter(|count| **count > 0)
            .count()
    }

    pub fn tracked_usage_day_count(&self) -> usize {
        self.daily_usage_by_model
            .values()
            .filter(|usage_by_model| {
                usage_by_model.values().any(|usage| {
                    usage.tool_call_count > 0
                        || usage.tool_input_tokens > 0
                        || usage.tool_output_tokens > 0
                })
            })
            .count()
    }

    pub fn reset_usage_billing(&mut self) {
        self.usage_by_model.clear();
        self.daily_usage_by_model.clear();
    }

    /// Records one tool call in `bucket` and returns its cost estimate.
    pub fn record_turn_usage(
        &mut self,
        bucket: &str,
        tool_input_tokens: u64,
        tool_output_tokens: u64,
    ) -> CostEstimate {
        self.record_turn_usage_at(
            bucket,
            tool_input_tokens,
            tool_output_tokens,
            now_unix_millis(),
        )
    }

    pub fn schedule_usage_persistence(&self) {
        self.usage_persistence.schedule(
            self.usage_by_model.clone(),
            self.daily_usage_by_model.clone(),
            self.total_request_count,
            self.daily_request_counts.clone(),
        );
    }

    fn record_turn_usage_at(
        &mut self,
        bucket: &str,
        tool_input_tokens: u64,
        tool_output_tokens: u64,
        now_ms: u128,
    ) -> CostEstimate {
        let day_key = local_usage_day_key(local_now());
        self.record_turn_usage_at_day(
            bucket,
            tool_input_tokens,
            tool_output_tokens,
            now_ms,
            &day_key,
        )
    }

    fn record_turn_usage_at_day(
        &mut self,
        bucket: &str,
        tool_input_tokens: u64,
        tool_output_tokens: u64,
        now_ms: u128,
        day_key: &str,
    ) -> CostEstimate {
        let cost = CostEstimate::for_tool_call(bucket, tool_input_tokens, tool_output_tokens);
        self.usage_by_model
            .entry(bucket.to_string())
            .or_default()
            .accumulate(tool_input_tokens, tool_output_tokens, 1);
        self.daily_usage_by_model
            .entry(day_key.to_string())
            .or_default()
            .entry(bucket.to_string())
            .or_default()
            .accumulate(tool_input_tokens, tool_output_tokens, 1);
        self.session_usage_totals
            .accumulate(tool_input_tokens, tool_output_tokens, 1);
        self.session_usage_cost.merge(cost);
        self.usage_rate_samples.push_back(UsageRateSample {
            recorded_at_ms: now_ms,
            tool_input_tokens,
            tool_output_tokens,
            cost,
        });
        while self.usage_rate_samples.front().is_some_and(|sample| {
            now_ms.saturating_sub(sample.recorded_at_ms) > LIVE_USAGE_WINDOW_MS
        }) {
            self.usage_rate_samples.pop_front();
        }
        cost
    }

    pub fn rolling_usage_cost(&self, now_ms: u128, window_ms: u128) -> CostEstimate {
        let mut cost = CostEstimate::default();
        for sample in self
            .usage_rate_samples
            .iter()
            .filter(|sample| now_ms.saturating_sub(sample.recorded_at_ms) <= window_ms)
        {
            cost.merge(sample.cost);
        }
        cost
    }

    pub fn rolling_usage_totals(&self, now_ms: u128, window_ms: u128) -> UsageTotals {
        let mut totals = UsageTotals::default();
        for sample in self
            .usage_rate_samples
            .iter()
            .filter(|sample| now_ms.saturating_sub(sample.recorded_at_ms) <= window_ms)
        {
            totals.accumulate(sample.tool_input_tokens, sample.tool_output_tokens, 1);
        }
        totals
    }

    pub fn connected_chat_count(&self) -> usize {
        self.connected_chat_ids.len()
    }

    /// Fold one tool-call outcome into the streak telemetry. An identical 504
    /// class grows the streak; a different class restarts it at one; any
    /// other outcome (success, non-504 failure) clears the tool's entry.
    pub fn record_tool_call_outcome(
        &mut self,
        tool: &str,
        gateway_timeout_reason: Option<&'static str>,
    ) {
        match gateway_timeout_reason {
            Some(reason) => match self.tool_timeout_streaks.get_mut(tool) {
                Some(streak) if streak.reason == reason => streak.count += 1,
                _ => {
                    self.tool_timeout_streaks.insert(
                        tool.to_string(),
                        ToolTimeoutStreak {
                            tool: tool.to_string(),
                            reason,
                            count: 1,
                        },
                    );
                }
            },
            None => {
                self.tool_timeout_streaks.remove(tool);
            }
        }
    }

    /// The longest live consecutive-identical-504 streak, shown once it
    /// exceeds a single failure. Ties resolve to the lexically first tool so
    /// the dashboard stays deterministic.
    pub fn worst_tool_timeout_streak(&self) -> Option<&ToolTimeoutStreak> {
        self.tool_timeout_streaks
            .values()
            .filter(|streak| streak.count > 1)
            .max_by(|a, b| a.count.cmp(&b.count).then_with(|| b.tool.cmp(&a.tool)))
    }

    pub fn apply_server_ui_event(&mut self, event: ServerUiEvent) {
        match event {
            ServerUiEvent::IncrementRequestCount => {
                self.request_count = self.request_count.saturating_add(1);
                self.total_request_count = self.total_request_count.saturating_add(1);
                let day_key = local_usage_day_key(local_now());
                let today = self.daily_request_counts.entry(day_key).or_default();
                *today = today.saturating_add(1);
                self.schedule_usage_persistence();
            }
            ServerUiEvent::RecordToolCallOutcome {
                tool,
                gateway_timeout_reason,
            } => {
                self.record_tool_call_outcome(&tool, gateway_timeout_reason);
            }
            ServerUiEvent::RecordBootstrapDiscoverResponse { flow_id, success } => {
                self.record_bootstrap_discover_response(&flow_id, success);
            }
            ServerUiEvent::RecordBootstrapToolsListResponse {
                flow_id,
                success,
                widgets,
            } => {
                self.record_bootstrap_tools_list_response(&flow_id, success, widgets);
            }
            ServerUiEvent::RecordBootstrapWidgetReadResponse {
                flow_id,
                tool_name,
                success,
            } => {
                self.record_bootstrap_widget_read_response(&flow_id, &tool_name, success);
            }
            ServerUiEvent::RecordTurnUsage {
                flow_id,
                tool_input_tokens,
                tool_output_tokens,
                cost,
            } => {
                self.record_flow_turn_usage(&flow_id, tool_input_tokens, tool_output_tokens, cost);
            }
            ServerUiEvent::Log { level, message } => {
                self.log(level, message);
            }
        }
    }
}

impl AppState {
    pub fn set_remote_connected(&mut self, connected: bool) {
        self.remote_connected = connected;
        if connected {
            self.last_remote_activity_ms = Some(now_unix_millis());
        } else {
            self.last_remote_activity_ms = None;
            self.connected_chat_ids.clear();
        }
    }

    pub fn record_flow(&mut self, flow_id: &str, events: &[String], direction: FlowDirection) {
        if events.is_empty() {
            return;
        }
        let now_ms = now_unix_millis();
        self.last_remote_activity_ms = Some(now_ms);
        self.remote_connected = true;
        self.connected_chat_ids.insert(flow_id.to_string());
        let step_ms = derive_flow_step_ms();
        let starts_bootstrap_status = events_start_bootstrap_status(events);
        let only_bootstrap_status_events = events_are_bootstrap_status_events(events);
        let starts_tool_call = direction == FlowDirection::Forward
            && events.iter().any(|event| event.starts_with("tools/call:"));
        if starts_tool_call {
            self.last_tool_call_ms = Some(now_ms);
        }

        if let Some(idx) = self.flows.iter().position(|flow| flow.flow_id == flow_id) {
            let mut flow = self.flows.remove(idx);
            if starts_tool_call {
                flow.turn_usage = None;
                flow.turn_cost = None;
            }
            if starts_bootstrap_status {
                if !flow.bootstrap_status_active {
                    let progress = FlowBootstrapProgress::default();
                    self.flow_bootstrap_progress
                        .insert(flow_id.to_string(), progress.clone());
                    flow.bootstrap_progress = progress;
                }
                flow.bootstrap_status_active = true;
            } else if flow.bootstrap_status_active && !only_bootstrap_status_events {
                flow.bootstrap_status_active = false;
                flow.bootstrap_status_close_deadline_ms = None;
            }
            flow.events.extend(events.iter().cloned());
            if flow.events.len() > 12 {
                let drop_n = flow.events.len() - 12;
                flow.events.drain(0..drop_n);
            }
            flow.bootstrap_progress = self
                .flow_bootstrap_progress
                .get(flow_id)
                .cloned()
                .unwrap_or_default();
            flow.closing_started_ms = None;
            flow.closing_step_ms = 0;
            flow.bootstrap_status_close_deadline_ms = None;
            flow.last_direction = direction;
            enqueue_flow_segment(&mut flow.anim_queue, direction, now_ms, step_ms);
            self.flows.insert(0, flow);
            return;
        }

        let bootstrap_progress = self
            .flow_bootstrap_progress
            .entry(flow_id.to_string())
            .or_default()
            .clone();
        let mut trimmed = events.to_vec();
        if trimmed.len() > 12 {
            trimmed = trimmed[trimmed.len() - 12..].to_vec();
        }
        self.flows.insert(
            0,
            FlowLane {
                flow_id: flow_id.to_string(),
                short_id: short_flow_id(flow_id),
                events: trimmed,
                turn_usage: None,
                turn_cost: None,
                bootstrap_status_active: starts_bootstrap_status,
                bootstrap_progress,
                bootstrap_status_close_deadline_ms: None,
                anim_queue: VecDeque::new(),
                last_direction: direction,
                closing_started_ms: None,
                closing_step_ms: 0,
            },
        );
        if let Some(flow) = self.flows.first_mut() {
            enqueue_flow_segment(&mut flow.anim_queue, direction, now_ms, step_ms);
        }
    }

    fn sync_flow_bootstrap_progress(&mut self, flow_id: &str) {
        let Some(progress) = self.flow_bootstrap_progress.get(flow_id).cloned() else {
            return;
        };
        if let Some(flow) = self.flows.iter_mut().find(|flow| flow.flow_id == flow_id) {
            flow.bootstrap_progress = progress;
        }
    }

    pub fn record_bootstrap_discover_response(&mut self, flow_id: &str, success: bool) {
        if !success {
            return;
        }
        self.flow_bootstrap_progress
            .entry(flow_id.to_string())
            .or_default()
            .discover_complete = true;
        self.sync_flow_bootstrap_progress(flow_id);
    }

    pub fn record_bootstrap_tools_list_response(
        &mut self,
        flow_id: &str,
        success: bool,
        widgets: Vec<FlowBootstrapWidget>,
    ) {
        if !success {
            return;
        }
        let mut seen_tool_names = HashSet::new();
        let widgets = widgets
            .into_iter()
            .filter(|widget| seen_tool_names.insert(widget.tool_name.clone()))
            .collect();
        let progress = self
            .flow_bootstrap_progress
            .entry(flow_id.to_string())
            .or_default();
        progress.tools_list_complete = true;
        progress.expected_widgets = widgets;
        progress
            .loaded_widget_tool_names
            .retain(|tool_name| seen_tool_names.contains(tool_name));
        self.sync_flow_bootstrap_progress(flow_id);
    }

    pub fn record_bootstrap_widget_read_response(
        &mut self,
        flow_id: &str,
        tool_name: &str,
        success: bool,
    ) {
        if !success {
            return;
        }
        self.flow_bootstrap_progress
            .entry(flow_id.to_string())
            .or_default()
            .loaded_widget_tool_names
            .insert(tool_name.to_string());
        self.sync_flow_bootstrap_progress(flow_id);
    }

    pub fn record_flow_turn_usage(
        &mut self,
        flow_id: &str,
        tool_input_tokens: u64,
        tool_output_tokens: u64,
        cost: CostEstimate,
    ) {
        let Some(flow) = self.flows.iter_mut().find(|flow| flow.flow_id == flow_id) else {
            // UI events are best-effort. A saturated bounded channel may drop
            // the flow event while a later usage event still arrives.
            return;
        };
        let mut usage = UsageTotals::default();
        usage.accumulate(tool_input_tokens, tool_output_tokens, 1);
        flow.turn_usage = Some(usage);
        flow.turn_cost = Some(cost);
    }

    /// What the server holds for these flows right now (project, reported
    /// model), read from the authoritative store in one pass. Flows without a
    /// live context are absent.
    pub(crate) fn session_views(
        &self,
        flow_ids: &[&str],
    ) -> HashMap<String, crate::session_context::SessionView> {
        self.session_contexts.snapshot_for_flows(flow_ids)
    }

    pub fn begin_flow_close(&mut self, flow_id: &str) {
        let now_ms = now_unix_millis();
        self.connected_chat_ids.remove(flow_id);
        self.flow_bootstrap_progress.remove(flow_id);
        if let Some(flow) = self.flows.iter_mut().find(|flow| flow.flow_id == flow_id) {
            if flow.closing_started_ms.is_none() {
                flow.closing_started_ms = Some(now_ms);
                flow.closing_step_ms = flow
                    .anim_queue
                    .back()
                    .map(|seg| seg.step_ms.max(1))
                    .unwrap_or_else(derive_flow_step_ms);
                flow.anim_queue.clear();
                flow.bootstrap_status_active = false;
                flow.bootstrap_status_close_deadline_ms = None;
            }
        }
    }

    pub fn prune_closed_flows(&mut self) {
        let now_ms = now_unix_millis();

        for flow in &mut self.flows {
            prune_finished_segments(&mut flow.anim_queue, now_ms);
            if !flow.bootstrap_status_active {
                flow.bootstrap_status_close_deadline_ms = None;
                continue;
            }
            let bootstrap_complete = flow.bootstrap_progress.is_complete();
            if flow.closing_started_ms.is_none() && bootstrap_complete {
                if flow.anim_queue.is_empty() {
                    match flow.bootstrap_status_close_deadline_ms {
                        Some(deadline) if now_ms >= deadline => {
                            flow.bootstrap_status_active = false;
                            flow.bootstrap_status_close_deadline_ms = None;
                        }
                        Some(_) => {}
                        None => {
                            flow.bootstrap_status_close_deadline_ms =
                                Some(now_ms + FLOW_BOOTSTRAP_STATUS_CLOSE_DELAY_MS);
                        }
                    }
                } else {
                    flow.bootstrap_status_close_deadline_ms = None;
                }
            } else {
                flow.bootstrap_status_close_deadline_ms = None;
            }
        }
        self.flows.retain(|flow| {
            let Some(closing_started_ms) = flow.closing_started_ms else {
                return true;
            };
            let step_ms = flow.closing_step_ms.max(1) as u128;
            let ttl_ms = (FLOW_LINK_CELLS * FLOW_CLOSE_PRUNE_MULTIPLIER) as u128 * step_ms;
            now_ms.saturating_sub(closing_started_ms) < ttl_ms
        });
    }
}

fn generate_mcp_slug() -> String {
    let random = Uuid::new_v4();
    URL_SAFE_NO_PAD.encode(&random.as_bytes()[..12])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage_pricing::FALLBACK_USAGE_BUCKET;

    const LEGACY_CONFIG_FIXTURE: &str = include_str!("../tests/fixtures/legacy_config.toml");

    fn test_app(name: &str) -> (AppState, PathBuf, PathBuf) {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let workspace = std::env::temp_dir().join(format!("{name}-{unique}"));
        std::fs::create_dir_all(&workspace).expect("create temp workspace");
        let config_path = workspace.join(APP_CONFIG_FILE_NAME);
        let app = AppState::from_config_path(
            8787,
            workspace.to_string_lossy().into_owned(),
            config_path.clone(),
        )
        .expect("create app state");
        (app, workspace, config_path)
    }

    #[test]
    fn log_time_uses_the_datetime_offset() {
        let local = OffsetDateTime::from_unix_timestamp(0)
            .expect("unix epoch")
            .to_offset(UtcOffset::from_hms(9, 0, 0).expect("UTC+09"));
        assert_eq!(format_hms(local), "09:00:00");
    }

    #[test]
    fn log_ids_stay_stable_when_old_entries_are_evicted() {
        let (mut app, workspace, config_path) = test_app("catdesk-log-id-buffer");

        for index in 0..501 {
            app.log("INFO", format!("entry-{index}"));
        }

        assert_eq!(app.logs.len(), 500);
        assert_eq!(app.logs.first().map(|entry| entry.id), Some(1));
        assert_eq!(app.logs.last().map(|entry| entry.id), Some(500));
        assert!(
            app.logs
                .windows(2)
                .all(|pair| pair[0].id.saturating_add(1) == pair[1].id)
        );

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn log_timestamps_use_local_time_of_day() {
        let (mut app, workspace, config_path) = test_app("catdesk-log-local-time");

        app.log("INFO", "timestamp check".to_string());

        let entry = app.logs.last().expect("log entry");
        let mut parts = entry.time.split(':');
        let h = parts
            .next()
            .and_then(|p| p.parse::<u64>().ok())
            .expect("hour");
        let m = parts
            .next()
            .and_then(|p| p.parse::<u64>().ok())
            .expect("minute");
        let s = parts
            .next()
            .and_then(|p| p.parse::<u64>().ok())
            .expect("second");
        assert!(
            parts.next().is_none(),
            "expected HH:MM:SS, got {}",
            entry.time
        );

        let now =
            time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
        let local_secs =
            u64::from(now.hour()) * 3600 + u64::from(now.minute()) * 60 + u64::from(now.second());
        let entry_secs = h * 3600 + m * 60 + s;
        let delta = (local_secs + 86400 - entry_secs) % 86400;
        assert!(
            delta <= 5,
            "log time {} is {}s off local time-of-day",
            entry.time,
            delta
        );

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn tests_use_isolated_home_directory() {
        let test_home = user_home_dir().expect("resolve test home");
        let process_home = std::env::var_os("HOME").map(PathBuf::from);

        assert!(test_home.starts_with(std::env::temp_dir()));
        assert_ne!(Some(test_home), process_home);
    }

    #[test]
    fn new_user_starts_on_current_connector_revision_without_refresh() {
        let (app, workspace, config_path) = test_app("catdesk-new-user-connector-revision");

        assert!(!app.is_returning_user);
        assert!(!app.chatgpt_connector_refresh_required);
        assert_eq!(
            app.chatgpt_connector_revision,
            Some(CURRENT_CHATGPT_CONNECTOR_REVISION)
        );

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn returning_user_without_connector_revision_requires_refresh_until_acknowledged() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let workspace = std::env::temp_dir().join(format!(
            "catdesk-returning-user-connector-revision-{unique}"
        ));
        std::fs::create_dir_all(&workspace).expect("create temp workspace");
        let config_path = workspace.join(APP_CONFIG_FILE_NAME);
        AppConfig {
            mcp_slug: Some("existing-secret-slug".into()),
            ngrok_domain: Some("catdesk-example.ngrok.app".into()),
            ..AppConfig::default()
        }
        .save_to_path(&config_path)
        .expect("save old config");

        let mut app = AppState::from_config_path(
            8787,
            workspace.to_string_lossy().into_owned(),
            config_path.clone(),
        )
        .expect("load returning user");
        assert!(app.is_returning_user);
        assert!(app.chatgpt_connector_refresh_required);
        assert_eq!(app.chatgpt_connector_revision, None);

        app.persist_state().expect("persist pending refresh state");
        let pending = AppConfig::load_from_path(&config_path).expect("load pending config");
        assert_eq!(pending.chatgpt_connector_revision, None);
        assert_eq!(
            pending.last_started_version.as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );

        app.acknowledge_chatgpt_connector_refresh();
        app.persist_state().expect("persist acknowledged refresh");
        assert!(!app.chatgpt_connector_refresh_required);
        let acknowledged =
            AppConfig::load_from_path(&config_path).expect("load acknowledged config");
        assert_eq!(
            acknowledged.chatgpt_connector_revision,
            Some(CURRENT_CHATGPT_CONNECTOR_REVISION)
        );

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn returning_user_on_current_connector_revision_does_not_require_refresh() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let workspace =
            std::env::temp_dir().join(format!("catdesk-current-connector-revision-{unique}"));
        std::fs::create_dir_all(&workspace).expect("create temp workspace");
        let config_path = workspace.join(APP_CONFIG_FILE_NAME);
        AppConfig {
            mcp_slug: Some("existing-secret-slug".into()),
            ngrok_domain: Some("catdesk-example.ngrok.app".into()),
            chatgpt_connector_revision: Some(CURRENT_CHATGPT_CONNECTOR_REVISION),
            ..AppConfig::default()
        }
        .save_to_path(&config_path)
        .expect("save current config");

        let app = AppState::from_config_path(
            8787,
            workspace.to_string_lossy().into_owned(),
            config_path.clone(),
        )
        .expect("load returning user");
        assert!(app.is_returning_user);
        assert!(!app.chatgpt_connector_refresh_required);
        assert_eq!(
            app.chatgpt_connector_revision,
            Some(CURRENT_CHATGPT_CONNECTOR_REVISION)
        );

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn app_state_loads_persisted_config_file() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let workspace = std::env::temp_dir().join(format!("catdesk-config-load-{unique}"));
        std::fs::create_dir_all(&workspace).expect("create temp workspace");
        let config_path = workspace.join(APP_CONFIG_FILE_NAME);
        assert!(
            LEGACY_CONFIG_FIXTURE.contains("theme = \"retired\""),
            "the fixture keeps a retired theme key"
        );
        std::fs::write(&config_path, LEGACY_CONFIG_FIXTURE).expect("write legacy config fixture");

        let app = AppState::from_config_path(
            8787,
            workspace.to_string_lossy().into_owned(),
            config_path.clone(),
        )
        .expect("load app state");

        assert!(matches!(app.mode, Mode::Browser));
        assert!(matches!(app.tool_mode, ToolMode::MultiTools));
        assert!(matches!(app.show_detail_mode, ShowDetailMode::Collapsed));
        assert!(app.set_catdesk_as_co_author);
        assert!(!app.handoff_enabled);
        assert!(
            app.effective_sandbox_enabled(),
            "a config without sandboxEnabled keeps the sandbox on"
        );
        assert_eq!(
            app.partner_binagotchy_seed.as_deref(),
            Some("00000000000000ff")
        );
        let all_time_usage = app.all_time_usage_totals();
        assert_eq!(all_time_usage.tool_input_tokens, 120);
        assert_eq!(all_time_usage.tool_output_tokens, 34);
        assert_eq!(all_time_usage.total_tokens, 154);
        assert_eq!(all_time_usage.tool_call_count, 7);
        assert_eq!(app.session_usage_totals, UsageTotals::default());

        let migrated = std::fs::read_to_string(&config_path).expect("read migrated config");
        assert!(!migrated.contains("[usageTotals]"));
        let migrated_config: toml::Value = toml::from_str(&migrated).unwrap();
        assert!(
            migrated_config.get("theme").is_none(),
            "the retired theme key is dropped on the next save"
        );
        assert!(migrated.contains("[usageByModel.\"through-gpt-5.6\"]"));
        assert!(migrated.contains("toolInputTokens = 120"));
        assert!(migrated.contains("toolOutputTokens = 34"));

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir(workspace);
    }

    #[test]
    fn app_config_rejects_legacy_and_new_usage_formats_together() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let workspace =
            std::env::temp_dir().join(format!("catdesk-config-usage-conflict-{unique}"));
        std::fs::create_dir_all(&workspace).expect("create temp workspace");
        let config_path = workspace.join(APP_CONFIG_FILE_NAME);
        std::fs::write(
            &config_path,
            r#"mode = "both"
toolMode = "multiTools"

[usageTotals]
inputTokens = 1
outputTokens = 2
totalTokens = 3
toolCallCount = 1

[usageByModel."through-gpt-5.6"]
toolInputTokens = 1
toolOutputTokens = 2
totalTokens = 3
toolCallCount = 1
"#,
        )
        .expect("write conflicting config");

        let error = match AppConfig::load_from_path(&config_path) {
            Ok(_) => panic!("expected usage migration conflict"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("both legacy usageTotals and usageByModel")
        );

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir(workspace);
    }

    #[test]
    fn serialized_config_updates_preserve_independent_fields() {
        use std::sync::{Arc as StdArc, Barrier};

        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let workspace = std::env::temp_dir().join(format!("catdesk-config-race-{unique}"));
        std::fs::create_dir_all(&workspace).expect("create temp config dir");
        let config_path = workspace.join(APP_CONFIG_FILE_NAME);
        AppConfig::default()
            .save_to_path(&config_path)
            .expect("seed config");
        let barrier = StdArc::new(Barrier::new(3));

        let first_path = config_path.clone();
        let first_barrier = barrier.clone();
        let first = std::thread::spawn(move || {
            first_barrier.wait();
            update_app_config_at_path(&first_path, |config| {
                config.agents_path_mode = AgentsPathMode::Codex;
            })
        });
        let second_path = config_path.clone();
        let second_barrier = barrier.clone();
        let second = std::thread::spawn(move || {
            second_barrier.wait();
            update_app_config_at_path(&second_path, |config| {
                config.token_stats_layout = TokenStatsLayout::Bottom;
            })
        });
        barrier.wait();
        first
            .join()
            .expect("join first update")
            .expect("first update");
        second
            .join()
            .expect("join second update")
            .expect("second update");

        let saved = AppConfig::load_from_path(&config_path).expect("load config");
        assert!(matches!(saved.agents_path_mode, AgentsPathMode::Codex));
        assert!(matches!(saved.token_stats_layout, TokenStatsLayout::Bottom));
        let leftovers = std::fs::read_dir(&workspace)
            .expect("read config dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.path() != config_path)
            .collect::<Vec<_>>();
        assert!(
            leftovers.is_empty(),
            "temporary config files leaked: {leftovers:?}"
        );

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn total_request_count_persists_across_sessions() {
        let (mut app, workspace, config_path) = test_app("catdesk-total-requests");
        for _ in 0..3 {
            app.apply_server_ui_event(ServerUiEvent::IncrementRequestCount);
        }
        assert_eq!(app.request_count, 3);
        assert_eq!(app.total_request_count, 3);
        assert_eq!(app.today_request_count(), 3);
        assert_eq!(app.tracked_request_day_count(), 1);
        drop(app);

        let reloaded = AppState::from_config_path(
            8787,
            workspace.to_string_lossy().into_owned(),
            config_path.clone(),
        )
        .expect("reload request totals");
        assert_eq!(reloaded.request_count, 0);
        assert_eq!(reloaded.total_request_count, 3);
        assert_eq!(
            reloaded.today_request_count(),
            3,
            "per-day request counts must survive a restart"
        );
        drop(reloaded);

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn persist_state_writes_single_config_file() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let workspace = std::env::temp_dir().join(format!("catdesk-config-save-{unique}"));
        std::fs::create_dir_all(&workspace).expect("create temp workspace");
        let config_path = workspace.join(APP_CONFIG_FILE_NAME);

        let mut app = AppState::from_config_path(
            8787,
            workspace.to_string_lossy().into_owned(),
            config_path.clone(),
        )
        .expect("create app state");
        app.mode = Mode::Computer;
        app.tool_mode = ToolMode::ReadOnly;
        app.handoff_enabled = true;
        app.usage_by_model
            .entry(FALLBACK_USAGE_BUCKET.to_string())
            .or_default()
            .accumulate(12, 8, 3);
        app.session_usage_totals.accumulate(100, 200, 1);
        app.persist_state().expect("persist state");

        let saved = AppConfig::load_from_path(&config_path).expect("load config file");
        assert!(matches!(saved.mode, Mode::Computer));
        assert!(matches!(saved.tool_mode, ToolMode::ReadOnly));
        assert!(saved.handoff_enabled);
        let saved_usage = saved
            .usage_by_model
            .get(FALLBACK_USAGE_BUCKET)
            .expect("saved current usage bucket");
        assert_eq!(saved_usage.tool_input_tokens, 12);
        assert_eq!(saved_usage.tool_output_tokens, 8);
        assert_eq!(saved_usage.total_tokens, 20);
        assert_eq!(saved_usage.tool_call_count, 3);

        let reloaded = AppState::from_config_path(
            8787,
            workspace.to_string_lossy().into_owned(),
            config_path.clone(),
        )
        .expect("reload app state");
        assert_eq!(reloaded.all_time_usage_totals().total_tokens, 20);
        assert!(reloaded.handoff_enabled);
        assert_eq!(reloaded.session_usage_totals, UsageTotals::default());

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir(workspace);
    }

    #[test]
    fn persist_state_keeps_the_sandbox_setting_that_is_on_disk() {
        let workspace =
            std::env::temp_dir().join(format!("catdesk-config-sandbox-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).expect("create temp workspace");
        let config_path = workspace.join(APP_CONFIG_FILE_NAME);
        let mut app = AppState::from_config_path(
            8787,
            workspace.to_string_lossy().into_owned(),
            config_path.clone(),
        )
        .expect("create app state");
        assert!(app.effective_sandbox_enabled());

        // The setting changes on disk while this AppState stays alive; an
        // unrelated save must neither re-enable nor re-disable it.
        for enabled in [false, true, false] {
            update_app_config_at_path(&config_path, |config| config.sandbox_enabled = enabled)
                .expect("change sandbox on disk");
            app.ui_language = if enabled {
                UiLanguage::TraditionalChinese
            } else {
                UiLanguage::English
            };
            app.persist_state().expect("persist unrelated state");
            assert_eq!(sandbox_enabled_at(&config_path), enabled);
            assert_eq!(app.effective_sandbox_enabled(), enabled);
        }

        app.save_sandbox_enabled(true).expect("save sandbox only");
        let saved = AppConfig::load_from_path(&config_path).expect("load config");
        assert!(saved.sandbox_enabled);
        assert_eq!(
            saved.ui_language,
            UiLanguage::English,
            "other keys stay as they were on disk"
        );

        let _ = std::fs::remove_dir_all(workspace);
    }

    fn temp_app_state(tag: &str) -> (AppState, PathBuf, PathBuf) {
        let workspace =
            std::env::temp_dir().join(format!("catdesk-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).expect("create temp workspace");
        let config_path = workspace.join(APP_CONFIG_FILE_NAME);
        let app = AppState::from_config_path(
            8787,
            workspace.to_string_lossy().into_owned(),
            config_path.clone(),
        )
        .expect("create app state");
        (app, workspace, config_path)
    }

    #[test]
    fn dashboard_layout_round_trips_and_is_absent_when_none() {
        let (app, workspace, config_path) = temp_app_state("dashboard-layout");
        app.persist_state().expect("persist default state");
        let raw = std::fs::read_to_string(&config_path).expect("read config");
        assert!(!raw.contains("dashboardLayout"), "{raw}");
        assert_eq!(app.saved_dashboard_layout(), None);

        for layout in [
            DashboardPreference::Tiled(crate::tui::layout::DashboardLayout::stacked()),
            DashboardPreference::classic_from_height(30, 19).expect("classic layout"),
        ] {
            app.save_dashboard_layout(Some(layout.clone()))
                .expect("save layout");
            let raw = std::fs::read_to_string(&config_path).expect("read config");
            assert!(raw.contains("dashboardLayout"), "{raw}");
            assert_eq!(app.saved_dashboard_layout(), Some(layout.clone()));
            let loaded = AppConfig::load_from_path(&config_path).expect("load config");
            assert_eq!(loaded.dashboard_layout, Some(layout));
        }

        app.save_dashboard_layout(None).expect("clear layout");
        let raw = std::fs::read_to_string(&config_path).expect("read config");
        assert!(!raw.contains("dashboardLayout"), "{raw}");
        assert_eq!(app.saved_dashboard_layout(), None);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn malformed_dashboard_layout_reads_as_absent_without_failing_the_config() {
        let (_app, workspace, config_path) = temp_app_state("dashboard-invalid-load");
        let malformed = [
            "[dashboardLayout]\nstatusRatio = 0",
            "[dashboardLayout]\nstatusRatio = 70000",
            "[dashboardLayout]\nstatusRatio = -5",
            "[dashboardLayout]\nstatusRatio = \"wide\"",
            "[dashboardLayout]\nmascotRatio = 99999999999",
            "[dashboardLayout]\nnothing = true",
            "[dashboardLayout]\nmascotRatio = 4000\n[dashboardLayout.root]\ntype = \"bogus\"",
            "[dashboardLayout]\nroot = 5",
            "dashboardLayout = 7",
            "dashboardLayout = \"garbage\"",
            "dashboardLayout = [1, 2]",
        ];
        for fragment in malformed {
            let mut config = AppConfig::default();
            config.ui_language = UiLanguage::TraditionalChinese;
            config.mcp_slug = Some("keepme".to_string());
            config.save_to_path(&config_path).expect("write config");
            // Top-level keys must precede any table, so put the fragment first
            // for scalar forms and last for tables.
            let base = std::fs::read_to_string(&config_path).expect("read config");
            let text = if fragment.starts_with('[') {
                format!("{base}\n{fragment}\n")
            } else {
                format!("{fragment}\n{base}")
            };
            std::fs::write(&config_path, text).expect("write malformed layout");
            let loaded = AppConfig::load_from_path(&config_path)
                .unwrap_or_else(|error| panic!("{fragment}: {error}"));
            assert_eq!(loaded.dashboard_layout, None, "{fragment}");
            assert_eq!(loaded.ui_language, UiLanguage::TraditionalChinese);
            assert_eq!(loaded.mcp_slug.as_deref(), Some("keepme"));
            // The app still starts on this config.
            AppState::from_config_path(
                8787,
                workspace.to_string_lossy().into_owned(),
                config_path.clone(),
            )
            .unwrap_or_else(|error| panic!("{fragment}: {error}"));
        }

        AppConfig::default()
            .save_to_path(&config_path)
            .expect("reset config");
        let text = format!(
            "{}\n[dashboardLayout]\nstatusRatio = 6333\n",
            std::fs::read_to_string(&config_path).expect("read config")
        );
        std::fs::write(&config_path, text).expect("write valid layout");
        let loaded = AppConfig::load_from_path(&config_path).expect("load config");
        assert!(loaded.dashboard_layout.is_some());
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn malformed_unrelated_keys_still_fail_the_config_load() {
        let (_app, workspace, config_path) = temp_app_state("dashboard-unrelated-error");
        AppConfig::default()
            .save_to_path(&config_path)
            .expect("write config");
        let text = std::fs::read_to_string(&config_path).expect("read config");
        std::fs::write(
            &config_path,
            format!("totalRequestCount = \"many\"\n{text}"),
        )
        .expect("write config");
        assert!(AppConfig::load_from_path(&config_path).is_err());
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn invalid_dashboard_layout_is_rejected_on_save() {
        let (app, workspace, config_path) = temp_app_state("dashboard-invalid-save");
        let good = DashboardPreference::classic_from_height(30, 19).expect("classic layout");
        app.save_dashboard_layout(Some(good.clone()))
            .expect("save valid layout");
        let before = std::fs::read_to_string(&config_path).expect("read config");

        let bad = DashboardPreference::Classic {
            status_ratio: Some(0),
            mascot_ratio: None,
            mascot_hidden: false,
        };
        let error = app
            .save_dashboard_layout(Some(bad))
            .expect_err("invalid layout is rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(
            std::fs::read_to_string(&config_path).expect("read config"),
            before
        );
        assert_eq!(app.saved_dashboard_layout(), Some(good));
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn persist_state_keeps_the_dashboard_layout_that_is_on_disk() {
        let (mut app, workspace, config_path) = temp_app_state("dashboard-persist");
        let first = DashboardPreference::classic_from_height(30, 19).expect("classic layout");
        let second = DashboardPreference::Tiled(crate::tui::layout::DashboardLayout::stacked());

        // The layout changes on disk while this AppState stays alive; an
        // unrelated save must not overwrite it with anything from memory.
        app.save_dashboard_layout(Some(first.clone()))
            .expect("save first");
        app.ui_language = UiLanguage::English;
        app.persist_state().expect("persist unrelated state");
        assert_eq!(app.saved_dashboard_layout(), Some(first));

        app.save_dashboard_layout(Some(second.clone()))
            .expect("save second");
        app.ui_language = UiLanguage::TraditionalChinese;
        app.persist_state().expect("persist unrelated state");
        assert_eq!(app.saved_dashboard_layout(), Some(second.clone()));
        let saved = AppConfig::load_from_path(&config_path).expect("load config");
        assert_eq!(saved.ui_language, UiLanguage::TraditionalChinese);

        // And the dedicated saver leaves unrelated keys as they are on disk.
        app.save_dashboard_layout(None).expect("clear layout");
        let saved = AppConfig::load_from_path(&config_path).expect("load config");
        assert_eq!(saved.ui_language, UiLanguage::TraditionalChinese);
        assert_eq!(saved.dashboard_layout, None);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn app_config_round_trips_ngrok_authtoken() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let workspace = std::env::temp_dir().join(format!("catdesk-config-token-{unique}"));
        std::fs::create_dir_all(&workspace).expect("create temp config dir");
        let config_path = workspace.join(APP_CONFIG_FILE_NAME);

        let config = AppConfig {
            ngrok_authtoken: Some("test-token-123".into()),
            ..AppConfig::default()
        };
        config.save_to_path(&config_path).expect("save config");

        let saved = AppConfig::load_from_path(&config_path).expect("load config");
        assert_eq!(saved.ngrok_authtoken.as_deref(), Some("test-token-123"));

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir(workspace);
    }

    #[test]
    fn app_config_round_trips_agents_path_mode() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let workspace = std::env::temp_dir().join(format!("catdesk-config-agents-mode-{unique}"));
        std::fs::create_dir_all(&workspace).expect("create temp config dir");
        let config_path = workspace.join(APP_CONFIG_FILE_NAME);

        let config = AppConfig {
            agents_path_mode: AgentsPathMode::Codex,
            ..AppConfig::default()
        };
        config.save_to_path(&config_path).expect("save config");

        let saved = AppConfig::load_from_path(&config_path).expect("load config");
        assert!(matches!(saved.agents_path_mode, AgentsPathMode::Codex));

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir(workspace);
    }

    #[test]
    fn app_config_round_trips_token_stats_layout() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let workspace = std::env::temp_dir().join(format!("catdesk-config-token-layout-{unique}"));
        std::fs::create_dir_all(&workspace).expect("create temp config dir");
        let config_path = workspace.join(APP_CONFIG_FILE_NAME);

        let config = AppConfig {
            token_stats_layout: TokenStatsLayout::Bottom,
            ..AppConfig::default()
        };
        config.save_to_path(&config_path).expect("save config");

        let saved = AppConfig::load_from_path(&config_path).expect("load config");
        assert!(matches!(saved.token_stats_layout, TokenStatsLayout::Bottom));

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir(workspace);
    }

    #[test]
    fn app_config_round_trips_ui_language() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let workspace = std::env::temp_dir().join(format!("catdesk-config-ui-language-{unique}"));
        std::fs::create_dir_all(&workspace).expect("create temp config dir");
        let config_path = workspace.join(APP_CONFIG_FILE_NAME);

        let config = AppConfig {
            ui_language: UiLanguage::TraditionalChinese,
            ..AppConfig::default()
        };
        config.save_to_path(&config_path).expect("save config");

        let saved = AppConfig::load_from_path(&config_path).expect("load config");
        assert_eq!(saved.ui_language, UiLanguage::TraditionalChinese);

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir(workspace);
    }

    #[test]
    fn app_config_round_trips_show_detail_mode() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let workspace = std::env::temp_dir().join(format!("catdesk-config-show-detail-{unique}"));
        std::fs::create_dir_all(&workspace).expect("create temp config dir");
        let config_path = workspace.join(APP_CONFIG_FILE_NAME);

        let config = AppConfig {
            show_detail_mode: ShowDetailMode::Collapsed,
            ..AppConfig::default()
        };
        config.save_to_path(&config_path).expect("save config");

        let saved = AppConfig::load_from_path(&config_path).expect("load config");
        assert!(matches!(saved.show_detail_mode, ShowDetailMode::Collapsed));

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir(workspace);
    }

    #[test]
    fn app_config_round_trips_macos_terminal_profile_preference() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let workspace =
            std::env::temp_dir().join(format!("catdesk-config-terminal-profile-{unique}"));
        std::fs::create_dir_all(&workspace).expect("create temp config dir");
        let config_path = workspace.join(APP_CONFIG_FILE_NAME);

        let config = AppConfig {
            macos_terminal_profile: Some(false),
            ..AppConfig::default()
        };
        config.save_to_path(&config_path).expect("save config");

        let saved = AppConfig::load_from_path(&config_path).expect("load config");
        assert_eq!(saved.macos_terminal_profile, Some(false));

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir(workspace);
    }

    #[test]
    fn app_state_loads_partner_binagotchy_seed() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let workspace = std::env::temp_dir().join(format!("catdesk-config-partner-{unique}"));
        std::fs::create_dir_all(&workspace).expect("create temp workspace");
        let config_path = workspace.join(APP_CONFIG_FILE_NAME);

        std::fs::write(
            &config_path,
            r#"
mode = "both"
toolMode = "multiTools"
partnerBinagotchySeed = "00000000000000ff"

[usageTotals]
inputTokens = 0
outputTokens = 0
totalTokens = 0
toolCallCount = 0
"#,
        )
        .expect("write config file");

        let app = AppState::from_config_path(
            8787,
            workspace.to_string_lossy().into_owned(),
            config_path.clone(),
        )
        .expect("load app state");

        assert_eq!(
            app.partner_binagotchy_seed.as_deref(),
            Some("00000000000000ff")
        );
        assert_eq!(app.mascot_seed, 0xff);

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir(workspace);
    }

    #[test]
    fn flow_anim_lit_count_interpolates_between_endpoints() {
        let duration_ms = move_segment_duration_ms(
            FlowDirection::Forward,
            derive_flow_step_ms(),
            0,
            FLOW_ANIM_CELLS,
        );
        let seg = FlowAnimSegment {
            kind: FlowAnimKind::Move,
            direction: FlowDirection::Forward,
            started_ms: 100,
            ends_ms: 100 + duration_ms,
            step_ms: derive_flow_step_ms(),
            start_cells: 0,
            end_cells: FLOW_ANIM_CELLS,
        };

        assert_eq!(flow_anim_lit_count(seg, 100), 0);
        assert!(flow_anim_lit_count(seg, 100 + duration_ms / 2) > 0);
        assert!(flow_anim_lit_count(seg, 100 + duration_ms / 2) < FLOW_ANIM_CELLS);
        assert_eq!(flow_anim_lit_count(seg, 100 + duration_ms), FLOW_ANIM_CELLS);
    }

    #[test]
    fn backward_move_uses_longer_duration() {
        let forward = move_segment_duration_ms(
            FlowDirection::Forward,
            derive_flow_step_ms(),
            0,
            FLOW_ANIM_CELLS,
        );
        let backward = move_segment_duration_ms(
            FlowDirection::Backward,
            derive_flow_step_ms(),
            0,
            FLOW_ANIM_CELLS,
        );

        assert_eq!(forward, FLOW_FORWARD_ANIMATION_DURATION_MS as u128);
        assert_eq!(backward, FLOW_BACKWARD_ANIMATION_DURATION_MS as u128);
    }

    #[test]
    fn enqueue_flow_segment_preempts_inflight_move() {
        let mut queue = VecDeque::new();
        let step_ms = derive_flow_step_ms();
        enqueue_flow_segment(&mut queue, FlowDirection::Forward, 0, step_ms);
        assert_eq!(queue.len(), 1);

        enqueue_flow_segment(&mut queue, FlowDirection::Backward, 40, step_ms);
        assert_eq!(queue.len(), 2);
        assert!(matches!(queue[0].kind, FlowAnimKind::Turn));
        assert!(queue[0].direction == FlowDirection::Forward);
        assert!(queue[0].start_cells > 0);
        assert_eq!(queue[0].end_cells, 0);
        assert!(matches!(queue[1].kind, FlowAnimKind::Move));
        assert!(queue[1].direction == FlowDirection::Backward);
        assert_eq!(queue[1].start_cells, 0);
        assert_eq!(queue[1].end_cells, FLOW_ANIM_CELLS);
    }

    #[test]
    fn record_flow_tool_call_does_not_activate_bootstrap_status() {
        let (mut app, workspace, config_path) = test_app("catdesk-flow-tool-call");

        app.record_flow(
            "stateless",
            &["tools/call:run_command".to_string()],
            FlowDirection::Forward,
        );

        let flow = app.flows.first().expect("missing flow");
        assert!(!flow.bootstrap_status_active);
        assert_eq!(flow.bootstrap_progress, FlowBootstrapProgress::default());

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn record_flow_tool_call_tracks_last_tool_call_time() {
        let (mut app, workspace, config_path) = test_app("catdesk-last-tool-call");

        assert!(app.last_tool_call_ms.is_none());
        app.record_flow(
            "stateless",
            &["tools/call:read".to_string()],
            FlowDirection::Forward,
        );
        let observed = app
            .last_tool_call_ms
            .expect("tool call must set the marker");

        // Non-tool events must not move the marker.
        app.record_flow(
            "stateless",
            &["assistant:message".to_string()],
            FlowDirection::Backward,
        );
        assert_eq!(app.last_tool_call_ms, Some(observed));

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn dropped_flow_event_does_not_make_later_usage_event_panic() {
        let (mut app, workspace, config_path) = test_app("catdesk-flow-dropped-usage");

        app.apply_server_ui_event(ServerUiEvent::RecordTurnUsage {
            flow_id: "dropped-flow".to_string(),
            tool_input_tokens: 123,
            tool_output_tokens: 45,
            cost: CostEstimate::default(),
        });

        assert!(app.flows.is_empty());
        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn flow_turn_usage_tracks_latest_call_and_clears_on_next_call() {
        let (mut app, workspace, config_path) = test_app("catdesk-flow-turn-usage");

        app.record_flow(
            "stateless",
            &["tools/call:read".to_string()],
            FlowDirection::Forward,
        );
        let cost = CostEstimate::for_tool_call("model:gpt-6.2-astra", 123, 45);
        app.record_flow_turn_usage("stateless", 123, 45, cost);

        let usage = app
            .flows
            .first()
            .and_then(|flow| flow.turn_usage.as_ref())
            .expect("missing turn usage");
        assert_eq!(usage.tool_input_tokens, 123);
        assert_eq!(usage.tool_output_tokens, 45);
        assert_eq!(usage.total_tokens, 168);
        assert_eq!(usage.tool_call_count, 1);
        assert_eq!(app.flows.first().unwrap().turn_cost, Some(cost));
        assert!(cost.priced_usd > 0.0 && cost.unpriced_tokens == 0);

        app.record_flow(
            "stateless",
            &["tools/call:search".to_string()],
            FlowDirection::Forward,
        );
        let flow = app.flows.first().expect("missing flow");
        assert!(flow.turn_usage.is_none());
        assert!(flow.turn_cost.is_none());

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn turn_usage_is_priced_per_bucket_and_tracked_for_session_and_rolling_window() {
        let (mut app, workspace, config_path) = test_app("catdesk-usage-cost-per-bucket");

        // gpt-6.2-astra: $8 in / $40 out per 1M; tool input is LLM output.
        let priced = app.record_turn_usage_at("model:gpt-6.2-astra", 100_000, 10_000, 1_000);
        assert!((priced.priced_usd - 4.08).abs() < 1e-9, "{priced:?}");
        assert_eq!(priced.unpriced_tokens, 0);
        let unpriced =
            app.record_turn_usage_at(crate::usage_pricing::UNPRICED_USAGE_BUCKET, 100, 20, 2_000);
        assert_eq!(unpriced.priced_usd, 0.0);
        assert_eq!(unpriced.unpriced_tokens, 120);

        assert!((app.session_usage_cost.priced_usd - 4.08).abs() < 1e-9);
        assert_eq!(app.session_usage_cost.unpriced_tokens, 120);
        let rolling = app.rolling_usage_cost(2_000, LIVE_USAGE_WINDOW_MS);
        assert_eq!(rolling, app.session_usage_cost);
        let later = app.rolling_usage_cost(1_000 + LIVE_USAGE_WINDOW_MS + 1, LIVE_USAGE_WINDOW_MS);
        assert_eq!(later.priced_usd, 0.0, "the priced sample left the window");
        assert_eq!(later.unpriced_tokens, 120);

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn project_ids_tell_same_named_roots_apart_without_exposing_paths() {
        let a = SessionProject::from_path(Path::new("/work/one/app")).expect("project");
        let b = SessionProject::from_path(Path::new("/work/two/app")).expect("project");
        assert_eq!((a.label.as_str(), b.label.as_str()), ("app", "app"));
        assert_ne!(a.id, b.id);
        // The display suffix is the low 16 bits of the 64-bit identity.
        assert_eq!(SessionProject::short_id(a.id).len(), 4);
        assert_eq!(
            SessionProject::short_id(a.id),
            format!("{:04x}", a.id & 0xffff)
        );
        assert_eq!(
            a,
            SessionProject::from_path(Path::new("/work/one/app")).unwrap()
        );
        assert_eq!(SessionProject::from_path(Path::new("/")), None);
    }

    #[test]
    fn display_labels_are_basenames_without_paths_or_home_names() {
        assert_eq!(
            project_display_label(Path::new("/work/repo/app")).as_deref(),
            Some("app")
        );
        assert_eq!(project_display_label(Path::new("/")), None);
        assert_eq!(
            workspace_display_label(Path::new("/work/repo")).as_deref(),
            Some("repo")
        );
        assert_eq!(
            workspace_display_label(Path::new("/home/example-user")),
            None
        );
        let long = format!("/w/{}", "x".repeat(200));
        assert_eq!(
            project_display_label(Path::new(&long)).map(|label| label.chars().count()),
            Some(MAX_PROJECT_LABEL_CHARS)
        );
    }

    #[test]
    fn record_turn_usage_persists_one_daily_usage_bucket() {
        let (mut app, workspace, config_path) = test_app("catdesk-daily-usage");
        app.record_turn_usage(FALLBACK_USAGE_BUCKET, 10, 2);
        app.record_turn_usage(FALLBACK_USAGE_BUCKET, 15, 3);
        app.persist_state().expect("persist daily usage");

        let saved_text = std::fs::read_to_string(&config_path).expect("read daily usage config");
        let saved: toml::Value = toml::from_str(&saved_text).expect("parse daily usage config");
        let daily = saved
            .get("dailyUsageByModel")
            .and_then(toml::Value::as_table)
            .expect("dailyUsageByModel must be persisted");
        assert_eq!(daily.len(), 1, "two calls today must share one day bucket");
        let models = daily
            .values()
            .next()
            .and_then(toml::Value::as_table)
            .expect("daily usage day must contain model buckets");
        let usage = models
            .get(FALLBACK_USAGE_BUCKET)
            .and_then(toml::Value::as_table)
            .expect("daily current-model usage must be persisted");
        assert_eq!(
            usage
                .get("toolInputTokens")
                .and_then(toml::Value::as_integer),
            Some(25)
        );
        assert_eq!(
            usage
                .get("toolOutputTokens")
                .and_then(toml::Value::as_integer),
            Some(5)
        );
        assert_eq!(
            usage.get("totalTokens").and_then(toml::Value::as_integer),
            Some(30)
        );
        assert_eq!(
            usage.get("toolCallCount").and_then(toml::Value::as_integer),
            Some(2)
        );

        drop(app);
        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn record_turn_usage_tracks_distinct_calendar_days() {
        let (mut app, workspace, config_path) = test_app("catdesk-daily-distinct-days");
        app.record_turn_usage_at_day(FALLBACK_USAGE_BUCKET, 10, 2, 1_000, "2026-09-22");
        app.record_turn_usage_at_day(FALLBACK_USAGE_BUCKET, 20, 3, 2_000, "2026-09-23");
        app.record_turn_usage_at_day(FALLBACK_USAGE_BUCKET, 5, 1, 3_000, "2026-09-23");

        assert_eq!(app.tracked_usage_day_count(), 2);
        assert_eq!(app.daily_usage_by_model.len(), 2);
        let first = app.daily_usage_by_model["2026-09-22"]
            .get(FALLBACK_USAGE_BUCKET)
            .expect("first day usage");
        assert_eq!(first.tool_input_tokens, 10);
        assert_eq!(first.tool_output_tokens, 2);
        assert_eq!(first.tool_call_count, 1);
        let second = app.daily_usage_by_model["2026-09-23"]
            .get(FALLBACK_USAGE_BUCKET)
            .expect("second day usage");
        assert_eq!(second.tool_input_tokens, 25);
        assert_eq!(second.tool_output_tokens, 4);
        assert_eq!(second.tool_call_count, 2);

        app.persist_state().expect("persist distinct daily usage");
        drop(app);
        let reloaded = AppState::from_config_path(
            8787,
            workspace.to_string_lossy().into_owned(),
            config_path.clone(),
        )
        .expect("reload distinct daily usage");
        assert_eq!(reloaded.tracked_usage_day_count(), 2);
        assert_eq!(reloaded.daily_usage_by_model.len(), 2);
        drop(reloaded);

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn reset_usage_billing_clears_all_time_and_daily_history() {
        let (mut app, workspace, config_path) = test_app("catdesk-daily-reset");
        app.record_turn_usage_at_day(FALLBACK_USAGE_BUCKET, 10, 2, 1_000, "2026-09-22");
        assert!(!app.usage_by_model.is_empty());
        assert!(!app.daily_usage_by_model.is_empty());

        app.reset_usage_billing();

        assert!(app.usage_by_model.is_empty());
        assert!(app.daily_usage_by_model.is_empty());
        assert_eq!(app.tracked_usage_day_count(), 0);

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn legacy_usage_migration_does_not_backfill_daily_history() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let workspace =
            std::env::temp_dir().join(format!("catdesk-daily-legacy-migration-{unique}"));
        std::fs::create_dir_all(&workspace).expect("create temp workspace");
        let config_path = workspace.join(APP_CONFIG_FILE_NAME);
        std::fs::write(&config_path, LEGACY_CONFIG_FIXTURE).expect("write legacy config");

        let migrated = AppConfig::load_from_path(&config_path).expect("migrate legacy config");
        assert!(
            migrated
                .usage_by_model
                .get(GPT_5_6_AND_EARLIER_USAGE_BUCKET)
                .is_some(),
            "legacy all-time usage must still migrate"
        );
        let migrated_text =
            std::fs::read_to_string(&config_path).expect("read migrated daily config");
        let migrated_value: toml::Value =
            toml::from_str(&migrated_text).expect("parse migrated daily config");
        let daily = migrated_value
            .get("dailyUsageByModel")
            .and_then(toml::Value::as_table)
            .expect("new config must carry an explicit daily usage map");
        assert!(
            daily.is_empty(),
            "legacy all-time usage must not be fabricated as today's usage"
        );

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn deferred_usage_coalesces_latest_totals_and_preserves_other_config_fields() {
        let (mut app, workspace, config_path) = test_app("catdesk-usage-coalescing");
        app.persist_state().expect("seed config");

        for _ in 0..8 {
            app.record_turn_usage(FALLBACK_USAGE_BUCKET, 10, 2);
            app.schedule_usage_persistence();
        }
        update_app_config_at_path(&config_path, |config| {
            config.agents_path_mode = AgentsPathMode::Codex;
        })
        .expect("persist independent config update");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let saved = loop {
            let saved = AppConfig::load_from_path(&config_path).expect("load coalesced config");
            if saved
                .usage_by_model
                .get(FALLBACK_USAGE_BUCKET)
                .is_some_and(|usage| usage.tool_call_count == 8)
            {
                break saved;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "deferred usage was not persisted before the test deadline",
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(matches!(saved.agents_path_mode, AgentsPathMode::Codex));
        let usage = saved
            .usage_by_model
            .get(FALLBACK_USAGE_BUCKET)
            .expect("missing deferred usage bucket after persistence deadline");
        assert_eq!(usage.tool_input_tokens, 80);
        assert_eq!(usage.tool_output_tokens, 16);
        assert_eq!(usage.tool_call_count, 8);
        assert_eq!(saved.daily_usage_by_model.len(), 1);
        let daily_usage = saved
            .daily_usage_by_model
            .values()
            .next()
            .and_then(|usage_by_model| usage_by_model.get(FALLBACK_USAGE_BUCKET))
            .expect("missing deferred daily usage bucket after persistence deadline");
        assert_eq!(daily_usage.tool_input_tokens, 80);
        assert_eq!(daily_usage.tool_output_tokens, 16);
        assert_eq!(daily_usage.tool_call_count, 8);
        drop(app);

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn full_state_persist_supersedes_older_pending_usage_snapshot() {
        let (mut app, workspace, config_path) = test_app("catdesk-usage-full-persist-ordering");
        app.record_turn_usage(FALLBACK_USAGE_BUCKET, 100, 25);
        app.schedule_usage_persistence();

        app.reset_usage_billing();
        app.persist_state().expect("persist reset usage state");
        std::thread::sleep(std::time::Duration::from_millis(80));

        let saved =
            AppConfig::load_from_path(&config_path).expect("reload config after deferred writer");
        assert!(
            saved.usage_by_model.is_empty(),
            "an older deferred usage snapshot must not overwrite a newer full config persist"
        );
        assert!(
            saved.daily_usage_by_model.is_empty(),
            "an older deferred daily snapshot must not overwrite a newer billing reset"
        );
        drop(app);

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn failed_full_state_persist_requeues_latest_usage_for_shutdown_flush() {
        let (mut app, workspace, config_path) = test_app("catdesk-usage-full-persist-retry");
        app.record_turn_usage(FALLBACK_USAGE_BUCKET, 77, 11);
        app.schedule_usage_persistence();
        std::fs::write(&config_path, "this is not valid = [toml").expect("write invalid config");

        assert!(
            app.persist_state().is_err(),
            "invalid config should make full persistence fail"
        );
        AppConfig::default()
            .save_to_path(&config_path)
            .expect("repair config before shutdown");
        drop(app);

        let reloaded = AppState::from_config_path(
            8787,
            workspace.to_string_lossy().into_owned(),
            config_path.clone(),
        )
        .expect("reload repaired config");
        let usage = reloaded.all_time_usage_totals();
        assert_eq!(usage.tool_input_tokens, 77);
        assert_eq!(usage.tool_output_tokens, 11);
        assert_eq!(usage.tool_call_count, 1);
        drop(reloaded);

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn usage_persistence_flushes_pending_snapshot_on_app_state_drop() {
        let (mut app, workspace, config_path) = test_app("catdesk-usage-drop-flush");
        app.record_turn_usage(FALLBACK_USAGE_BUCKET, 100, 25);
        app.schedule_usage_persistence();

        drop(app);

        assert!(
            config_path.exists(),
            "dropping AppState must flush pending usage before the persistence worker exits"
        );
        let reloaded = AppState::from_config_path(
            8787,
            workspace.to_string_lossy().into_owned(),
            config_path.clone(),
        )
        .expect("reload app state after usage flush");
        let usage = reloaded.all_time_usage_totals();
        assert_eq!(usage.tool_input_tokens, 100);
        assert_eq!(usage.tool_output_tokens, 25);
        assert_eq!(usage.tool_call_count, 1);
        drop(reloaded);

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn rolling_usage_totals_only_include_the_requested_window() {
        let (mut app, workspace, config_path) = test_app("catdesk-rolling-usage");
        app.record_turn_usage_at(FALLBACK_USAGE_BUCKET, 100, 10, 1_000);
        app.record_turn_usage_at(FALLBACK_USAGE_BUCKET, 200, 20, 30_000);
        app.record_turn_usage_at(FALLBACK_USAGE_BUCKET, 300, 30, 61_001);

        let rolling = app.rolling_usage_totals(61_001, 60_000);
        assert_eq!(rolling.tool_input_tokens, 500);
        assert_eq!(rolling.tool_output_tokens, 50);
        assert_eq!(rolling.total_tokens, 550);
        assert_eq!(rolling.tool_call_count, 2);

        let session = app.session_usage_totals.clone();
        assert_eq!(session.tool_input_tokens, 600);
        assert_eq!(session.tool_output_tokens, 60);
        assert_eq!(session.total_tokens, 660);
        assert_eq!(session.tool_call_count, 3);
        assert_eq!(app.all_time_usage_totals(), session);

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn rolling_usage_samples_are_pruned_to_the_live_window() {
        let (mut app, workspace, config_path) = test_app("catdesk-rolling-usage-prune");
        app.record_turn_usage_at(FALLBACK_USAGE_BUCKET, 10, 1, 1_000);
        app.record_turn_usage_at(FALLBACK_USAGE_BUCKET, 20, 2, 61_001);

        assert_eq!(app.usage_rate_samples.len(), 1);
        let rolling = app.rolling_usage_totals(61_001, LIVE_USAGE_WINDOW_MS);
        assert_eq!(rolling.tool_input_tokens, 20);
        assert_eq!(rolling.tool_output_tokens, 2);
        assert_eq!(rolling.tool_call_count, 1);

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn connected_chat_count_tracks_independent_flow_lifecycles() {
        let (mut app, workspace, config_path) = test_app("catdesk-connected-chats");
        app.record_flow(
            "session:a",
            &["tools/call:read".to_string()],
            FlowDirection::Forward,
        );
        app.record_flow(
            "session:b",
            &["tools/call:read".to_string()],
            FlowDirection::Forward,
        );
        assert_eq!(app.connected_chat_count(), 2);

        app.begin_flow_close("session:a");
        assert_eq!(app.connected_chat_count(), 1);

        app.set_remote_connected(false);
        assert_eq!(app.connected_chat_count(), 0);

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn record_flow_server_discover_activates_bootstrap_status() {
        let (mut app, workspace, config_path) = test_app("catdesk-flow-server-discover");

        app.record_flow(
            "stateless",
            &["server/discover".to_string()],
            FlowDirection::Forward,
        );

        let flow = app.flows.first().expect("missing flow");
        assert!(flow.bootstrap_status_active);
        assert_eq!(flow.bootstrap_progress, FlowBootstrapProgress::default());

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn record_flow_bootstrap_event_keeps_bootstrap_status_active() {
        let (mut app, workspace, config_path) = test_app("catdesk-flow-bootstrap-event");

        app.record_flow(
            "stateless",
            &["server/discover".to_string()],
            FlowDirection::Forward,
        );
        app.record_flow(
            "stateless",
            &["server/discover".to_string()],
            FlowDirection::Backward,
        );
        app.record_flow(
            "stateless",
            &["tools/list".to_string()],
            FlowDirection::Forward,
        );

        let flow = app.flows.first().expect("missing flow");
        assert!(flow.bootstrap_status_active);

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    fn bootstrap_widget(tool_name: &str) -> FlowBootstrapWidget {
        FlowBootstrapWidget {
            uri: format!("ui://widget/catdesk-dashboard.html?toolName={tool_name}"),
            tool_name: tool_name.to_string(),
            label: if tool_name == "catdesk_instruction" {
                "instruction".to_string()
            } else {
                tool_name.to_string()
            },
        }
    }

    fn record_successful_bootstrap_handshake(
        app: &mut AppState,
        widgets: Vec<FlowBootstrapWidget>,
    ) {
        app.record_flow(
            "stateless",
            &["server/discover".to_string()],
            FlowDirection::Forward,
        );
        app.record_bootstrap_discover_response("stateless", true);
        app.record_flow(
            "stateless",
            &["server/discover".to_string()],
            FlowDirection::Backward,
        );
        app.record_flow(
            "stateless",
            &["tools/list".to_string()],
            FlowDirection::Forward,
        );
        app.record_bootstrap_tools_list_response("stateless", true, widgets);
        app.record_flow(
            "stateless",
            &["tools/list".to_string()],
            FlowDirection::Backward,
        );
    }

    #[test]
    fn bootstrap_completes_from_runtime_advertised_widgets() {
        let (mut app, workspace, config_path) = test_app("catdesk-flow-bootstrap-widgets");
        let widgets = [
            "run_command",
            "start_command",
            "poll_command",
            "cancel_command",
            "catdesk_instruction",
            "read",
            "search",
            "write",
            "edit",
            "create_handoff",
            "delete",
        ]
        .map(bootstrap_widget)
        .to_vec();
        record_successful_bootstrap_handshake(&mut app, widgets.clone());

        for widget in &widgets {
            let event = format!("resources/read:{}", widget.tool_name);
            app.record_flow("stateless", &[event.clone()], FlowDirection::Forward);
            app.record_bootstrap_widget_read_response("stateless", &widget.tool_name, true);
            app.record_flow("stateless", &[event], FlowDirection::Backward);
        }

        let flow = app.flows.first().expect("missing flow");
        assert!(flow.bootstrap_status_active);
        assert!(flow.bootstrap_progress.is_complete());
        assert_eq!(flow.bootstrap_progress.expected_widgets, widgets);
        assert_eq!(flow.bootstrap_progress.loaded_widget_tool_names.len(), 11);

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn bootstrap_widget_reads_can_complete_out_of_order() {
        let (mut app, workspace, config_path) = test_app("catdesk-flow-bootstrap-out-of-order");
        let widgets = ["read", "search", "edit"].map(bootstrap_widget).to_vec();
        record_successful_bootstrap_handshake(&mut app, widgets.clone());

        for widget in widgets.iter().rev() {
            app.record_bootstrap_widget_read_response("stateless", &widget.tool_name, true);
        }

        let flow = app.flows.first().expect("missing flow");
        assert!(flow.bootstrap_progress.is_complete());

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn bootstrap_ignores_optional_rediscover_without_resetting_widgets() {
        let (mut app, workspace, config_path) =
            test_app("catdesk-flow-bootstrap-optional-rediscover");
        let widgets = ["run_command", "read"].map(bootstrap_widget).to_vec();
        record_successful_bootstrap_handshake(&mut app, widgets.clone());

        app.record_flow(
            "stateless",
            &["server/discover".to_string()],
            FlowDirection::Forward,
        );
        app.record_bootstrap_discover_response("stateless", true);
        app.record_flow(
            "stateless",
            &["server/discover".to_string()],
            FlowDirection::Backward,
        );

        let flow = app.flows.first().expect("missing flow");
        assert_eq!(flow.bootstrap_progress.expected_widgets, widgets);
        assert!(flow.bootstrap_progress.tools_list_complete);

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn failed_widget_read_requires_successful_retry() {
        let (mut app, workspace, config_path) = test_app("catdesk-flow-bootstrap-read-retry");
        let widget = bootstrap_widget("read");
        record_successful_bootstrap_handshake(&mut app, vec![widget.clone()]);

        app.record_bootstrap_widget_read_response("stateless", &widget.tool_name, false);
        assert!(
            !app.flows
                .first()
                .expect("missing flow")
                .bootstrap_progress
                .is_complete()
        );

        app.record_bootstrap_widget_read_response("stateless", &widget.tool_name, true);
        assert!(
            app.flows
                .first()
                .expect("missing flow")
                .bootstrap_progress
                .is_complete()
        );

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn widget_completion_uses_tool_name_identity_even_if_widget_uri_changes() {
        let (mut app, workspace, config_path) = test_app("catdesk-flow-bootstrap-tool-name");
        let mut widget = bootstrap_widget("read");
        widget.uri = "ui://widget/catdesk-dashboard.html?widgetRevision=2&tokenStatsLayout=right&toolName=read".to_string();
        record_successful_bootstrap_handshake(&mut app, vec![widget]);

        app.record_bootstrap_widget_read_response("stateless", "read", true);

        let flow = app.flows.first().expect("missing flow");
        assert!(flow.bootstrap_progress.is_complete());
        assert!(
            flow.bootstrap_progress
                .loaded_widget_tool_names
                .contains("read")
        );

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn different_tool_name_does_not_complete_expected_widget() {
        let (mut app, workspace, config_path) = test_app("catdesk-flow-bootstrap-wrong-tool");
        let widget = bootstrap_widget("read");
        record_successful_bootstrap_handshake(&mut app, vec![widget]);

        app.record_bootstrap_widget_read_response("stateless", "search", true);

        let flow = app.flows.first().expect("missing flow");
        assert!(!flow.bootstrap_progress.is_complete());
        assert!(
            flow.bootstrap_progress
                .loaded_widget_tool_names
                .contains("search")
        );

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn repeated_tools_list_drops_loaded_tools_that_are_no_longer_expected() {
        let (mut app, workspace, config_path) = test_app("catdesk-flow-bootstrap-refresh-tools");
        let widgets = ["read", "search"].map(bootstrap_widget).to_vec();
        record_successful_bootstrap_handshake(&mut app, widgets);
        app.record_bootstrap_widget_read_response("stateless", "search", true);

        app.record_bootstrap_tools_list_response("stateless", true, vec![bootstrap_widget("read")]);

        let flow = app.flows.first().expect("missing flow");
        assert_eq!(flow.bootstrap_progress.expected_widgets.len(), 1);
        assert!(flow.bootstrap_progress.loaded_widget_tool_names.is_empty());
        assert!(!flow.bootstrap_progress.is_complete());

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn bootstrap_without_advertised_widgets_completes_after_tools_list() {
        let (mut app, workspace, config_path) = test_app("catdesk-flow-bootstrap-no-widgets");
        record_successful_bootstrap_handshake(&mut app, Vec::new());

        let flow = app.flows.first().expect("missing flow");
        assert!(flow.bootstrap_status_active);
        assert!(flow.bootstrap_progress.is_complete());
        assert!(flow.bootstrap_progress.expected_widgets.is_empty());

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn record_flow_tool_call_after_discover_deactivates_bootstrap_status() {
        let (mut app, workspace, config_path) = test_app("catdesk-flow-tool-after-discover");

        app.record_flow(
            "stateless",
            &["server/discover".to_string()],
            FlowDirection::Forward,
        );
        app.record_flow(
            "stateless",
            &["tools/call:catdesk_instruction".to_string()],
            FlowDirection::Forward,
        );

        let flow = app.flows.first().expect("missing flow");
        assert!(!flow.bootstrap_status_active);
        assert!(flow.bootstrap_status_close_deadline_ms.is_none());

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn record_flow_tool_call_after_close_does_not_reactivate_bootstrap_status() {
        let (mut app, workspace, config_path) = test_app("catdesk-flow-after-close");

        app.record_flow(
            "stateless",
            &["server/discover".to_string()],
            FlowDirection::Forward,
        );
        app.begin_flow_close("stateless");
        app.record_flow(
            "stateless",
            &["tools/call:run_command".to_string()],
            FlowDirection::Forward,
        );

        let flow = app.flows.first().expect("missing flow");
        assert!(!flow.bootstrap_status_active);

        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(workspace);
    }
}
