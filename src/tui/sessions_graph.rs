//! Sessions graph: ChatGPT sessions grouped by the project they work in,
//! routed through the CatDesk process (adapted from upstream's session
//! routing graph for this fork's single process).
//!
//! ```text
//!  Project        MCP   ╭─────────╮   NGROK    ChatGPT
//! workspace │ ──────────┤         ├──────────   171560
//!           │ ──────────┤ CatDesk ├──────────   78dde6 (GPT-6.1 Terra · Work)
//!  repo-a     ──────────┤         ├──────────   3c6ef3
//!                       ╰─────────╯
//!                          read
//!                  ↓REQ -- ↑RES -- $--
//! ```
//!
//! The renderer is pure: [`SessionsGraphView::pull`] reads the app state and
//! the server's own session contexts (project, reported model) and
//! [`sessions_graph_lines`] turns that view into styled lines.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;
use unicode_width::UnicodeWidthChar;

use crate::palette::{Palette, TUI_PALETTE};
use crate::session_context::SessionView;
use crate::state::{
    AppState, FLOW_ANIM_CELLS, FlowDirection, FlowLane, SessionProject, UiLanguage,
    workspace_display_label,
};
use crate::tui::flow::{
    flow_direction, flow_lit_count, latest_flow_action, should_display_flow_row, turn_usage_spans,
};
use crate::tui::text::{terminal_cell_width, trim_line};

/// Stable per-session color seed: SHA-256 of the session's flow id.
pub(crate) type SessionKey = [u8; 32];

/// Rail color of a lane without a session (the standalone link).
pub(crate) const WAITING_RAIL_COLOR: Color = Color::Rgb(91, 112, 134);

const INDENT: usize = 1;
const GROUP_PADDING: usize = 1;
const GROUP_GAP: usize = 2 * GROUP_PADDING + 1;
const SESSION_GAP: usize = 2;
const SESSION_COLUMN: usize = 8;
const CHATGPT_LABEL: &str = "ChatGPT";
/// Smallest annotation: " (Work)".
const MIN_SUFFIX_WIDTH: usize = 7;
const MAX_SUFFIX_WIDTH: usize = 26;
const BOX_LABEL: &str = " CatDesk ";
const BOX_TOP: &str = "╭─────────╮";
const BOX_BOTTOM: &str = "╰─────────╯";
/// Flow ids are `session:<digest>`; the prefix carries no information.
const FLOW_ID_PREFIX: &str = "session:";
/// Narrowest width that still fits the routed layout.
/// Shortest session label.
const MIN_LABEL_WIDTH: usize = 6;
const MIN_ROUTED_WIDTH: usize = INDENT + 4 + GROUP_GAP + 6 + 11 + SESSION_GAP + SESSION_COLUMN;

pub(crate) fn session_key(flow_id: &str) -> SessionKey {
    // A color seed: the digest of the flow id.
    crate::session_context::sha256(flow_id.as_bytes())
}

/// One ChatGPT session shown as a lane.
pub(crate) struct GraphSession {
    pub(crate) key: SessionKey,
    /// Shortest unique prefix (at least six characters) of the session id.
    pub(crate) label: String,
    /// Display name of the group: the project (or workspace root) name plus
    /// `group_tag`.
    pub(crate) group: String,
    /// Identity of the group: project name and path hash, `None` for the
    /// workspace root. Two lanes share a group exactly when these match, however
    /// the names are drawn.
    group_id: (String, Option<u64>),
    /// `~xxxx` when another group shares the project name, else empty.
    group_tag: String,
    /// Reported model name and environment label.
    pub(crate) report: Option<(String, &'static str)>,
    flow: FlowLane,
}

/// Snapshot of everything the graph draws.
pub(crate) struct SessionsGraphView {
    ui_language: UiLanguage,
    server_running: bool,
    tunnel_running: bool,
    remote_connected: bool,
    /// Sessions sorted by group (workspace root first), then session id.
    pub(crate) sessions: Vec<GraphSession>,
    /// Index into `sessions` of the most recently active one.
    latest: Option<usize>,
}

impl SessionsGraphView {
    /// Pulls what the server holds for the displayed sessions straight from the
    /// shared context store, then builds the view from it.
    pub(crate) fn pull(app: &AppState, now_ms: u128) -> Self {
        let ids = displayed_flow_ids(app);
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        Self::from_app(app, &app.session_views(&ids), now_ms)
    }

    /// Builds the view from the app and a snapshot of the session contexts
    /// (`AppState::session_views`). A flow without an entry has no project and
    /// no reported model: it is drawn under the workspace root.
    pub(crate) fn from_app(
        app: &AppState,
        views: &HashMap<String, SessionView>,
        _now_ms: u128,
    ) -> Self {
        let ui_language = app.ui_language;
        let root_label = workspace_display_label(Path::new(&app.workspace_root))
            .unwrap_or_else(|| ui_language.text("Workspace", "工作區").to_owned());
        // `app.flows` is most-recent-first; closing flows are on their way out.
        let flows: Vec<&FlowLane> = app
            .flows
            .iter()
            .filter(|flow| {
                flow.closing_started_ms.is_none()
                    && should_display_flow_row(flow, app.remote_connected)
            })
            .collect();
        let latest_id = flows.first().map(|flow| flow.flow_id.clone());
        let labels = session_labels(flows.iter().map(|flow| flow.flow_id.as_str()));
        // Groups are the root (no id) and projects by (basename, path hash). Only
        // a basename shared by several groups gets the hash, so full paths are
        // never needed to tell them apart.
        let group_keys: Vec<(String, Option<u64>)> = flows
            .iter()
            .map(|flow| {
                match views
                    .get(&flow.flow_id)
                    .and_then(|view| view.project.as_ref())
                {
                    Some(project) => (project.label.clone(), Some(project.id)),
                    None => (root_label.clone(), None),
                }
            })
            .collect();
        let mut distinct = group_keys.clone();
        distinct.sort();
        distinct.dedup();
        let group_names: Vec<((String, Option<u64>), String)> = group_keys
            .into_iter()
            .map(|key| {
                let tag = match key.1 {
                    Some(id)
                        if distinct.iter().filter(|(other, _)| *other == key.0).count() > 1 =>
                    {
                        format!("~{}", SessionProject::short_id(id))
                    }
                    _ => String::new(),
                };
                (key, tag)
            })
            .collect();
        let mut sessions: Vec<GraphSession> = flows
            .into_iter()
            .zip(labels.into_iter().zip(group_names))
            .map(|(flow, (label, (group_id, group_tag)))| GraphSession {
                key: session_key(&flow.flow_id),
                label,
                group: format!("{}{group_tag}", group_id.0),
                group_id,
                group_tag,
                report: views
                    .get(&flow.flow_id)
                    .and_then(|view| view.report.clone()),
                flow: flow.clone(),
            })
            .collect();
        // Lanes must not jump when a flow becomes the most recent one.
        sessions.sort_by(|a, b| {
            let order = |s: &GraphSession| {
                (
                    s.group_id.1.is_some(),
                    s.group.to_lowercase(),
                    s.group_id.clone(),
                    s.flow.flow_id.clone(),
                )
            };
            order(a).cmp(&order(b))
        });
        let latest = latest_id.and_then(|id| {
            sessions
                .iter()
                .position(|session| session.flow.flow_id == id)
        });
        Self {
            ui_language,
            server_running: app.server_running,
            tunnel_running: app.ngrok_running,
            remote_connected: app.remote_connected,
            sessions,
            latest,
        }
    }
}

/// Shortest unique prefix of each session id, at least six characters, with
/// control characters escaped. Mirrors upstream's rule (its `v1/` marker is
/// this fork's `session:` prefix).
pub(crate) fn session_labels<'a>(ids: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    const MIN_PREFIX: usize = 6;
    let mut keys: Vec<_> = ids
        .into_iter()
        .enumerate()
        .map(|(index, id)| {
            let payload = id
                .strip_prefix(FLOW_ID_PREFIX)
                .filter(|body| !body.is_empty());
            let mut chars: Vec<_> = payload.unwrap_or(id).escape_default().collect();
            let minimum = chars.len().min(MIN_PREFIX);
            if payload.is_some() {
                // Only reached when a prefixed and a bare id share the whole payload.
                chars.extend(['·', 'v', '1']);
            }
            (chars, minimum, index)
        })
        .collect();
    keys.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let mut labels = vec![String::new(); keys.len()];
    for (i, (key, minimum, index)) in keys.iter().enumerate() {
        // In sorted order the longest shared prefix is with an adjacent id.
        let shared = |other: usize| {
            key.iter()
                .zip(&keys[other].0)
                .take_while(|(a, b)| a == b)
                .count()
        };
        let before = i.checked_sub(1).map_or(0, shared);
        let after = if i + 1 < keys.len() { shared(i + 1) } else { 0 };
        let length = (before.max(after) + 1).max(*minimum).min(key.len());
        labels[*index] = key.iter().take(length).collect();
    }
    labels
}

/// Muted RGB rail color derived from the whole session digest alone, so other
/// sessions coming and going never change it.
pub(crate) fn session_color(key: &SessionKey) -> Color {
    let hue = u16::from_be_bytes([key[0], key[1]]) % (6 * 256);
    let low = 83 + key[2] % 19;
    let chroma = 30 + key[3] % 20;
    let high = low + chroma;
    let step = ((hue % 256) * u16::from(chroma) / 255) as u8;
    match hue / 256 {
        0 => Color::Rgb(high, low + step, low),
        1 => Color::Rgb(high - step, high, low),
        2 => Color::Rgb(low, high, low + step),
        3 => Color::Rgb(low, high - step, high),
        4 => Color::Rgb(low + step, low, high),
        _ => Color::Rgb(high, low, high - step),
    }
}

/// The rail color brightened toward white, for the sweep.
pub(crate) fn glow_style(color: Color) -> Style {
    let Color::Rgb(r, g, b) = color else {
        return Style::default().fg(color).add_modifier(Modifier::BOLD);
    };
    let brighten = |channel: u8| {
        let channel = u16::from(channel);
        (channel + (255 - channel) * 46 / 100) as u8
    };
    Style::default()
        .fg(Color::Rgb(brighten(r), brighten(g), brighten(b)))
        .add_modifier(Modifier::BOLD)
}

#[derive(Clone, Copy)]
struct Motion {
    direction: FlowDirection,
    lit: usize,
}

fn motion_of(flow: &FlowLane, now_ms: u128) -> Option<Motion> {
    let lit = flow_lit_count(Some(flow), now_ms, FLOW_ANIM_CELLS);
    (lit > 0).then(|| Motion {
        direction: flow_direction(Some(flow), now_ms),
        lit,
    })
}

/// Lit cells of the `cells`-wide piece starting `start` cells into a route
/// that is `links` cells long.
fn active_cells(motion: Option<Motion>, links: usize, start: usize, cells: usize) -> usize {
    motion.map_or(0, |motion| {
        let count = (motion.lit * links).div_ceil(FLOW_ANIM_CELLS).min(links);
        match motion.direction {
            FlowDirection::Forward => count.saturating_sub(start).min(cells),
            FlowDirection::Backward => (start + cells).saturating_sub((links - count).max(start)),
        }
    })
}

fn link_stroke(
    motion: Option<Motion>,
    links: usize,
    start: usize,
    cells: usize,
    stroke: &str,
    idle: Style,
    active: Style,
) -> [Span<'static>; 2] {
    let count = active_cells(motion, links, start, cells);
    let plain = Span::styled(stroke.repeat(cells - count), idle);
    let glow = Span::styled(stroke.repeat(count), active);
    if motion.is_some_and(|motion| motion.direction == FlowDirection::Backward) {
        [plain, glow]
    } else {
        [glow, plain]
    }
}

/// Centered link label above a link; `status` colors it (`None` is neutral).
fn link_label(
    name: &'static str,
    short: &'static str,
    status: Option<bool>,
    cells: usize,
    palette: &Palette,
) -> Span<'static> {
    let label = if terminal_cell_width(name) + 2 <= cells {
        name
    } else if terminal_cell_width(short) < cells {
        short
    } else {
        ""
    };
    let label_width = terminal_cell_width(label);
    let before = (cells - label_width).div_ceil(2);
    let fg = match status {
        Some(true) => palette.success_fg,
        Some(false) => palette.danger_fg,
        None => palette.muted_fg,
    };
    Span::styled(
        format!(
            "{}{label}{}",
            " ".repeat(before),
            " ".repeat(cells - label_width - before)
        ),
        Style::default().fg(fg).add_modifier(Modifier::DIM),
    )
}

/// " (Model · Env)" within `width` cells; the model is dropped before the
/// environment when it cannot keep eight cells.
fn instruction_suffix(model: &str, environment: &str, width: usize) -> Option<String> {
    const SEPARATOR: &str = " · ";
    let environment_width = terminal_cell_width(" ()") + terminal_cell_width(environment);
    let model_room = width
        .checked_sub(environment_width)?
        .saturating_sub(terminal_cell_width(SEPARATOR));
    if model_room >= 8 || terminal_cell_width(model) <= model_room {
        let model = trim_line(model, model_room);
        Some(format!(" ({model}{SEPARATOR}{environment})"))
    } else {
        Some(format!(" ({environment})"))
    }
}

fn pad(cells: usize) -> Span<'static> {
    Span::raw(" ".repeat(cells))
}

fn centered(text: String, style: Style, column_width: usize) -> [Span<'static>; 3] {
    let padding = column_width.saturating_sub(terminal_cell_width(&text));
    let before = padding / 2;
    [
        pad(before),
        Span::styled(text, style),
        pad(padding - before),
    ]
}

/// Graph rows plus the column the detail lines center on.
struct Topology {
    lines: Vec<Line<'static>>,
    center_x: usize,
}

impl Topology {
    /// Columns that hold visible (non-blank) graph cells.
    fn visible_columns(&self, width: usize) -> Range<usize> {
        let mut left = width;
        let mut right = 0;
        for line in &self.lines {
            let mut column = 0;
            for span in &line.spans {
                let content = span.content.as_ref();
                let visible = content.trim_start();
                let start = column + terminal_cell_width(&content[..content.len() - visible.len()]);
                let end = start + terminal_cell_width(visible.trim_end());
                if start < end && start < width {
                    left = left.min(start);
                    right = right.max(end.min(width));
                }
                column += span.width();
            }
        }
        left.min(right)..right
    }
}

/// Cells the "+N" note needs on a lane when there is only one lane slot and
/// sessions are hidden: a space, the plus sign and the digits.
fn inline_note_width(total: usize, lane_slots: usize) -> usize {
    if lane_slots == 1 && total >= 2 {
        2 + total.to_string().len()
    } else {
        0
    }
}

/// Width of the session column: room for the ChatGPT header, the shortest
/// label, and the inline note when one is planned.
fn reserved_id_width(inline_note: usize) -> usize {
    terminal_cell_width(CHATGPT_LABEL)
        .max(SESSION_COLUMN)
        .max(MIN_LABEL_WIDTH + inline_note)
}

/// Narrowest width that still fits the routed layout for this many sessions
/// and lane slots.
fn min_routed_width(total: usize, lane_slots: usize) -> usize {
    MIN_ROUTED_WIDTH - SESSION_COLUMN + reserved_id_width(inline_note_width(total, lane_slots))
}

/// The group's name in `width` cells; a collision tag survives trimming.
/// The tag outranks the name: it is what tells two same-named projects apart,
/// so a column too narrow for both keeps the tag (and, below its width, the
/// tag's last digits).
fn fit_group_name(session: &GraphSession, width: usize) -> String {
    let tag_width = terminal_cell_width(&session.group_tag);
    if tag_width == 0 || terminal_cell_width(&session.group) <= width {
        return trim_line(&session.group, width);
    }
    if width > tag_width {
        return format!(
            "{}{}",
            trim_line(&session.group_id.0, width - tag_width),
            session.group_tag
        );
    }
    let chars: Vec<char> = session.group_tag.chars().collect();
    chars[chars.len().saturating_sub(width)..].iter().collect()
}

/// Flow ids of the sessions the graph draws, for pulling their contexts.
pub(crate) fn displayed_flow_ids(app: &AppState) -> Vec<String> {
    app.flows
        .iter()
        .filter(|flow| {
            flow.closing_started_ms.is_none() && should_display_flow_row(flow, app.remote_connected)
        })
        .map(|flow| flow.flow_id.clone())
        .collect()
}

/// Rows a given height leaves for the graph after the optional extras. The
/// extras go away in a fixed order: top blank, telemetry, tool line.
struct Rows {
    blank: usize,
    tool: usize,
    telemetry: usize,
    /// Rows left for lanes (and the "+N" note) after `graph_fixed` rows.
    lane_slots: usize,
}

fn plan_rows(height: usize, graph_fixed: usize) -> Rows {
    for (blank, tool, telemetry) in [(1, 1, 1), (0, 1, 1), (0, 1, 0), (0, 0, 0)] {
        let overhead = blank + tool + telemetry + graph_fixed;
        if height > overhead {
            return Rows {
                blank,
                tool,
                telemetry,
                lane_slots: height - overhead,
            };
        }
    }
    Rows {
        blank: 0,
        tool: 0,
        telemetry: 0,
        lane_slots: 1,
    }
}

fn routed_topology(
    view: &SessionsGraphView,
    palette: &Palette,
    width: usize,
    lane_slots: usize,
    now_ms: u128,
) -> Topology {
    let language = view.ui_language;
    let router_width = terminal_cell_width(BOX_TOP);
    let router_inner = router_width - 2;
    let fixed = INDENT + GROUP_GAP + router_width + SESSION_GAP;

    // Groups are consecutive runs of sessions with the same group identity.
    let group_labels: Vec<&str> = {
        let mut ids: Vec<&(String, Option<u64>)> = Vec::new();
        let mut labels: Vec<&str> = Vec::new();
        for session in &view.sessions {
            if ids.last() != Some(&&session.group_id) {
                ids.push(&session.group_id);
                labels.push(session.group.as_str());
            }
        }
        labels
    };
    let natural_left = group_labels
        .iter()
        .map(|label| terminal_cell_width(label))
        .max()
        .unwrap_or(0);
    let full_header = language.text("Project", "專案");
    let short_header = language.text("Proj", "專案");
    let total = view.sessions.len();
    let inline_note = inline_note_width(total, lane_slots);
    let reserved_id_width = reserved_id_width(inline_note);
    let natural_full_name_width = natural_left.max(terminal_cell_width(full_header));
    // Keep room for the environment when switching to the longer route labels.
    let (header_text, minimum_links, suffix_limit) = if width
        >= fixed + natural_full_name_width.min(10) + reserved_id_width + 14 + MIN_SUFFIX_WIDTH
    {
        (full_header, 14, MAX_SUFFIX_WIDTH)
    } else {
        (short_header, 6, MIN_SUFFIX_WIDTH)
    };
    // Reserve the annotation cells up front so lanes never shift when a
    // session's instruction report arrives.
    let header_width = terminal_cell_width(header_text);
    let min_name_width = natural_left.min(10).max(header_width);
    let suffix_space = width
        .saturating_sub(fixed + min_name_width + reserved_id_width + minimum_links)
        .min(suffix_limit);
    let suffix_space = if suffix_space >= MIN_SUFFIX_WIDTH {
        suffix_space
    } else {
        0
    };
    let name_width = natural_left
        .max(header_width)
        .min(width.saturating_sub(fixed + minimum_links + reserved_id_width + suffix_space));
    let header_text = trim_line(header_text, name_width);
    // The same span on both sides of the box; any spare column stays at the margin.
    let span = width
        .saturating_sub(fixed + name_width + reserved_id_width + suffix_space)
        .min(40)
        / 2;
    let rail_x = INDENT + name_width + GROUP_GAP;
    let router_x = rail_x + span;
    let id_x = router_x + router_width + span + SESSION_GAP;
    let id_room = width.saturating_sub(id_x);
    let muted = Style::default().fg(palette.muted_fg);
    let frame = Style::default().fg(palette.border_fg);
    let bright = Style::default().fg(palette.primary_fg);

    // With an inline note the id must leave room for it, or it is not shown.
    let fitting: Vec<&GraphSession> = view
        .sessions
        .iter()
        .filter(|session| terminal_cell_width(&session.label) + inline_note <= id_room)
        .collect();
    let mut lanes: Vec<&GraphSession> = fitting.into_iter().take(lane_slots).collect();
    // Free a row for the "+N" note when sessions are left over.
    if lanes.len() == lane_slots && lanes.len() < total && lane_slots >= 2 {
        lanes.pop();
    }
    let remaining = total - lanes.len();
    // The empty box row takes a slot of its own.
    let note_room = lane_slots > lanes.len().max(1);
    // A collision-extended label may widen the text column without moving the rail.
    let id_column_width = lanes
        .iter()
        .map(|session| terminal_cell_width(&session.label) + inline_note)
        .max()
        .unwrap_or(0)
        .max(reserved_id_width)
        .min(id_room.max(terminal_cell_width(CHATGPT_LABEL)));

    let mut header = vec![pad(INDENT)];
    header.extend(centered(header_text, bright, name_width));
    header.extend([
        pad(GROUP_GAP),
        link_label("MCP", "M", Some(view.server_running), span, palette),
        Span::styled(BOX_TOP, frame),
        link_label("NGROK", "N", Some(view.tunnel_running), span, palette),
        pad(SESSION_GAP),
    ]);
    header.extend(centered(CHATGPT_LABEL.to_owned(), bright, id_column_width));
    let title_row = lanes.len().saturating_sub(1) / 2;
    let mut lines = vec![Line::from(header)];

    for (index, session) in lanes.iter().enumerate() {
        let same_above = index > 0 && lanes[index - 1].group_id == session.group_id;
        let same_below = lanes
            .get(index + 1)
            .is_some_and(|next| next.group_id == session.group_id);
        let name = if same_above {
            String::new()
        } else {
            fit_group_name(session, name_width)
        };
        // Keep the group mark beside the name without touching the session rail.
        let group_mark = if same_above || same_below { "│" } else { " " };
        let mut row = vec![pad(INDENT)];
        row.extend(centered(name, bright, name_width));
        row.extend([
            pad(GROUP_PADDING),
            Span::styled(group_mark, muted),
            pad(GROUP_PADDING),
        ]);

        let rail_color = session_color(&session.key);
        let color = Style::default().fg(rail_color);
        let lit = glow_style(rail_color);
        let motion = motion_of(&session.flow, now_ms);
        let route_cells = span * 2;
        row.extend(link_stroke(motion, route_cells, 0, span, "─", color, lit));
        row.push(Span::styled("┤", frame));
        row.push(if index == title_row {
            Span::styled(BOX_LABEL, bright)
        } else {
            pad(router_inner)
        });
        row.push(Span::styled("├", frame));
        row.extend(link_stroke(
            motion,
            route_cells,
            span,
            span,
            "─",
            color,
            lit,
        ));
        row.push(pad(SESSION_GAP));
        let label_width = terminal_cell_width(&session.label);
        // With no row left for the "+N" note it rides on the last lane, in the
        // cells the column plan reserved for it; that lane is not centered.
        let inline = (remaining > 0 && !note_room && index + 1 == lanes.len())
            .then(|| format!(" +{remaining}"));
        let before = if inline.is_some() {
            0
        } else {
            id_column_width.saturating_sub(label_width) / 2
        };
        row.push(pad(before));
        row.push(Span::styled(session.label.clone(), bright));
        // Center the id itself, not the id and its annotation.
        let mut suffix_room = id_room.saturating_sub(before + label_width);
        if let Some(inline) = inline {
            suffix_room = suffix_room.saturating_sub(terminal_cell_width(&inline));
            row.push(Span::styled(inline, muted));
        }
        if let Some(suffix) = session
            .report
            .as_ref()
            .and_then(|(model, environment)| instruction_suffix(model, environment, suffix_room))
        {
            row.push(Span::styled(suffix, muted));
        }
        lines.push(Line::from(row));
    }
    if lanes.is_empty() {
        let mut row = vec![
            pad(router_x),
            Span::styled("│", frame),
            Span::styled(BOX_LABEL, bright),
            Span::styled("│", frame),
        ];
        if remaining > 0 && !note_room {
            row.push(pad(id_x.saturating_sub(router_x + router_width)));
            row.push(Span::styled(format!("+{remaining}"), muted));
        }
        lines.push(Line::from(row));
    }
    lines.push(Line::from(vec![
        pad(router_x),
        Span::styled(BOX_BOTTOM, frame),
    ]));
    if remaining > 0 && note_room {
        let mut row = vec![pad(id_x)];
        row.extend(centered(format!("+{remaining}"), muted, id_column_width));
        lines.push(Line::from(row));
    }
    Topology {
        lines,
        center_x: router_x + router_width / 2,
    }
}

/// No sessions yet: the computer, the MCP and tunnel links and ChatGPT Web.
fn standalone_topology(view: &SessionsGraphView, palette: &Palette, width: usize) -> Topology {
    let language = view.ui_language;
    let fixed_width = |remote: &str, indent, gap| indent + terminal_cell_width(remote) + 2 * gap;
    let full_local = language.text("Your computer", "你的電腦");
    let short_local = language.text("Computer", "電腦");
    let (local, remote, indent, gap, min_links) = if width
        >= fixed_width("ChatGPT Web", 2, 1) + 13 + terminal_cell_width(full_local).min(12)
    {
        (full_local, "ChatGPT Web", 2, 1, 13)
    } else if width >= fixed_width("Web", 2, 1) + 13 + terminal_cell_width(short_local).min(8) {
        (short_local, "Web", 2, 1, 13)
    } else {
        ("PC", "Web", 0, 0, 8)
    };
    let name_room = width.saturating_sub(fixed_width(remote, indent, gap) + min_links);
    let local = trim_line(local, name_room);
    let local_width = terminal_cell_width(&local);
    let span = width
        .saturating_sub(fixed_width(remote, indent, gap) + local_width)
        .min(40)
        / 2;
    let links = span * 2;
    let normal = Style::default().fg(palette.primary_fg);
    let waiting = Style::default().fg(WAITING_RAIL_COLOR);
    let lit = glow_style(WAITING_RAIL_COLOR);
    let mut axes = vec![pad(indent), Span::styled(local, normal), pad(gap)];
    axes.extend(link_stroke(None, links, 0, span, "─", waiting, lit));
    axes.extend(link_stroke(None, links, span, span, "─", waiting, lit));
    axes.extend([pad(gap), Span::styled(remote, normal)]);
    let header = vec![
        pad(indent + local_width + gap),
        link_label("MCP", "M", Some(view.server_running), span, palette),
        link_label("NGROK", "N", Some(view.tunnel_running), span, palette),
    ];
    Topology {
        lines: vec![Line::from(header), Line::from(axes)],
        center_x: indent + local_width + gap + span,
    }
}

/// Centers `line` on `center_x` inside `available_width` cells.
fn center_detail(
    mut line: Line<'static>,
    center_x: usize,
    available_width: usize,
) -> Line<'static> {
    let width = line.width();
    let left = center_x
        .saturating_sub(width.div_ceil(2))
        .min(available_width.saturating_sub(width));
    line.spans.insert(0, pad(left));
    line
}

/// The tool name, trimmed to the graph's visible columns and centered on the
/// box so a long name never reaches past the graph.
fn tool_line(text: &str, style: Style, center_x: usize, columns: &Range<usize>) -> Line<'static> {
    let width = columns.len();
    let text = trim_line(text, width);
    let mut line = center_detail(
        Line::from(Span::styled(text, style)),
        center_x.saturating_sub(columns.start),
        width,
    );
    line.spans.insert(0, pad(columns.start));
    line
}

/// Cuts `line` to `width` cells without splitting a wide character.
fn clip_line(line: Line<'static>, width: usize) -> Line<'static> {
    if line.width() <= width {
        return line;
    }
    let mut used = 0;
    let mut spans = Vec::new();
    for span in line.spans {
        let span_width = span.width();
        if used + span_width <= width {
            used += span_width;
            spans.push(span);
            continue;
        }
        let mut kept = String::new();
        for ch in span.content.chars() {
            let ch_width = ch.width().unwrap_or(0);
            if used + ch_width > width {
                break;
            }
            kept.push(ch);
            used += ch_width;
        }
        if !kept.is_empty() {
            spans.push(Span::styled(kept, span.style));
        }
        break;
    }
    Line::from(spans)
}

/// Fewest rows that still show the graph usefully: its header, one lane (or
/// the standalone link), its closing row and the latest tool.
pub(crate) const MIN_GRAPH_ROWS: usize = 4;
/// Narrowest area for the standalone link (no sessions) with names written
/// out as Computer/Web; narrower areas keep the wrapping one-line flow row.
const MIN_STANDALONE_WIDTH: usize = 28;

/// Whether the graph can be drawn in a `width` x `height` area at its own
/// minimum: a routed layout when there are sessions, the standalone link
/// otherwise. Narrower or shorter areas keep the compact flow row, which wraps
/// instead of clipping.
pub(crate) fn graph_fits(view: &SessionsGraphView, width: usize, height: usize) -> bool {
    if height < MIN_GRAPH_ROWS {
        return false;
    }
    if view.sessions.is_empty() {
        return width >= MIN_STANDALONE_WIDTH;
    }
    width >= min_routed_width(view.sessions.len(), plan_rows(height, 2).lane_slots)
}

/// Draws the sessions graph, then the latest tool and the turn telemetry, in
/// at most `area_height` lines of at most `area_width` cells. Rows degrade in
/// a fixed order when the area is short: the top blank, the telemetry line, the
/// tool line, and finally lanes, which collapse into a "+N" note.
pub(crate) fn sessions_graph_lines(
    view: &SessionsGraphView,
    area_width: u16,
    area_height: u16,
    now_ms: u128,
) -> Vec<Line<'static>> {
    let palette = TUI_PALETTE;
    let width = usize::from(area_width);
    let height = usize::from(area_height);
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let rows = plan_rows(height, 2);
    let routed = !view.sessions.is_empty()
        && width >= min_routed_width(view.sessions.len(), rows.lane_slots);
    let Topology {
        lines: graph,
        center_x,
    } = if routed {
        routed_topology(view, &palette, width, rows.lane_slots, now_ms)
    } else {
        standalone_topology(view, &palette, width)
    };
    let topology = Topology {
        lines: graph,
        center_x,
    };
    let columns = topology.visible_columns(width);
    let center_x = topology.center_x;

    let mut lines = Vec::new();
    if rows.blank > 0 {
        lines.push(Line::from(""));
    }
    lines.extend(topology.lines);

    let language = view.ui_language;
    let latest = view.latest.map(|index| &view.sessions[index].flow);
    if rows.tool > 0 {
        let text = match latest {
            Some(flow) => latest_flow_action(flow),
            None if view.remote_connected => {
                language.text("awaiting request", "等待請求").to_owned()
            }
            None => language.text("awaiting connection", "等待連線").to_owned(),
        };
        let style = Style::default()
            .fg(palette.info_fg)
            .add_modifier(Modifier::BOLD);
        lines.push(tool_line(&text, style, center_x, &columns));
    }
    if rows.telemetry > 0 {
        let spans = turn_usage_spans(
            latest.and_then(|flow| flow.turn_usage.as_ref()),
            latest.and_then(|flow| flow.turn_cost),
            language,
            &palette,
        );
        lines.push(center_detail(Line::from(spans), center_x, width));
    }
    lines.truncate(height);
    lines
        .into_iter()
        .map(|line| clip_line(line, width))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instruction_model::{Environment, InstructionReport};
    use crate::session_context::SessionRef;
    use crate::state::{AppState, ServerUiEvent};
    use crate::usage_pricing::CostEstimate;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    const WORK: &str = "Work";
    const CHAT: &str = "Chat";

    fn test_app(tag: &str) -> (AppState, PathBuf) {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("catdesk-graph-{tag}-{unique}"));
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("create workspace");
        let app = AppState::new_for_test(
            3200,
            workspace.to_string_lossy().into_owned(),
            root.join("config.toml"),
        )
        .expect("create app");
        (app, root)
    }

    fn id(n: u64) -> String {
        format!("session:{:016x}", n.wrapping_mul(0x9e37_79b9_7f4a_7c15))
    }

    /// A session with a request in flight, an optional project and report.
    fn add_session(
        app: &mut AppState,
        flow_id: &str,
        project: Option<&str>,
        report: Option<(&str, &'static str)>,
    ) {
        add_session_going(app, flow_id, FlowDirection::Forward);
        if let Some(project) = project {
            set_project(app, flow_id, &format!("/work/{project}"));
        }
        if let Some((model, environment)) = report {
            set_report(app, flow_id, model, environment);
        }
    }

    /// The session as the server's context store keys it.
    fn session_ref(flow_id: &str) -> SessionRef<'_> {
        SessionRef {
            namespace: Some(flow_id),
            flow_id: Some(flow_id),
        }
    }

    /// Selects a project the way the server does; the TUI only ever pulls it.
    fn set_project(app: &AppState, flow_id: &str, path: &str) {
        app.session_contexts
            .set_active_project(session_ref(flow_id), PathBuf::from(path));
    }

    fn clear_project(app: &AppState, flow_id: &str, expected: &str) {
        let observed = app
            .session_contexts
            .observe_project(session_ref(flow_id))
            .expect("session has a project");
        assert_eq!(observed.path, Path::new(expected));
        assert!(
            app.session_contexts
                .clear_active_project_if(session_ref(flow_id), &observed)
        );
    }

    fn set_report(app: &AppState, flow_id: &str, model: &str, environment: &'static str) {
        let (model_id, variant) = match model {
            "GPT-6.2 Astra" => ("gpt-6.2", "astra"),
            "GPT-6.1 Terra" => ("gpt-6.1", "terra"),
            "Unknown" => ("unknown", "unknown"),
            custom => (custom, "unknown"),
        };
        let environment = match environment {
            WORK => Environment::Work,
            CHAT => Environment::Chat,
            other => panic!("unknown environment {other}"),
        };
        app.session_contexts.complete_instruction(
            session_ref(flow_id),
            InstructionReport::new(model_id, variant, environment),
        );
    }

    /// The display tag the graph adds to a project whose name collides.
    fn tag_of(app: &AppState, flow_id: &str) -> String {
        let project = app
            .session_views(&[flow_id])
            .remove(flow_id)
            .and_then(|view| view.project)
            .expect("session has a project");
        format!("~{}", SessionProject::short_id(project.id))
    }

    fn add_session_going(app: &mut AppState, flow_id: &str, direction: FlowDirection) {
        app.record_flow(flow_id, &["tools/call:read".to_string()], direction);
    }

    fn texts(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    fn render(app: &AppState, width: u16, height: u16) -> Vec<String> {
        let view = SessionsGraphView::pull(app, 0);
        texts(&sessions_graph_lines(&view, width, height, 0))
    }

    /// Five sessions: two in repo-a, one in repo-b, two at the workspace root.
    fn busy_app(tag: &str) -> (AppState, PathBuf) {
        let (mut app, root) = test_app(tag);
        add_session(
            &mut app,
            &id(1),
            Some("repo-a"),
            Some(("GPT-6.2 Astra", WORK)),
        );
        add_session(&mut app, &id(2), Some("repo-a"), None);
        add_session(&mut app, &id(3), Some("repo-b"), Some(("Unknown", CHAT)));
        add_session(&mut app, &id(4), None, Some(("GPT-6.1 Terra", WORK)));
        add_session(&mut app, &id(5), None, None);
        (app, root)
    }

    fn lane_rows(text: &[String]) -> Vec<&String> {
        text.iter().filter(|line| line.contains('┤')).collect()
    }

    fn label_of(app: &AppState, flow_id: &str) -> String {
        SessionsGraphView::pull(app, 0)
            .sessions
            .iter()
            .find(|session| session.key == session_key(flow_id))
            .expect("session in view")
            .label
            .clone()
    }

    /// The line of \`text\` that holds \`needle\`.
    fn row_with<'a>(text: &'a [String], needle: &str) -> &'a str {
        text.iter()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("no row with {needle:?}: {text:#?}"))
    }

    #[test]
    fn graph_fits_every_width_and_height() {
        let (app, _root) = busy_app("sizes");
        for width in [120u16, 80, 50] {
            for height in [8u16, 14] {
                let lines = render(&app, width, height);
                let view = SessionsGraphView::pull(&app, 0);
                let styled = sessions_graph_lines(&view, width, height, 0);
                assert!(lines.len() <= usize::from(height), "{width}x{height}");
                assert!(
                    styled.iter().all(|line| line.width() <= usize::from(width)),
                    "{width}x{height}: {lines:#?}"
                );
                let all = lines.join("\n");
                for needle in ["CatDesk", "ChatGPT", "MCP", "NGROK", "↓REQ", "read"] {
                    let short = match needle {
                        "MCP" => "M ",
                        "NGROK" => " N ",
                        _ => needle,
                    };
                    assert!(
                        all.contains(needle) || (width == 50 && all.contains(short)),
                        "{width}x{height} lacks {needle}: {all}"
                    );
                }
                // The narrow layout shortens the column header.
                assert_eq!(all.contains("Project"), width >= 80, "{width}x{height}");
                assert!(all.contains("Proj"), "{width}x{height}");
                assert_eq!(all.contains("NGROK"), width >= 80, "{width}x{height}");
            }
        }
    }

    #[test]
    fn sessions_are_grouped_by_project_with_the_workspace_root_first() {
        let (app, _root) = busy_app("groups");
        let text = render(&app, 120, 14);
        let lanes = lane_rows(&text);
        assert_eq!(lanes.len(), 5, "{text:#?}");
        // The root group (workspace basename) leads; then projects alphabetically.
        let names: Vec<&str> = ["workspace", "repo-a", "repo-b"].to_vec();
        let positions: Vec<usize> = names
            .iter()
            .map(|name| {
                lanes
                    .iter()
                    .position(|line| line.contains(name))
                    .unwrap_or_else(|| panic!("missing group {name}: {text:#?}"))
            })
            .collect();
        assert_eq!(positions, vec![0, 2, 4], "{text:#?}");
        // A group name is drawn once, on its first lane.
        for name in names {
            assert_eq!(lanes.iter().filter(|line| line.contains(name)).count(), 1);
        }
        // Group marks join the lanes of one group but not the last single lane.
        assert!(lanes[0].contains('│') && lanes[1].contains('│'));
        assert!(!lanes[4].contains('│'));
    }

    #[test]
    fn sessions_without_a_project_use_the_localized_name_for_a_home_level_root() {
        let (mut app, _root) = test_app("home-root");
        app.workspace_root = "/home/example-user".to_string();
        add_session(&mut app, &id(1), None, None);
        let text = render(&app, 120, 14);
        assert!(row_with(&text, "┤").contains("Workspace"), "{text:#?}");
        app.ui_language = UiLanguage::TraditionalChinese;
        let text = render(&app, 120, 14).join("\n");
        assert!(text.contains("工作區") && text.contains("專案"), "{text}");
        assert!(
            !text.contains("Workspace") && !text.contains("Project"),
            "{text}"
        );
    }

    #[test]
    fn annotation_is_shown_absent_and_trimmed_to_the_room() {
        let (mut app, _root) = test_app("annotation");
        add_session(&mut app, &id(1), None, Some(("GPT-6.2 Astra", WORK)));
        add_session(&mut app, &id(2), None, None);
        add_session(
            &mut app,
            &id(3),
            None,
            Some(("vendor/an-extremely-long-custom-model-identifier", CHAT)),
        );
        let wide = render(&app, 120, 14);
        let [first, second, third] = [id(1), id(2), id(3)].map(|flow_id| {
            let label = label_of(&app, &flow_id);
            row_with(&wide, &label).to_string()
        });
        assert!(first.contains("(GPT-6.2 Astra · Work)"), "{first}");
        assert!(!second.contains('(') && !second.contains('·'), "{second}");
        // The long model name is cut with an ellipsis; the environment survives.
        assert!(
            third.contains("...") && third.trim_end().ends_with("· Chat)"),
            "{third}"
        );
        assert!(!third.contains("identifier"), "{third}");

        // With little room only the environment stays.
        let narrow = render(&app, 50, 14);
        let first = row_with(&narrow, &label_of(&app, &id(1)));
        assert!(first.trim_end().ends_with("(Work)"), "{first}");
        assert!(!first.contains("GPT"), "{first}");
        assert!(
            row_with(&narrow, &label_of(&app, &id(3)))
                .trim_end()
                .ends_with("(Chat)")
        );
    }

    #[test]
    fn labels_are_the_shortest_unique_prefix_of_at_least_six_characters() {
        let labels = session_labels([
            "session:Hn4Q8ra-private",
            "session:Hn4Q8ra-second",
            "session:Hn4Q8rb-private",
            "session:7Mcf3D-unrelated",
            "session:ab",
        ]);
        assert_eq!(
            labels,
            ["Hn4Q8ra-p", "Hn4Q8ra-s", "Hn4Q8rb", "7Mcf3D", "ab"]
        );
        let labels = session_labels(["session:short", "short", "session:shorter-tail"]);
        assert_eq!(labels, ["short·", "short", "shorte"]);
        // Control characters are escaped before reaching the terminal.
        let label = &session_labels(["session:\x1b[2J\u{202e}unsafe"])[0];
        assert!(
            label.chars().all(|ch| !ch.is_control() && ch != '\u{202e}'),
            "{label}"
        );

        // Through the view: colliding digests extend only their own prefix.
        let (mut app, _root) = test_app("labels");
        add_session(&mut app, "session:abcdef0123456789", None, None);
        add_session(&mut app, "session:abcdef9999999999", None, None);
        add_session(&mut app, "session:123456789abcdef0", None, None);
        assert_eq!(label_of(&app, "session:abcdef0123456789"), "abcdef0");
        assert_eq!(label_of(&app, "session:abcdef9999999999"), "abcdef9");
        assert_eq!(label_of(&app, "session:123456789abcdef0"), "123456");
        let text = render(&app, 120, 14);
        for label in ["abcdef0", "abcdef9", "123456"] {
            assert_eq!(text.iter().filter(|line| line.contains(label)).count(), 1);
        }
    }

    #[test]
    fn overflowing_sessions_collapse_into_a_plus_note() {
        let (app, _root) = busy_app("overflow");
        // Height 8 leaves three rows: two lanes and the note.
        let text = render(&app, 120, 8);
        assert_eq!(lane_rows(&text).len(), 2, "{text:#?}");
        let note = row_with(&text, "+3");
        assert_eq!(note.trim(), "+3");
        assert!(text.iter().all(|line| !line.contains("+4")));
        // Taller areas show every lane and no note.
        let text = render(&app, 120, 14);
        assert_eq!(lane_rows(&text).len(), 5);
        assert!(
            text.iter().all(|line| !line.trim().starts_with('+')),
            "{text:#?}"
        );
        // The note is centered under the session column, in the ChatGPT header's span.
        let (header, note_row) = (row_with(&render(&app, 120, 8), "ChatGPT").to_string(), note);
        let column = |line: &str, needle: &str| {
            let byte = line.find(needle).expect("needle");
            line[..byte].chars().count()
        };
        let header_center = column(&header, "ChatGPT") + 3;
        let note_center = column(note_row, "+3") + 1;
        assert!(
            header_center.abs_diff(note_center) <= 3,
            "{header}|{note_row}"
        );
    }

    #[test]
    fn short_areas_drop_extras_before_lanes() {
        let (app, _root) = busy_app("heights");
        let at = |height| render(&app, 120, height);
        assert_eq!(at(0).len(), 0);
        let h6 = at(6);
        assert_eq!(h6.len(), 6);
        assert!(h6[0].is_empty(), "blank first: {h6:#?}");
        // Five rows lose the blank; four lose telemetry... in that order.
        let h5 = at(5);
        assert!(!h5[0].is_empty() && h5.iter().any(|line| line.contains("↓REQ")));
        let h4 = at(4);
        assert!(h4.iter().all(|line| !line.contains("↓REQ")));
        assert!(h4.iter().any(|line| line.trim() == "read"), "{h4:#?}");
        let h3 = at(3);
        assert!(h3.iter().all(|line| line.trim() != "read"));
        assert!(h3.iter().any(|line| line.contains("CatDesk")), "{h3:#?}");
        assert_eq!(at(1).len(), 1);
    }

    #[test]
    fn rails_use_the_session_digest_color_and_the_active_lane_glows() {
        // SHA-256 test vector, so colors really derive from the digest.
        assert_eq!(
            session_key("abc")[..4],
            [0xba, 0x78, 0x16, 0xbf],
            "SHA-256(\"abc\") starts with ba7816bf"
        );
        let (mut app, _root) = test_app("glow");
        add_session(&mut app, &id(1), None, None);
        add_session(&mut app, &id(2), None, None);
        // Drain session 2's request animation so only session 1 is in flight.
        for flow in &mut app.flows {
            if flow.flow_id == id(2) {
                flow.anim_queue.clear();
            }
        }
        let flow = app.flows.iter().find(|flow| flow.flow_id == id(1)).unwrap();
        let seg = flow.anim_queue.front().copied().expect("segment");
        let now = seg.started_ms + (seg.ends_ms - seg.started_ms) / 4;
        assert!(flow_lit_count(Some(flow), now, FLOW_ANIM_CELLS) > 0);

        let view = SessionsGraphView::pull(&app, now);
        let lines = sessions_graph_lines(&view, 120, 14, now);
        let strokes = |flow_id: &str| -> Vec<(String, Style)> {
            let label = label_of(&app, flow_id);
            let line = lines
                .iter()
                .find(|line| line.to_string().contains(&label))
                .expect("lane row");
            line.spans
                .iter()
                .filter(|span| span.content.starts_with('─'))
                .map(|span| (span.content.to_string(), span.style))
                .collect()
        };
        let rail = |flow_id: &str| Style::default().fg(session_color(&session_key(flow_id)));
        let glow = |flow_id: &str| glow_style(session_color(&session_key(flow_id)));

        // The idle lane keeps its own rail color on every stroke.
        let idle = strokes(&id(2));
        assert!(!idle.is_empty());
        assert!(
            idle.iter().all(|(_, style)| *style == rail(&id(2))),
            "{idle:?}"
        );
        // The active lane sweeps left to right in the brightened rail color.
        let active = strokes(&id(1));
        assert_eq!(active[0].1, glow(&id(1)), "{active:?}");
        assert!(
            active[0].0.chars().count() < 20,
            "sweep is partial: {active:?}"
        );
        assert!(
            active[1..].iter().all(|(_, style)| *style == rail(&id(1))),
            "{active:?}"
        );
        assert_ne!(rail(&id(1)).fg, rail(&id(2)).fg);
        assert_ne!(glow(&id(1)).fg, rail(&id(1)).fg);
        assert!(glow(&id(1)).add_modifier == Modifier::BOLD);

        // A response sweeps right to left: the right-hand stroke glows first.
        let (mut app, _root) = test_app("glow-back");
        add_session_going(&mut app, &id(1), FlowDirection::Backward);
        let flow = &app.flows[0];
        let seg = flow.anim_queue.front().copied().expect("segment");
        let now = seg.started_ms + (seg.ends_ms - seg.started_ms) / 4;
        let view = SessionsGraphView::pull(&app, now);
        let lines = sessions_graph_lines(&view, 120, 14, now);
        let line = lines
            .iter()
            .find(|line| line.to_string().contains(&label_of(&app, &id(1))))
            .expect("lane row");
        let strokes: Vec<_> = line
            .spans
            .iter()
            .filter(|span| span.content.starts_with('─'))
            .collect();
        let last = strokes.last().expect("stroke");
        assert_eq!(last.style, glow(&id(1)), "{strokes:?}");
        assert_eq!(strokes[0].style, rail(&id(1)), "{strokes:?}");
    }

    #[test]
    fn rail_color_ignores_other_sessions() {
        let (mut app, _root) = test_app("stable-color");
        add_session(&mut app, &id(1), None, None);
        let color = |app: &AppState| {
            SessionsGraphView::pull(app, 0)
                .sessions
                .iter()
                .find(|session| session.key == session_key(&id(1)))
                .map(|session| session_color(&session.key))
        };
        let alone = color(&app);
        add_session(&mut app, &id(2), Some("repo-a"), None);
        add_session(&mut app, &id(3), None, None);
        assert_eq!(color(&app), alone);
        let keys: std::collections::HashSet<_> = (1..40).map(|n| session_key(&id(n))).collect();
        assert_eq!(keys.len(), 39);
        // Rails stay muted: no channel below the low floor or above the cap.
        for key in &keys {
            let Color::Rgb(r, g, b) = session_color(key) else {
                panic!("rail colors are RGB");
            };
            assert!(
                [r, g, b]
                    .iter()
                    .all(|channel| (83..=83 + 18 + 49).contains(channel))
            );
        }
    }

    #[test]
    fn lanes_keep_their_row_when_a_flow_becomes_the_most_recent() {
        let (mut app, _root) = busy_app("stable-rows");
        let before = render(&app, 120, 14);
        // A new request on the oldest flow moves it to the front of app.flows.
        add_session_going(&mut app, &id(1), FlowDirection::Forward);
        assert_eq!(app.flows[0].flow_id, id(1));
        let after = render(&app, 120, 14);
        let rails = |text: &[String]| {
            lane_rows(text)
                .iter()
                .map(|line| {
                    line.split('├')
                        .nth(1)
                        .unwrap_or_default()
                        .trim()
                        .to_string()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(rails(&before), rails(&after));
    }

    #[test]
    fn clearing_or_closing_a_session_moves_or_removes_its_lane() {
        let (mut app, _root) = test_app("clearing");
        add_session(&mut app, &id(1), Some("repo-a"), None);
        add_session(&mut app, &id(2), Some("repo-a"), None);
        let text = render(&app, 120, 14);
        assert!(text.iter().any(|line| line.contains("repo-a")));
        assert!(text.iter().all(|line| !line.contains("workspace")));

        // Clearing one session's project moves its lane to the workspace group.
        clear_project(&app, &id(1), "/work/repo-a");
        let text = render(&app, 120, 14);
        let lanes = lane_rows(&text);
        assert_eq!(lanes.len(), 2);
        assert!(
            lanes[0].contains("workspace") && lanes[1].contains("repo-a"),
            "{text:#?}"
        );

        // Clearing the other one leaves a single workspace group.
        clear_project(&app, &id(2), "/work/repo-a");
        let text = render(&app, 120, 14);
        assert!(
            text.iter().all(|line| !line.contains("repo-a")),
            "{text:#?}"
        );
        assert_eq!(
            text.iter()
                .filter(|line| line.contains("workspace"))
                .count(),
            1
        );

        // A closing flow leaves the graph even though its lane is still animating out.
        app.begin_flow_close(&id(1));
        let text = render(&app, 120, 14);
        assert_eq!(lane_rows(&text).len(), 1, "{text:#?}");
        app.begin_flow_close(&id(2));
        let text = render(&app, 120, 14);
        assert!(lane_rows(&text).is_empty());
        assert!(text.join("\n").contains("Your computer"));
    }

    #[test]
    fn without_sessions_the_standalone_link_degrades_with_width() {
        let (mut app, _root) = test_app("standalone");
        let full = render(&app, 120, 8);
        assert!(
            row_with(&full, "ChatGPT Web").contains("Your computer"),
            "{full:#?}"
        );
        let all = full.join("\n");
        assert!(all.contains("MCP") && all.contains("NGROK"), "{all}");
        assert!(all.contains("awaiting connection") && all.contains("↓REQ -- ↑RES -- $--"));
        assert!(!all.contains("CatDesk"));

        let medium = render(&app, 36, 8);
        let axes = row_with(&medium, "Web");
        assert!(
            axes.contains("Computer") && !axes.contains("ChatGPT"),
            "{medium:#?}"
        );
        let tiny = render(&app, 25, 8);
        let axes = row_with(&tiny, "Web");
        assert!(
            axes.contains("PC") && !axes.contains("Computer"),
            "{tiny:#?}"
        );
        for width in [25u16, 36, 50, 120] {
            assert!(
                render(&app, width, 8)
                    .iter()
                    .all(|line| line.chars().count() <= usize::from(width))
            );
        }

        // The tool row follows the connection state.
        app.remote_connected = true;
        assert!(render(&app, 120, 8).join("\n").contains("awaiting request"));
        // A routed layout needs room; sessions in a tiny area fall back to the link.
        add_session(&mut app, &id(1), None, None);
        let routed = render(&app, 120, 14).join("\n");
        assert!(routed.contains("CatDesk"));
        let cramped = render(&app, MIN_ROUTED_WIDTH as u16 - 1, 14).join("\n");
        assert!(
            !cramped.contains("CatDesk") && cramped.contains("Web"),
            "{cramped}"
        );
        let fits = render(&app, MIN_ROUTED_WIDTH as u16, 14).join("\n");
        assert!(fits.contains("CatDesk"), "{fits}");
    }

    #[test]
    fn standalone_texts_are_localized() {
        let (mut app, _root) = test_app("zh");
        app.ui_language = UiLanguage::TraditionalChinese;
        let text = render(&app, 120, 8).join("\n");
        assert!(
            text.contains("你的電腦") && text.contains("等待連線"),
            "{text}"
        );
        assert!(text.contains("↓請求 -- ↑回應 -- $--"), "{text}");
        let text = render(&app, 35, 8).join("\n");
        assert!(
            text.contains("電腦") && !text.contains("你的電腦"),
            "{text}"
        );
    }

    #[test]
    fn link_labels_follow_the_mcp_and_tunnel_state() {
        let (mut app, _root) = test_app("link-state");
        add_session(&mut app, &id(1), None, None);
        let label_fg = |app: &AppState, label: &str| {
            let view = SessionsGraphView::pull(app, 0);
            let lines = sessions_graph_lines(&view, 120, 14, 0);
            lines
                .iter()
                .flat_map(|line| &line.spans)
                .find(|span| span.content.trim() == label)
                .and_then(|span| span.style.fg)
                .unwrap_or_else(|| panic!("no {label} label"))
        };
        let palette = TUI_PALETTE;
        app.server_running = false;
        app.ngrok_running = false;
        assert_eq!(label_fg(&app, "MCP"), palette.danger_fg);
        assert_eq!(label_fg(&app, "NGROK"), palette.danger_fg);
        app.server_running = true;
        assert_eq!(label_fg(&app, "MCP"), palette.success_fg);
        assert_eq!(label_fg(&app, "NGROK"), palette.danger_fg);
        app.ngrok_running = true;
        assert_eq!(label_fg(&app, "NGROK"), palette.success_fg);
    }

    #[test]
    fn tool_and_telemetry_lines_follow_the_latest_flow_inside_the_graph_width() {
        let (mut app, _root) = test_app("details");
        add_session(&mut app, &id(1), None, None);
        app.apply_server_ui_event(ServerUiEvent::RecordTurnUsage {
            flow_id: id(1),
            tool_input_tokens: 12,
            tool_output_tokens: 3_400,
            cost: CostEstimate::default(),
        });
        let text = render(&app, 120, 14);
        assert!(text.iter().any(|line| line.trim() == "read"), "{text:#?}");
        let telemetry = row_with(&text, "↓REQ").trim();
        assert!(telemetry.starts_with("↓REQ 12 ↑RES 3.4K"), "{telemetry}");

        // The most recently active flow supplies the tool name.
        app.record_flow(
            &id(2),
            &["tools/call:run_command".to_string()],
            FlowDirection::Forward,
        );
        let text = render(&app, 120, 14);
        assert!(
            text.iter().any(|line| line.trim() == "run_command"),
            "{text:#?}"
        );
        assert!(
            row_with(&text, "↓REQ").contains("↓REQ -- ↑RES -- $--"),
            "{text:#?}"
        );

        // A long tool name is trimmed to the visible graph columns and stays centered on the box.
        let long = format!("tools/call:{}", "x".repeat(200));
        app.record_flow(&id(2), &[long], FlowDirection::Forward);
        let view = SessionsGraphView::pull(&app, 0);
        let lines = sessions_graph_lines(&view, 120, 14, 0);
        let text = texts(&lines);
        let graph = Topology {
            lines: lines[..lines.len() - 2].to_vec(),
            center_x: 0,
        };
        let columns = graph.visible_columns(120);
        let tool = text
            .iter()
            .find(|line| line.contains("xxx"))
            .expect("tool row");
        assert!(tool.trim_end().ends_with("..."), "{tool}");
        let start = tool.chars().position(|ch| ch == 'x').expect("x");
        let end = tool.trim_end().chars().count();
        assert!(
            start >= columns.start && end <= columns.end,
            "{columns:?} {tool}"
        );
        let box_center = text
            .iter()
            .find_map(|line| line.chars().position(|ch| ch == '╰'))
            .expect("box")
            + 5;
        assert!((start + end).abs_diff(2 * box_center) <= 2, "{tool}");
    }

    #[test]
    fn same_named_projects_get_a_short_hash_only_when_they_collide() {
        let (mut app, _root) = test_app("collide");
        add_session(&mut app, &id(1), None, None);
        add_session_going(&mut app, &id(2), FlowDirection::Forward);
        add_session_going(&mut app, &id(3), FlowDirection::Forward);
        add_session_going(&mut app, &id(4), FlowDirection::Forward);
        set_project(&app, &id(2), "/work/one/app");
        set_project(&app, &id(3), "/work/two/app");
        set_project(&app, &id(4), "/work/solo");
        let (tag_two, tag_three) = (tag_of(&app, &id(2)), tag_of(&app, &id(3)));
        assert_ne!(tag_two, tag_three);
        let text = render(&app, 120, 14).join("\n");
        assert!(
            text.contains(&format!("app{tag_two}")) && text.contains(&format!("app{tag_three}")),
            "{text}"
        );
        assert!(text.contains("solo") && !text.contains("solo~"), "{text}");
        assert!(
            text.contains("workspace") && !text.contains("workspace~"),
            "{text}"
        );

        // The same project in two sessions is one group, still without a suffix.
        set_project(&app, &id(3), "/work/one/app");
        let text = render(&app, 120, 14).join("\n");
        assert!(text.contains("app") && !text.contains("app~"), "{text}");

        // A project named like the workspace root is told apart from the root group.
        set_project(&app, &id(3), "/elsewhere/workspace");
        let tag = tag_of(&app, &id(3));
        let text = render(&app, 120, 14).join("\n");
        assert!(text.contains(&format!("workspace{tag}")), "{text}");
    }

    #[test]
    fn with_a_single_lane_slot_the_hidden_count_rides_on_that_lane() {
        let (app, _root) = busy_app("single-slot");
        let text = render(&app, 120, 3);
        let lanes = lane_rows(&text);
        assert_eq!(lanes.len(), 1, "{text:#?}");
        assert!(lanes[0].contains(" +4"), "{text:#?}");
        // With room for the separate note row the lane stays clean.
        let text = render(&app, 120, 7);
        assert!(
            lane_rows(&text).iter().all(|line| !line.contains(" +")),
            "{text:#?}"
        );
        assert!(text.iter().any(|line| line.trim() == "+4"), "{text:#?}");
    }

    #[test]
    fn the_hidden_count_is_visible_from_the_narrowest_routed_width_up() {
        let (app, _root) = busy_app("note-widths");
        // One lane slot, five sessions: the note's cells are part of the column plan.
        let narrowest = min_routed_width(5, 1);
        assert!(narrowest > MIN_ROUTED_WIDTH, "the note widens the minimum");
        for width in [narrowest, narrowest + 1, narrowest + 2, 40, 50, 80, 120] {
            let width = width as u16;
            let text = render(&app, width, 3);
            let lanes = lane_rows(&text);
            assert_eq!(lanes.len(), 1, "{width}: {text:#?}");
            assert!(lanes[0].contains(" +4"), "{width}: {text:#?}");
            // The session id next to it is whole, not clipped by the note.
            let first = SessionsGraphView::pull(&app, 0).sessions[0].label.clone();
            assert!(
                lanes[0].contains(&format!("{first} +4")),
                "{width}: {text:#?}"
            );
            assert!(
                text.iter()
                    .all(|line| line.chars().count() <= usize::from(width)),
                "{width}: {text:#?}"
            );
        }
        // One cell below the minimum there is no room for a routed lane at all.
        let text = render(&app, narrowest as u16 - 1, 3);
        assert!(lane_rows(&text).is_empty(), "{text:#?}");
        // Wider counts need wider notes: 12 sessions reserve a digit more.
        assert_eq!(min_routed_width(12, 1), narrowest + 1);
        assert_eq!(min_routed_width(12, 2), MIN_ROUTED_WIDTH);
    }

    #[test]
    fn the_hidden_count_survives_an_id_wider_than_the_column() {
        let (mut app, _root) = test_app("note-wide-id");
        // Colliding digests extend their labels past six characters.
        add_session(&mut app, "session:abcdefghij0000", None, None);
        add_session(&mut app, "session:abcdefghij1111", None, None);
        add_session(&mut app, "session:zzzzzz0000", None, None);
        for width in [40u16, 44, 60] {
            let text = render(&app, width, 3);
            let lanes = lane_rows(&text);
            assert_eq!(lanes.len(), 1, "{width}: {text:#?}");
            assert!(lanes[0].contains(" +2"), "{width}: {text:#?}");
        }
    }

    #[test]
    fn a_collision_tag_survives_trimming_and_groups_follow_identity() {
        let (mut app, _root) = test_app("tag-trim");
        add_session(&mut app, &id(1), None, None);
        add_session_going(&mut app, &id(2), FlowDirection::Forward);
        add_session_going(&mut app, &id(3), FlowDirection::Forward);
        set_project(&app, &id(2), "/work/one/a-rather-long-project-name");
        set_project(&app, &id(3), "/work/two/a-rather-long-project-name");
        let (tag_two, tag_three) = (tag_of(&app, &id(2)), tag_of(&app, &id(3)));
        for width in [50u16, 80, 120] {
            let text = render(&app, width, 14).join("\n");
            assert!(
                text.contains(&tag_two) && text.contains(&tag_three),
                "{width}: {text}"
            );
        }
        // Distinct group ids never merge into one group, whatever the names look like.
        let view = SessionsGraphView::pull(&app, 0);
        let ids: std::collections::HashSet<_> =
            view.sessions.iter().map(|s| s.group_id.clone()).collect();
        assert_eq!(ids.len(), 3);
        let text = render(&app, 120, 14);
        assert_eq!(
            lane_rows(&text).iter().filter(|l| l.contains('│')).count(),
            0
        );
    }

    fn collision_session(label: &str, id: u64) -> SessionView {
        SessionView {
            project: Some(SessionProject {
                label: label.to_string(),
                id,
            }),
            report: None,
        }
    }

    #[test]
    fn the_graph_draws_what_a_snapshot_says_and_nothing_else() {
        let (mut app, _root) = test_app("snapshot");
        add_session_going(&mut app, &id(1), FlowDirection::Forward);
        add_session_going(&mut app, &id(2), FlowDirection::Forward);
        add_session_going(&mut app, &id(3), FlowDirection::Forward);
        let mut views = HashMap::new();
        views.insert(id(1), collision_session("repo-a", 7));
        views.insert(
            id(2),
            SessionView {
                project: None,
                report: Some(("GPT-6.2 Astra".to_string(), WORK)),
            },
        );
        // id(3) has no context at all: expired or evicted.
        let view = SessionsGraphView::from_app(&app, &views, 0);
        let text = texts(&sessions_graph_lines(&view, 120, 14, 0)).join("\n");
        assert!(
            text.contains("repo-a") && text.contains("workspace"),
            "{text}"
        );
        assert!(text.contains("GPT-6.2 Astra"), "{text}");
        let of = |flow_id: &str| {
            view.sessions
                .iter()
                .find(|session| session.key == session_key(flow_id))
                .expect("session")
        };
        assert_eq!(of(&id(1)).group, "repo-a");
        assert_eq!(of(&id(2)).group, "workspace");
        assert_eq!(of(&id(3)).group, "workspace");
        assert_eq!(of(&id(3)).report, None);

        // Without any entries every session sits under the workspace root.
        let empty = SessionsGraphView::from_app(&app, &HashMap::new(), 0);
        assert!(empty.sessions.iter().all(|s| s.group == "workspace"));
    }

    #[test]
    fn pulled_views_follow_the_store_immediately() {
        let (mut app, _root) = test_app("pull");
        add_session(&mut app, &id(1), None, None);
        let group = |app: &AppState| SessionsGraphView::pull(app, 0).sessions[0].group.clone();
        let report = |app: &AppState| SessionsGraphView::pull(app, 0).sessions[0].report.clone();
        assert_eq!(group(&app), "workspace");

        set_project(&app, &id(1), "/work/repo-a");
        assert_eq!(group(&app), "repo-a");
        set_project(&app, &id(1), "/work/repo-b");
        assert_eq!(group(&app), "repo-b");
        set_report(&app, &id(1), "GPT-6.2 Astra", WORK);
        assert_eq!(report(&app), Some(("GPT-6.2 Astra".to_string(), WORK)));
        clear_project(&app, &id(1), "/work/repo-b");
        assert_eq!(group(&app), "workspace");

        // Eviction drops project and report; a re-created context starts clean.
        app.session_contexts.forget(session_ref(&id(1)));
        assert_eq!(report(&app), None);
        set_project(&app, &id(1), "/work/repo-c");
        assert_eq!(group(&app), "repo-c");
        assert_eq!(report(&app), None);
    }

    #[test]
    fn the_whole_project_identity_keeps_groups_apart_though_the_tag_is_short() {
        let (mut app, _root) = test_app("wide-id");
        add_session_going(&mut app, &id(1), FlowDirection::Forward);
        add_session_going(&mut app, &id(2), FlowDirection::Forward);
        // Same name, same last four hex digits, different 64-bit identity.
        let mut views = HashMap::new();
        views.insert(id(1), collision_session("app", 0x1111_0000_0000_abcd));
        views.insert(id(2), collision_session("app", 0x2222_0000_0000_abcd));
        let view = SessionsGraphView::from_app(&app, &views, 0);
        let ids: std::collections::HashSet<_> =
            view.sessions.iter().map(|s| s.group_id.clone()).collect();
        assert_eq!(ids.len(), 2);
        assert!(view.sessions.iter().all(|s| s.group == "app~abcd"));
    }

    #[test]
    fn a_narrow_project_column_keeps_the_collision_suffix_over_the_name() {
        let (mut app, _root) = test_app("narrow-tag");
        add_session_going(&mut app, &id(1), FlowDirection::Forward);
        add_session_going(&mut app, &id(2), FlowDirection::Forward);
        let mut views = HashMap::new();
        views.insert(id(1), collision_session("application", 0x1a2b));
        views.insert(id(2), collision_session("application", 0x3c4d));
        let view = SessionsGraphView::from_app(&app, &views, 0);
        let session = view
            .sessions
            .iter()
            .find(|s| s.group_tag == "~1a2b")
            .expect("tagged session");
        for width in 1..=14usize {
            let shown = fit_group_name(session, width);
            assert!(terminal_cell_width(&shown) <= width, "{width}: {shown:?}");
            if width > 5 {
                assert!(shown.ends_with("~1a2b"), "{width}: {shown:?}");
            } else {
                // Too narrow for the whole tag: its tail still tells the two apart.
                assert!(
                    "~1a2b".ends_with(shown.as_str()) && shown.chars().count() == width.min(5),
                    "{width}: {shown:?}"
                );
            }
        }
        // A name that fits is left alone.
        assert_eq!(fit_group_name(session, 16), "application~1a2b");
    }

    #[test]
    fn box_constants_agree_with_each_other() {
        assert_eq!(terminal_cell_width(BOX_TOP), 11);
        assert_eq!(terminal_cell_width(BOX_BOTTOM), 11);
        assert_eq!(terminal_cell_width(BOX_LABEL), 9);
        assert_eq!(
            terminal_cell_width(BOX_LABEL) + 2,
            terminal_cell_width(BOX_TOP)
        );
        assert_eq!(
            terminal_cell_width("┤") + terminal_cell_width(BOX_LABEL) + terminal_cell_width("├"),
            terminal_cell_width(BOX_TOP)
        );
    }
}
