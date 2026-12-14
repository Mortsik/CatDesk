//! Dashboard layout editor: the per-frame view of where each panel sits, the
//! mouse-driven editor state (resize, dock, hide), and the handles, keys box
//! and restore menu drawn on top of the panels while editing.
//!
//! Geometry itself lives in layout.rs; this module only turns pointer events
//! into layout changes and paints the editing chrome.

use std::time::Instant;

use crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind};
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

use crate::palette::{Palette, TUI_PALETTE};
use crate::state::UiLanguage;
use crate::tui::chrome::{centered_rect, draw_footer_version, rect_contains};
use crate::tui::layout::{
    DashboardGeometry, DashboardLayout, DashboardPreference, Divider, Dock, Panel, SplitAxis,
};
use crate::tui::text::terminal_cell_width;

/// Title brackets of the layout editor blink at this period until the user
/// has dragged a title once.
pub(crate) const LAYOUT_HANDLE_PULSE_MS: u128 = 500;

/// The attached Binagotchy needs a status panel at least this wide.
pub(crate) const ATTACHED_MASCOT_MIN_WIDTH: u16 = 120;

pub(crate) const DASHBOARD_PANELS: [Panel; 4] =
    [Panel::Status, Panel::Router, Panel::Logs, Panel::Mascot];

pub(crate) fn dashboard_panel_label(panel: Panel, language: UiLanguage) -> &'static str {
    match panel {
        Panel::Status => language.text("Status", "狀態"),
        Panel::Router => language.text("Sessions", "工作階段"),
        Panel::Logs => language.text("Logs", "紀錄"),
        Panel::Mascot => "Binagotchy",
    }
}

/// Where the panels sit in the last drawn frame: the tiled geometry when the
/// layout fits, otherwise the classic handles the editor can still grab.
#[derive(Default)]
pub(crate) struct DashboardView {
    /// The dashboard is on screen (not the connect guide or bootstrap).
    pub(crate) available: bool,
    pub(crate) body: Rect,
    /// The Status text area, used to map clicks to status rows.
    pub(crate) status: Rect,
    pub(crate) language: UiLanguage,
    pub(crate) tiled: Option<(DashboardLayout, DashboardGeometry)>,
    pub(crate) classic_height: Option<u16>,
    classic_editable: bool,
    classic_mascot_hidden: bool,
    pub(crate) classic: Option<ClassicDashboardView>,
    mascot_hits: Option<DashboardGeometry>,
    mascot_seed: Option<DashboardLayout>,
    pub(crate) attached_divider: Option<AttachedMascotDivider>,
    /// A Binagotchy (attached or detached) was drawn in this frame, so the
    /// event loop has to keep redrawing for its animation.
    pub(crate) mascot_rendered: bool,
}

pub(crate) struct AttachedMascotDivider {
    pub(crate) area: Rect,
    pub(crate) total_width: u16,
    pub(crate) mascot_width: u16,
}

pub(crate) struct ClassicDashboardView {
    pub(crate) geometry: DashboardGeometry,
    pub(crate) divider: Rect,
    status_height: u16,
    seed: Option<DashboardLayout>,
}

/// What draw_ui needs from the event loop: the saved preference, the open
/// editor (if any), and the slot that receives the frame's view.
pub(crate) struct DashboardPresentation<'a> {
    pub(crate) saved: Option<&'a DashboardPreference>,
    pub(crate) editor: Option<&'a DashboardEditor>,
    pub(crate) view: &'a mut DashboardView,
}

#[derive(Default)]
pub(crate) struct DashboardEditor {
    pub(crate) draft: Option<DashboardPreference>,
    pub(crate) drag: Option<DashboardDrag>,
    pub(crate) pointer: Option<(u16, u16)>,
    pub(crate) title_hint_started_at: Option<Instant>,
    pub(crate) add_panel_menu: bool,
}

pub(crate) enum DashboardDrag {
    Move(Panel),
    Hide(Panel),
    Resize {
        divider: Divider,
        layout: DashboardLayout,
        before: Option<DashboardPreference>,
    },
    ResizeClassic {
        original_height: u16,
        before: Option<DashboardPreference>,
    },
    ResizeAttachedMascot {
        start_column: u16,
        total_width: u16,
        original_width: u16,
        before: Option<DashboardPreference>,
    },
}

impl DashboardView {
    pub(crate) fn place(
        body: Rect,
        available: bool,
        saved: Option<&DashboardPreference>,
        editor: Option<&DashboardEditor>,
    ) -> Self {
        let requested = match editor {
            Some(editor) => editor.draft.as_ref(),
            None => saved,
        };
        let mut view = Self {
            available,
            body,
            ..Self::default()
        };
        if available {
            match requested {
                Some(DashboardPreference::Tiled(layout)) => {
                    view.tiled = layout
                        .geometry(body)
                        .map(|geometry| (layout.clone(), geometry));
                }
                requested => {
                    view.classic_height =
                        requested.and_then(|pref| pref.classic_status_height(body.height));
                    view.classic_editable = editor.is_some();
                    view.classic_mascot_hidden =
                        requested.is_some_and(|preference| !preference.allows_attached_mascot());
                }
            }
        }
        view
    }

    pub(crate) fn panel(&self, panel: Panel) -> Option<Rect> {
        self.tiled.as_ref()?.1.panel(panel)
    }

    pub(crate) fn editable_geometry(&self) -> Option<&DashboardGeometry> {
        self.mascot_hits
            .as_ref()
            .or_else(|| self.tiled.as_ref().map(|(_, geometry)| geometry))
            .or_else(|| self.classic.as_ref().map(|classic| &classic.geometry))
    }

    fn layout_seed(&self) -> Option<&DashboardLayout> {
        self.tiled
            .as_ref()
            .map(|(layout, _)| layout)
            .or_else(|| self.classic.as_ref()?.seed.as_ref())
    }

    pub(crate) fn set_attached_mascot_handle(&mut self, area: Rect, total_width: u16) {
        if area.height >= 3 && total_width >= 56 {
            // The two adjacent frame columns form the divider. Leave both title corners alone.
            self.attached_divider = Some(AttachedMascotDivider {
                area: Rect::new(area.x.saturating_sub(1), area.y + 1, 2, area.height - 2),
                total_width,
                mascot_width: area.width,
            });
        }
        if let Some(geometry) = self.editable_geometry() {
            self.mascot_hits = Some(geometry.with_attached_mascot(area));
        }
        if let Some(mut seed) = self.layout_seed().cloned()
            && seed.add_attached_mascot(self.body, area.width)
        {
            // Only use the detached seed after a completed docking operation.
            self.mascot_seed = Some(seed);
        }
    }

    pub(crate) fn close_area(&self, panel: Panel) -> Option<Rect> {
        let geometry = self.editable_geometry()?;
        if DASHBOARD_PANELS
            .iter()
            .filter(|&&id| geometry.panel(id).is_some())
            .count()
            <= 1
        {
            return None;
        }
        let area = geometry.panel(panel)?;
        let title_width =
            terminal_cell_width(dashboard_panel_label(panel, self.language)) as u16 + 4;
        let x = area.x + 2 + title_width;
        (x.saturating_add(3) < area.right()).then(|| Rect::new(x, area.y, 3, 1))
    }

    pub(crate) fn close_at(&self, column: u16, row: u16) -> Option<Panel> {
        DASHBOARD_PANELS.into_iter().find(|&panel| {
            self.close_area(panel)
                .is_some_and(|area| rect_contains(area, column, row))
        })
    }

    pub(crate) fn can_dock(&self) -> bool {
        self.layout_seed().is_some()
            && self.editable_geometry().is_some_and(|geometry| {
                DASHBOARD_PANELS
                    .iter()
                    .filter(|&&panel| geometry.panel(panel).is_some())
                    .take(2)
                    .count()
                    == 2
            })
    }

    /// Record the classic (non-tiled) editing handles. The status panel
    /// starts at the top of the body, so its height is the divider position;
    /// whatever sits between the status and the logs (the keys box) is not
    /// part of the panels and does not shift the stacked seed.
    pub(crate) fn set_classic_handles(
        &mut self,
        status: Rect,
        logs: Rect,
        router_start: Option<u16>,
    ) {
        let status_height = status.bottom().saturating_sub(self.body.y);
        if !self.classic_editable || status.width < 10 || logs.height < 3 || status_height < 12 {
            return;
        }
        let router = router_start
            .filter(|&y| y > status.y && y < status.bottom().saturating_sub(1))
            .map_or(Rect::default(), |y| Rect {
                y,
                height: status.bottom() - 1 - y,
                ..status
            });
        let status_region = if router.height > 0 {
            Rect {
                height: router.y - status.y,
                ..status
            }
        } else {
            status
        };
        let divider = Rect::new(self.body.x, status.bottom() - 1, self.body.width, 1);
        let split_y = if router.height > 0 {
            router.y
        } else {
            status.y + status.height / 2
        };
        self.classic = Some(ClassicDashboardView {
            geometry: DashboardGeometry::for_classic(status_region, router, logs),
            divider,
            status_height,
            seed: DashboardLayout::from_stacked_positions(self.body, split_y, status.bottom()).map(
                |mut layout| {
                    if self.classic_mascot_hidden {
                        layout.remove_panel(Panel::Mascot);
                    }
                    layout
                },
            ),
        });
    }
}

/// What a key press did to the editor, for the event loop to act on.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EditorKey {
    /// Consumed; nothing for the caller to do.
    Handled,
    /// Leave the editor and discard the draft.
    Close,
    /// Persist this draft (None clears the saved preference), then leave
    /// the editor once the save succeeded.
    Save(Option<DashboardPreference>),
    /// The panel does not fit the terminal right now.
    CannotRestore,
}

impl DashboardEditor {
    /// Open the editor on the saved preference. The title brackets pulse
    /// until the user has dragged a title once.
    pub(crate) fn open(
        saved: Option<&DashboardPreference>,
        title_drag_seen: bool,
        now: Instant,
    ) -> Self {
        Self {
            draft: saved.cloned(),
            title_hint_started_at: (!title_drag_seen).then_some(now),
            ..Self::default()
        }
    }

    /// Keyboard handling while the editor is open: l saves, Esc discards,
    /// r resets to the default layout, a opens the restore-panel menu.
    pub(crate) fn key(
        &mut self,
        view: &DashboardView,
        code: KeyCode,
        saved: Option<&DashboardPreference>,
    ) -> EditorKey {
        if self.add_panel_menu {
            match code {
                KeyCode::Esc | KeyCode::Char('a' | 'A') => self.add_panel_menu = false,
                KeyCode::Char(digit @ '1'..='4') => {
                    let index = digit as usize - '1' as usize;
                    if let Some(panel) = self.hidden_panels().get(index).copied() {
                        if self.restore_panel(view, panel) {
                            self.add_panel_menu = false;
                        } else {
                            return EditorKey::CannotRestore;
                        }
                    }
                }
                _ => {}
            }
            return EditorKey::Handled;
        }
        match code {
            KeyCode::Esc => return EditorKey::Close,
            KeyCode::Char('a' | 'A') if !self.hidden_panels().is_empty() => {
                self.cancel_drag();
                self.add_panel_menu = true;
            }
            KeyCode::Char('r' | 'R') => {
                self.cancel_drag();
                self.draft = None;
            }
            KeyCode::Char('l' | 'L') => {
                // Nothing changed: closing is all there is to do.
                return if self.draft.as_ref() == saved {
                    EditorKey::Close
                } else {
                    EditorKey::Save(self.draft.clone())
                };
            }
            _ => {}
        }
        EditorKey::Handled
    }

    pub(crate) fn title_hint_is_bright(&self, now: Instant) -> bool {
        self.title_hint_started_at
            .and_then(|start| now.checked_duration_since(start))
            .is_some_and(|elapsed| (elapsed.as_millis() / LAYOUT_HANDLE_PULSE_MS) % 2 == 0)
    }

    pub(crate) fn cancel_drag(&mut self) {
        match self.drag.take() {
            Some(
                DashboardDrag::Resize { before, .. }
                | DashboardDrag::ResizeClassic { before, .. }
                | DashboardDrag::ResizeAttachedMascot { before, .. },
            ) => {
                self.draft = before;
            }
            _ => {}
        }
        self.pointer = None;
    }

    pub(crate) fn hidden_panels(&self) -> Vec<Panel> {
        self.draft
            .as_ref()
            .map(DashboardPreference::hidden_panels)
            .unwrap_or_default()
    }

    pub(crate) fn hide_panel(&mut self, view: &DashboardView, panel: Panel) -> bool {
        if view.close_area(panel).is_none() {
            return false;
        }
        if panel == Panel::Mascot && view.panel(Panel::Mascot).is_none() {
            self.draft =
                DashboardPreference::with_attached_mascot_hidden(self.draft.as_ref(), true);
            return true;
        }
        let mut layout = view
            .mascot_seed
            .as_ref()
            .or_else(|| view.layout_seed())
            .cloned()
            .unwrap_or_else(DashboardLayout::stacked);
        if !layout.remove_panel(panel) || layout.geometry(view.body).is_none() {
            return false;
        }
        self.draft = Some(DashboardPreference::Tiled(layout));
        true
    }

    pub(crate) fn restore_panel(&mut self, view: &DashboardView, panel: Panel) -> bool {
        if !self.hidden_panels().contains(&panel) || !view.available {
            return false;
        }
        if let Some(DashboardPreference::Tiled(layout)) = self.draft.as_ref() {
            let mut layout = layout.clone();
            if !layout.restore_panel(panel, view.body) {
                return false;
            }
            self.draft = Some(DashboardPreference::Tiled(layout));
            return true;
        }
        // The attached mascot only shows beside a Status wide enough for it;
        // restoring it where it cannot be seen would silently do nothing.
        if panel == Panel::Mascot && view.body.width >= ATTACHED_MASCOT_MIN_WIDTH {
            self.draft =
                DashboardPreference::with_attached_mascot_hidden(self.draft.as_ref(), false);
            return true;
        }
        false
    }

    fn dock_at(
        view: &DashboardView,
        source: Panel,
        column: u16,
        row: u16,
    ) -> Option<(DashboardLayout, Panel, Dock)> {
        let (target, dock) = view.editable_geometry()?.drop_target(source, column, row)?;
        let mut candidate = view
            .mascot_seed
            .as_ref()
            .or_else(|| view.layout_seed())?
            .clone();
        if candidate.dock(source, target, dock) && candidate.geometry(view.body).is_some() {
            Some((candidate, target, dock))
        } else {
            None
        }
    }

    /// Feed one mouse event. Returns true when a title was really dragged
    /// (the pointer moved), which ends the title-pulse hint.
    pub(crate) fn mouse(&mut self, view: &DashboardView, mouse: MouseEvent) -> bool {
        if self.add_panel_menu {
            return false;
        }
        let (column, row) = (mouse.column, mouse.row);
        let previous = self.pointer.replace((column, row));
        let Some(geometry) = view.editable_geometry() else {
            self.cancel_drag();
            return false;
        };
        let moved_title = matches!(self.drag, Some(DashboardDrag::Move(_)))
            && matches!(
                mouse.kind,
                MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
            )
            && previous != Some((column, row));
        if moved_title {
            self.title_hint_started_at = None;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.drag = if let Some(panel) = view.close_at(column, row) {
                    Some(DashboardDrag::Hide(panel))
                } else if let Some(divider) = &view.attached_divider
                    && rect_contains(divider.area, column, row)
                {
                    Some(DashboardDrag::ResizeAttachedMascot {
                        start_column: column,
                        total_width: divider.total_width,
                        original_width: divider.mascot_width,
                        before: self.draft.clone(),
                    })
                } else if let Some(classic) = &view.classic
                    && rect_contains(classic.divider, column, row)
                {
                    Some(DashboardDrag::ResizeClassic {
                        original_height: classic.status_height,
                        before: self.draft.clone(),
                    })
                } else if let Some((layout, _)) = &view.tiled
                    && let Some(divider) = geometry.divider_at(column, row)
                {
                    Some(DashboardDrag::Resize {
                        divider,
                        layout: layout.clone(),
                        before: self.draft.clone(),
                    })
                } else if view.can_dock() {
                    geometry.title_at(column, row).map(DashboardDrag::Move)
                } else {
                    None
                };
            }
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left) => {
                let released = matches!(mouse.kind, MouseEventKind::Up(MouseButton::Left));
                match &self.drag {
                    Some(DashboardDrag::Hide(panel)) if released => {
                        if view.close_at(column, row) == Some(*panel) {
                            self.hide_panel(view, *panel);
                        }
                    }
                    Some(DashboardDrag::Hide(panel))
                        if view.close_at(column, row) != Some(*panel) =>
                    {
                        self.drag = None;
                    }
                    Some(DashboardDrag::Move(panel)) if released => {
                        if let Some((candidate, _, _)) = Self::dock_at(view, *panel, column, row) {
                            self.draft = Some(DashboardPreference::Tiled(candidate));
                        }
                    }
                    Some(DashboardDrag::Resize {
                        divider,
                        layout,
                        before,
                    }) => {
                        let mut candidate = layout.clone();
                        self.draft = if candidate.resize(divider, column, row) {
                            Some(DashboardPreference::Tiled(candidate))
                        } else {
                            before.clone()
                        };
                    }
                    Some(DashboardDrag::ResizeClassic {
                        original_height,
                        before,
                    }) => {
                        let height = row.saturating_sub(view.body.y).saturating_add(1);
                        let candidate = if before.is_some() {
                            DashboardPreference::with_classic_height(
                                before.as_ref(),
                                view.body.height,
                                height,
                            )
                        } else {
                            DashboardPreference::classic_from_height(view.body.height, height)
                        };
                        self.draft = candidate
                            .filter(|pref| {
                                pref.classic_status_height(view.body.height)
                                    != Some(*original_height)
                            })
                            .or_else(|| before.clone());
                    }
                    Some(DashboardDrag::ResizeAttachedMascot {
                        start_column,
                        total_width,
                        original_width,
                        before,
                    }) => {
                        let requested = (i32::from(*original_width) + i32::from(*start_column)
                            - i32::from(column))
                        .clamp(0, i32::from(u16::MAX))
                            as u16;
                        let candidate = DashboardPreference::with_attached_mascot_width(
                            before.as_ref(),
                            *total_width,
                            requested,
                        );
                        self.draft = candidate
                            .filter(|pref| {
                                pref.attached_mascot_width(*total_width) != Some(*original_width)
                            })
                            .or_else(|| before.clone());
                    }
                    _ => {}
                }
                if released {
                    self.drag = None;
                }
            }
            _ => {}
        }
        moved_title
    }
}

pub(crate) fn draw_layout_editor_handles(
    f: &mut Frame,
    view: &DashboardView,
    editor: &DashboardEditor,
    language: UiLanguage,
    now: Instant,
) {
    let Some(geometry) = view.editable_geometry() else {
        return;
    };
    let palette = TUI_PALETTE;
    let source = match &editor.drag {
        Some(DashboardDrag::Move(panel)) => Some(*panel),
        _ => None,
    };
    let target = source.and_then(|source| {
        let (column, row) = editor.pointer?;
        DashboardEditor::dock_at(view, source, column, row).map(|(_, target, dock)| (target, dock))
    });
    let active_style = Style::default()
        .fg(palette.selection_fg)
        .bg(palette.selection_bg);
    let handle_style = Style::default().fg(palette.info_fg);
    let can_dock = view.can_dock();
    for panel in DASHBOARD_PANELS {
        if can_dock && let Some(area) = geometry.panel(panel) {
            let label = dashboard_panel_label(panel, language);
            let moving = source == Some(panel);
            // Blink just the outline. Keep the title visible at all times.
            let outline = if moving || editor.title_hint_is_bright(now) {
                active_style.add_modifier(Modifier::BOLD)
            } else {
                handle_style
            };
            let label_style = if moving {
                active_style
            } else {
                Style::default().fg(palette.title_fg)
            };
            let title = Line::from(vec![
                Span::styled("[ ", outline),
                Span::styled(label, label_style),
                Span::styled(" ]", outline),
            ]);
            let width = title.width() as u16;
            if area.width.saturating_sub(2) >= width {
                // Clear first: a wide-glyph block title underneath would
                // otherwise leave stale half-cells that swallow the new label.
                let title_area = Rect::new(area.x + 1, area.y, width, 1);
                f.render_widget(Clear, title_area);
                f.render_widget(Paragraph::new(title), title_area);
            }
        }
        if let Some(close) = view.close_area(panel) {
            let hovered = editor
                .pointer
                .is_some_and(|(column, row)| rect_contains(close, column, row));
            let style = if hovered { active_style } else { handle_style };
            f.render_widget(Paragraph::new(Line::styled("[×]", style)), close);
        }
    }
    let idle_divider = Style::default().fg(palette.border_fg);
    let divider_style = |area: Rect, being_resized: bool| {
        if being_resized
            || (editor.drag.is_none()
                && editor
                    .pointer
                    .is_some_and(|(column, row)| rect_contains(area, column, row)))
        {
            active_style
        } else {
            idle_divider
        }
    };
    if let Some(attached) = &view.attached_divider {
        let resizing = matches!(
            editor.drag,
            Some(DashboardDrag::ResizeAttachedMascot { .. })
        );
        f.buffer_mut()
            .set_style(attached.area, divider_style(attached.area, resizing));
    }
    if let Some(classic) = &view.classic {
        let resizing = matches!(editor.drag, Some(DashboardDrag::ResizeClassic { .. }));
        f.buffer_mut()
            .set_style(classic.divider, divider_style(classic.divider, resizing));
    }
    for divider in &geometry.dividers {
        let area = divider.area;
        let resizing = matches!(&editor.drag, Some(DashboardDrag::Resize { divider: held, .. })
            if held.same_split(divider));
        let style = divider_style(area, resizing);
        let symbol = match divider.axis {
            SplitAxis::Horizontal => "│",
            SplitAxis::Vertical => "─",
        };
        for row in area.y..area.bottom() {
            for column in area.x..area.right() {
                if let Some(cell) = f.buffer_mut().cell_mut((column, row)) {
                    cell.set_symbol(symbol).set_style(style);
                }
            }
        }
    }
    if let Some((panel, side)) = target
        && let Some(area) = geometry.panel(panel)
    {
        let highlight = match side {
            Dock::Center | Dock::Top => Rect { height: 1, ..area },
            Dock::Bottom => Rect {
                y: area.bottom() - 1,
                height: 1,
                ..area
            },
            Dock::Left => Rect { width: 1, ..area },
            Dock::Right => Rect {
                x: area.right() - 1,
                width: 1,
                ..area
            },
        };
        f.buffer_mut().set_style(highlight, active_style);
    }
}

pub(crate) fn draw_restore_dashboard_panel_menu(
    f: &mut Frame,
    editor: &DashboardEditor,
    language: UiLanguage,
) {
    let panels = editor.hidden_panels();
    if !editor.add_panel_menu || panels.is_empty() {
        return;
    }
    let palette = TUI_PALETTE;
    let area = centered_rect(44, panels.len() as u16 + 4, f.area());
    let block = Block::bordered()
        .title(language.text(" Add panel ", " 加回面板 "))
        .border_type(palette.border_type)
        .border_style(Style::default().fg(palette.info_fg));
    let key = Style::default()
        .fg(palette.key_fg)
        .add_modifier(Modifier::BOLD);
    let mut options = panels
        .into_iter()
        .enumerate()
        .map(|(index, panel)| {
            Line::from(vec![
                Span::raw(" "),
                Span::styled(format!("[{}] ", index + 1), key),
                Span::raw(dashboard_panel_label(panel, language)),
            ])
        })
        .collect::<Vec<_>>();
    options.push(Line::from(""));
    options.push(Line::from(vec![
        Span::raw(" "),
        Span::styled("[Esc] ", key),
        Span::raw(language.text("Back", "返回")),
    ]));
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(options).block(block), area);
}

/// One shortcut: the key hint and its label (the label starts with a space).
type Shortcut = (&'static str, &'static str);

fn shortcut_line(
    shortcuts: &[Shortcut],
    lead: &'static str,
    gap: &'static str,
    palette: &Palette,
) -> Line<'static> {
    let mut spans = vec![Span::raw(lead)];
    for (index, (key, label)) in shortcuts.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(gap));
        }
        let style = if *key == "[q]" {
            Style::default().fg(palette.danger_fg)
        } else {
            Style::default().fg(palette.key_fg)
        };
        spans.push(Span::styled(*key, style));
        spans.push(Span::raw(*label));
    }
    Line::from(spans)
}

/// The dashboard keys line for the available width: full labels first, then
/// shorter labels, then bare key hints.
fn keys_shortcut_line(
    language: UiLanguage,
    layout_available: bool,
    width: usize,
    palette: &Palette,
) -> Line<'static> {
    let layout = [("[l]", language.text(" Layout", " 版面"))];
    let with_layout = |mut shortcuts: Vec<Shortcut>| {
        if layout_available {
            shortcuts.extend(layout);
        }
        shortcuts
    };
    let base = |scroll: &'static str, export: (&'static str, &'static str)| -> Vec<Shortcut> {
        vec![
            ("[q]", language.text(" Quit", " 離開")),
            (scroll, language.text(" Scroll", " 捲動")),
            ("[End]", language.text(" Latest", " 最新")),
            export,
            // One short label for both history states keeps the bar compact.
            ("[u]", language.text(" History", " 用量歷史")),
        ]
    };
    let export_long = ("[e]", language.text(" Export logs", " 匯出紀錄"));
    let export_short = ("[e]", language.text(" Export", " 匯出"));
    let candidates = [
        shortcut_line(
            &with_layout(base("[Up/Down/Wheel]", export_long)),
            "  ",
            "  ",
            palette,
        ),
        shortcut_line(
            &with_layout(base("[Up/Down/Wheel]", export_short)),
            "  ",
            "  ",
            palette,
        ),
        shortcut_line(
            &with_layout(base("[↑↓/Wheel]", export_short)),
            "  ",
            "  ",
            palette,
        ),
        shortcut_line(
            &with_layout(base("[↑↓/Wheel]", export_short)),
            "  ",
            " ",
            palette,
        ),
        shortcut_line(&with_layout(base("[↑↓]", export_short)), "", " ", palette),
    ];
    let key = Style::default().fg(palette.key_fg);
    let (compact, tiny) = if layout_available {
        (
            "[q] [Up/Down/Wheel] [End] [e] [u] [l]",
            "[q] [↑↓] [End] [e] [u] [l]",
        )
    } else {
        (
            "[q] [Up/Down/Wheel] [End] [e] [u]",
            "[q] [↑↓] [End] [e] [u]",
        )
    };
    for line in candidates {
        if line.width() <= width {
            return line;
        }
    }
    let hints = if width >= terminal_cell_width(compact) {
        compact
    } else {
        tiny
    };
    Line::styled(hints, key)
}

/// The box between the panels and the logs (classic) or below the body
/// (tiled): the keys, or the editor's own actions while editing.
pub(crate) fn draw_keys_footer(
    f: &mut Frame,
    area: Rect,
    palette: &Palette,
    language: UiLanguage,
    view: &DashboardView,
    editor: Option<&DashboardEditor>,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let editing = editor.is_some();
    let title = if editing {
        language.text(" Edit layout ", " 編輯版面 ")
    } else {
        language.text(" Keys ", " 按鍵 ")
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(palette.border_type)
        .border_style(Style::default().fg(palette.border_fg));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let row = Rect { height: 1, ..inner };
    let key = Style::default().fg(palette.key_fg);
    let width = usize::from(row.width);
    if let Some(editor) = editor {
        let can_add = !editor.hidden_panels().is_empty();
        let detail = if view.can_dock() {
            language.text(
                "Drag titles to move, dividers to resize  [×] Hide",
                "拖標題移動，拖分隔線調整大小  [×] 隱藏",
            )
        } else if view.attached_divider.is_some()
            || view.classic.is_some()
            || view
                .editable_geometry()
                .is_some_and(|geometry| !geometry.dividers.is_empty())
        {
            language.text("Drag the divider to resize", "拖分隔線調整大小")
        } else if view.editable_geometry().is_some() {
            language.text("Keep one panel visible", "至少保留一個面板")
        } else if view.available {
            language.text("Enlarge the terminal", "請放大終端視窗")
        } else {
            language.text("Layout editing paused", "版面編輯暫停")
        };
        let mut actions = vec![
            Span::raw("  "),
            Span::styled("[l]", key),
            Span::raw(language.text(" Save  ", " 儲存  ")),
            Span::styled("[Esc]", key),
            Span::raw(language.text(" Cancel  ", " 取消  ")),
            Span::styled("[r]", key),
            Span::raw(language.text(" Reset", " 還原")),
        ];
        if can_add {
            actions.extend([
                Span::raw("  "),
                Span::styled("[a]", key),
                Span::raw(language.text(" Add panel", " 加回面板")),
            ]);
        }
        let compact = if can_add {
            "[l] [Esc] [r] [a]"
        } else {
            "[l] [Esc] [r]"
        };
        let mut detailed = actions.clone();
        detailed.push(Span::raw("  "));
        detailed.push(Span::styled(
            detail,
            Style::default().fg(palette.secondary_fg),
        ));
        let detailed = Line::from(detailed);
        let actions = Line::from(actions);
        let line = if detailed.width() <= width {
            detailed
        } else if view.editable_geometry().is_none() {
            Line::from(vec![
                Span::styled(compact, key),
                Span::raw("  "),
                Span::raw(detail),
            ])
        } else if actions.width() <= width {
            actions
        } else {
            Line::styled(compact, key)
        };
        f.render_widget(Paragraph::new(line), row);
        return;
    }
    let shortcuts = keys_shortcut_line(language, view.available, width, palette);
    let shortcuts_width = shortcuts.width();
    f.render_widget(Paragraph::new(shortcuts), row);
    // Mirror the two-cell left padding of the shortcut text on the right.
    let version_row = Rect {
        width: row.width.saturating_sub(2),
        ..row
    };
    draw_footer_version(f, version_row, palette, shortcuts_width + 1);
}
