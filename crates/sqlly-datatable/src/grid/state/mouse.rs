//! Pointer input: clicks, drag selection, column resizing, hover, header
//! tooltips, and edge scrolling.

use super::*;

impl GridState {
    pub fn toggle_sort(&mut self, col: usize) {
        // Sorting is unsupported in windowed-row mode — only a slice of the
        // set is resident, so a resident-only sort would present wrong data.
        if self.window.is_some() {
            return;
        }
        self.sort = match self.sort {
            Some((c, SortDirection::Ascending)) if c == col => {
                Some((col, SortDirection::Descending))
            }
            Some((c, SortDirection::Descending)) if c == col => None,
            _ => Some((col, SortDirection::Ascending)),
        };
        self.recompute();
    }

    pub fn handle_mouse_down(&mut self, pos: Point<Pixels>, shift: bool) {
        self.handle_mouse_down_with_modifiers(pos, shift, false);
    }

    pub fn handle_mouse_down_with_modifiers(&mut self, pos: Point<Pixels>, shift: bool, cmd: bool) {
        let hit = self.hit_test(pos);
        self.click_pos = Some(pos);
        self.click_hit = Some(hit);
        match hit {
            HitResult::VerticalScrollbar => {
                self.scrollbar_drag = Some(ScrollbarAxis::Vertical);
                self.scroll_to_vbar(f32::from(pos.y));
                self.clear_drag();
            }
            HitResult::HorizontalScrollbar => {
                self.scrollbar_drag = Some(ScrollbarAxis::Horizontal);
                self.scroll_to_hbar(f32::from(pos.x));
                self.clear_drag();
            }
            HitResult::ColumnBorder(col) => {
                self.resizing_col = Some(col);
                self.resize_start_x = f32::from(pos.x);
                self.resize_start_width = self.data.columns[col].width;
                self.clear_drag();
            }
            HitResult::ColumnHeader(col) => {
                if cmd {
                    // Cmd-click toggles the column in/out of the current
                    // column selection set.
                    let mut cols: Vec<usize> = match &self.selection {
                        Selection::Column(c) => vec![*c],
                        Selection::Columns(cs) => cs.clone(),
                        _ => Vec::new(),
                    };
                    if let Some(idx) = cols.iter().position(|&c| c == col) {
                        cols.remove(idx);
                    } else {
                        cols.push(col);
                        cols.sort_unstable();
                    }
                    self.selection = match cols.len() {
                        0 => Selection::None,
                        1 => Selection::Column(cols[0]),
                        _ => Selection::Columns(cols),
                    };
                    self.clear_drag();
                } else {
                    self.selection = Selection::Column(col);
                    // Dragging across headers extends to a column range.
                    self.start_drag(pos);
                    self.drag_start_hit = Some(HitResult::ColumnHeader(col));
                }
            }
            HitResult::SortButton(col) => {
                // Clicking the sort button only toggles sort; it must not
                // change the current selection (the column is not selected).
                self.toggle_sort(col);
                self.clear_drag();
            }
            HitResult::ContextMenuItem(_) => {}
            HitResult::GroupHeader(group) => {
                self.toggle_group(group);
                self.clear_drag();
            }
            HitResult::RowHeader(row) => {
                if cmd {
                    // Cmd-click toggles the row in/out of the current row
                    // selection set.
                    let mut rows: Vec<usize> = match &self.selection {
                        Selection::Row(r) => vec![*r],
                        Selection::RowRange(r1, r2) => (*r1.min(r2)..=*r1.max(r2)).collect(),
                        Selection::Rows(rs) => rs.clone(),
                        _ => Vec::new(),
                    };
                    if let Some(idx) = rows.iter().position(|&r| r == row) {
                        rows.remove(idx);
                    } else {
                        rows.push(row);
                        rows.sort_unstable();
                    }
                    self.selection = match rows.len() {
                        0 => Selection::None,
                        1 => Selection::Row(rows[0]),
                        _ => Selection::Rows(rows),
                    };
                    self.clear_drag();
                    return;
                }
                self.selection = if shift {
                    if let Selection::Row(prev) = self.selection {
                        let (s, e) = (prev, row);
                        Selection::RowRange(s.min(e), s.max(e))
                    } else {
                        Selection::Row(row)
                    }
                } else {
                    Selection::Row(row)
                };
                self.start_drag(pos);
                self.drag_start_hit = Some(HitResult::RowHeader(row));
            }
            HitResult::Cell(row, col) => {
                if cmd {
                    // Cmd-click toggles the individual cell in/out of the
                    // current cell selection set.
                    let mut cells: Vec<(usize, usize)> = match &self.selection {
                        Selection::Cell(r, c) => vec![(*r, *c)],
                        Selection::Cells(cs) => cs.clone(),
                        _ => Vec::new(),
                    };
                    if let Some(idx) = cells.iter().position(|&rc| rc == (row, col)) {
                        cells.remove(idx);
                    } else {
                        cells.push((row, col));
                        cells.sort_unstable();
                    }
                    self.selection = match cells.len() {
                        0 => Selection::None,
                        1 => Selection::Cell(cells[0].0, cells[0].1),
                        _ => Selection::Cells(cells),
                    };
                    self.range_anchor = None;
                    self.range_active = None;
                    self.clear_drag();
                    return;
                }
                self.selection = if shift {
                    // Extend from the existing anchor (Swift: anchor/extent).
                    let anchor = self
                        .range_anchor
                        .or(match self.selection {
                            Selection::Cell(pr, pc) => Some((pr, pc)),
                            _ => None,
                        })
                        .unwrap_or((row, col));
                    self.range_anchor = Some(anchor);
                    self.range_active = Some((row, col));
                    Selection::CellRange(
                        anchor.0.min(row),
                        anchor.1.min(col),
                        anchor.0.max(row),
                        anchor.1.max(col),
                    )
                } else {
                    self.range_anchor = Some((row, col));
                    self.range_active = Some((row, col));
                    Selection::Cell(row, col)
                };
                self.start_drag(pos);
                self.drag_start_hit = Some(HitResult::Cell(row, col));
            }
            HitResult::RowHeaderView(_) | HitResult::RowHeaderEdit(_) => {
                // Row-action icon clicks are dispatched to the host handler —
                // and consumed — by the widget's left-mouse handler before this
                // runs, so they normally never reach selection. Handle them
                // defensively as a no-op that leaves the selection untouched.
                self.clear_drag();
            }
            HitResult::Corner | HitResult::None => {
                self.selection = Selection::None;
                self.range_anchor = None;
                self.range_active = None;
                self.context_menu = None;
                self.close_filter_panel();
                self.clear_drag();
            }
        }
    }

    pub(super) fn start_drag(&mut self, pos: Point<Pixels>) {
        self.is_dragging = false;
        self.drag_start = Some(pos);
        self.scroll_at_click = Some(self.scroll_handle.offset());
        self.last_mouse_pos = Some(pos);
    }

    pub(super) fn clear_drag(&mut self) {
        self.is_dragging = false;
        self.drag_start = None;
        self.drag_start_hit = None;
        self.scroll_at_click = None;
    }

    pub(super) fn drag_world_corners(&self) -> Option<(Point<Pixels>, Point<Pixels>)> {
        let start = self.drag_start?;
        let mouse = self.last_mouse_pos?;
        let click_scroll = self
            .scroll_at_click
            .unwrap_or_else(|| self.scroll_handle.offset());
        let scroll = self.scroll_handle.offset();
        let sx_click: f32 = click_scroll.x.into();
        let sy_click: f32 = click_scroll.y.into();
        let sx: f32 = scroll.x.into();
        let sy: f32 = scroll.y.into();
        let sx0: f32 = start.x.into();
        let sy0: f32 = start.y.into();
        let mx: f32 = mouse.x.into();
        let my: f32 = mouse.y.into();
        let start_world = Point {
            x: px(sx0 + sx_click),
            y: px(sy0 + sy_click),
        };
        let end_world = Point {
            x: px(mx + sx),
            y: px(my + sy),
        };
        Some((start_world, end_world))
    }

    pub fn drag_screen_rect(&self) -> Option<(Point<Pixels>, Point<Pixels>)> {
        if !self.is_dragging {
            return None;
        }
        let (start_world, end_world) = self.drag_world_corners()?;
        let scroll = self.scroll_handle.offset();
        let sx: f32 = scroll.x.into();
        let sy: f32 = scroll.y.into();
        let start_screen = Point {
            x: px(f32::from(start_world.x) - sx),
            y: px(f32::from(start_world.y) - sy),
        };
        let end_screen = Point {
            x: px(f32::from(end_world.x) - sx),
            y: px(f32::from(end_world.y) - sy),
        };
        Some((start_screen, end_screen))
    }

    pub(super) fn update_drag(&mut self) {
        let (start_world, end_world) = match self.drag_world_corners() {
            Some(c) => c,
            None => return,
        };
        if !self.is_dragging {
            let dx = f32::from(end_world.x) - f32::from(start_world.x);
            let dy = f32::from(end_world.y) - f32::from(start_world.y);
            if dx * dx + dy * dy <= 400.0 {
                return;
            }
            self.is_dragging = true;
        }
        let r1 = match self.drag_start_hit {
            Some(h) => h,
            None => return,
        };
        // `end_world` is already grid-relative + scroll (content space), since
        // `drag_start`/`last_mouse_pos` are stored grid-relative. Feed it
        // straight into content hit-testing with a zero scroll delta.
        let r2 = self.hit_test_content(f32::from(end_world.x), f32::from(end_world.y), 0.0, 0.0);
        match (r1, r2) {
            (HitResult::Cell(r1c, c1), HitResult::Cell(r2c, c2)) => {
                self.selection =
                    Selection::CellRange(r1c.min(r2c), c1.min(c2), r1c.max(r2c), c1.max(c2));
            }
            (HitResult::RowHeader(r1r), HitResult::RowHeader(r2r)) => {
                self.selection = Selection::RowRange(r1r.min(r2r), r1r.max(r2r));
            }
            (
                HitResult::ColumnHeader(c1),
                HitResult::ColumnHeader(c2)
                | HitResult::SortButton(c2)
                | HitResult::ColumnBorder(c2),
            ) => {
                self.selection = if c1 == c2 {
                    Selection::Column(c1)
                } else {
                    Selection::Columns((c1.min(c2)..=c1.max(c2)).collect())
                };
            }
            _ => {}
        }
    }

    pub(super) fn update_drag_from_last(&mut self) {
        self.update_drag();
    }

    /// [`Self::handle_mouse_move`], reporting whether anything painted may
    /// have changed. Plain pointer motion over an unchanged hover target
    /// repaints nothing, so the widget skips the notify (and the frame).
    pub(crate) fn handle_mouse_move_repaints(
        &mut self,
        pos: Point<Pixels>,
        pressed_button: Option<MouseButton>,
    ) -> bool {
        let before = (self.hover_hit, self.header_hover.map(|(col, _)| col));
        self.handle_mouse_move(pos, pressed_button);
        pressed_button.is_some()
            || self.is_dragging
            || self.resizing_col.is_some()
            || self.scrollbar_drag.is_some()
            || self.context_menu.is_some()
            || (self.hover_hit, self.header_hover.map(|(col, _)| col)) != before
    }

    pub fn handle_mouse_move(&mut self, pos: Point<Pixels>, pressed_button: Option<MouseButton>) {
        if self.is_dragging && pressed_button != Some(MouseButton::Left) {
            self.handle_mouse_up();
            return;
        }
        if let Some(col) = self.resizing_col {
            if pressed_button != Some(MouseButton::Left) {
                self.resizing_col = None;
                return;
            }
            let new_w =
                (self.resize_start_width + (f32::from(pos.x) - self.resize_start_x)).max(40.0);
            self.data.columns[col].width = new_w;
            return;
        }
        if let Some(axis) = self.scrollbar_drag {
            if pressed_button != Some(MouseButton::Left) {
                self.scrollbar_drag = None;
                return;
            }
            match axis {
                ScrollbarAxis::Vertical => self.scroll_to_vbar(f32::from(pos.y)),
                ScrollbarAxis::Horizontal => self.scroll_to_hbar(f32::from(pos.x)),
            }
            self.last_mouse_pos = Some(pos);
            return;
        }
        self.last_mouse_pos = Some(pos);
        if self.context_menu.is_some() {
            // A menu is open. Hover highlighting is driven by the deferred
            // overlay's per-item `on_mouse_move` handlers (widget.rs), which
            // work even when the pointer is outside the grid's layout bounds.
            // Don't run grid hit-testing or drag logic underneath the menu.
            return;
        }
        self.hover_hit = Some(self.hit_test(pos));
        // Track how long the pointer has rested on one header: entering a
        // header starts the dwell clock, moving to another header restarts
        // it, leaving the header row clears it.
        let header_col = match self.hover_hit {
            Some(HitResult::ColumnHeader(col) | HitResult::SortButton(col)) => Some(col),
            _ => None,
        };
        match (header_col, self.header_hover) {
            (Some(col), Some((prev, _))) if prev == col => {}
            (Some(col), _) => self.header_hover = Some((col, scroll_now())),
            (None, _) => self.header_hover = None,
        }
        if self.drag_start.is_none() {
            return;
        }
        self.update_drag();
    }

    /// The host-configured header tooltip for `col`, when non-empty.
    pub(super) fn header_tooltip_text(&self, col: usize) -> Option<&str> {
        let text = self
            .config
            .column_overrides
            .get(col)?
            .header_tooltip
            .as_deref()?;
        (!text.is_empty()).then_some(text)
    }

    /// The hovered header's tooltip, once the pointer has rested on it for
    /// the process-wide tooltip delay and the host configured text for that
    /// column. `None` while the dwell clock is still running.
    pub fn header_tooltip_ready(&self) -> Option<(usize, &str)> {
        let (col, since) = self.header_hover?;
        if since.elapsed() < crate::tooltip::tooltip_show_delay() {
            return None;
        }
        Some((col, self.header_tooltip_text(col)?))
    }

    /// Whether the header-tooltip dwell timer has work: a header with
    /// configured tooltip text is hovered but the delay has not elapsed yet.
    pub fn header_tooltip_pending(&self) -> bool {
        self.header_tooltip_wait().is_some()
    }

    /// How much longer the hovered header must dwell before its tooltip
    /// shows, or `None` when nothing is waiting.
    pub(crate) fn header_tooltip_wait(&self) -> Option<std::time::Duration> {
        let (col, since) = self.header_hover?;
        self.header_tooltip_text(col)?;
        crate::tooltip::tooltip_show_delay()
            .checked_sub(since.elapsed())
            .filter(|wait| !wait.is_zero())
    }

    pub fn handle_scroll_drag(&mut self) {
        if self.drag_start.is_some() && self.last_mouse_pos.is_some() {
            self.update_drag();
        }
    }

    pub fn handle_mouse_up(&mut self) {
        self.resizing_col = None;
        self.scrollbar_drag = None;
        self.clear_drag();
    }

    pub fn apply_edge_scroll(&mut self) -> bool {
        apply_edge_scroll(self)
    }
}
