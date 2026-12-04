//! Mapping pointer positions to grid regions (cells, headers, borders,
//! scrollbars).

use super::*;

impl GridState {
    pub(crate) fn hit_test(&self, pos: Point<Pixels>) -> HitResult {
        let bounds = self.bounds;
        let (sx, sy) = (
            f32::from(self.scroll_handle.offset().x),
            f32::from(self.scroll_handle.offset().y),
        );
        let bw: f32 = bounds.size.width.into();
        let bh: f32 = bounds.size.height.into();
        let (mx, my) = self.max_scroll();
        if let Some(menu) = &self.context_menu {
            let cw = self.char_width;
            // `pos` is grid-relative and the menu anchor is stored
            // grid-relative, so compare directly — no origin, no scroll.
            let x_rel = f32::from(pos.x);
            let y_rel = f32::from(pos.y);
            if let Some(idx) = menu_mod::hover_at(menu, x_rel, y_rel, cw) {
                return HitResult::ContextMenuItem(idx);
            }
        }
        if my > 0.0
            && f32::from(pos.x) >= bw - SCROLLBAR_SIZE
            && f32::from(pos.y) >= self.header_height
        {
            return HitResult::VerticalScrollbar;
        }
        if mx > 0.0
            && f32::from(pos.y) >= bh - SCROLLBAR_SIZE
            && f32::from(pos.x) >= self.row_header_width
        {
            return HitResult::HorizontalScrollbar;
        }
        // `pos` is grid-relative. `hit_test_content` folds the scroll offset in
        // itself for each scrolling region, so pass `pos` directly — NOT
        // content-space coordinates, which would double-apply the offset and
        // also break the fixed header-region checks (`y < header_height`,
        // `x < row_header_width`) that are evaluated in grid-relative space.
        let px = f32::from(pos.x);
        let py = f32::from(pos.y);
        if px < 0.0 || py < 0.0 || px > bw || py > bh {
            return HitResult::None;
        }
        self.hit_test_content(px, py, sx, sy)
    }

    pub(super) fn hit_test_content(&self, x: f32, y: f32, sx: f32, sy: f32) -> HitResult {
        if y < self.header_height {
            if x < self.row_header_width {
                return HitResult::Corner;
            }
            if let Some(src) = self.hit_test_column_border(x, sx) {
                return HitResult::ColumnBorder(src);
            }
            if let Some((src, offset, width)) = self.hit_test_display_column(x, sx) {
                if offset >= width - 20.0 {
                    return HitResult::SortButton(src);
                }
                return HitResult::ColumnHeader(src);
            }
            return HitResult::None;
        }
        if x < self.row_header_width {
            let row_y = y - self.header_height + sy;
            if row_y < 0.0 {
                return HitResult::None;
            }
            let row_idx = (row_y / self.row_height) as usize;
            if row_idx < self.display_row_count() {
                if let Some(GridDisplayRow::GroupHeader { group }) = self.display_row(row_idx) {
                    return HitResult::GroupHeader(group);
                }
                // When row actions are enabled, the left of the gutter carries
                // the View (and, if editable, Edit) icons. Test those icon
                // rects first — matching exactly where `paint_grid` draws them
                // (same x offsets, same vertical centering, same size) — and
                // fall back to `RowHeader` so a click anywhere else in the
                // gutter still selects the row as before.
                if let Some(handle) = &self.row_actions {
                    let within_y = row_y - (row_idx as f32) * self.row_height;
                    let icon_top = (self.row_height - ROW_ACTION_ICON_SIZE) * 0.5;
                    if within_y >= icon_top && within_y <= icon_top + ROW_ACTION_ICON_SIZE {
                        let vx = row_action_view_x();
                        if x >= vx && x <= vx + ROW_ACTION_ICON_SIZE {
                            return HitResult::RowHeaderView(row_idx);
                        }
                        if handle.edit_enabled {
                            let ex = row_action_edit_x();
                            if x >= ex && x <= ex + ROW_ACTION_ICON_SIZE {
                                return HitResult::RowHeaderEdit(row_idx);
                            }
                        }
                    }
                }
                return HitResult::RowHeader(row_idx);
            }
            return HitResult::None;
        }
        let row_y = y - self.header_height + sy;
        if row_y < 0.0 {
            return HitResult::None;
        }
        let row_idx = (row_y / self.row_height) as usize;
        if row_idx >= self.display_row_count() {
            return HitResult::None;
        }
        if let Some(GridDisplayRow::GroupHeader { group }) = self.display_row(row_idx) {
            return HitResult::GroupHeader(group);
        }
        if let Some((src, _, _)) = self.hit_test_display_column(x, sx) {
            return HitResult::Cell(row_idx, src);
        }
        HitResult::None
    }

    /// Source column under grid-relative `x`, plus offset within that column
    /// and the column width. Frozen columns ignore `sx`.
    pub(super) fn hit_test_display_column(&self, x: f32, sx: f32) -> Option<(usize, f32, f32)> {
        if x < self.row_header_width {
            return None;
        }
        let rhw = self.row_header_width;
        let frozen_n = self.frozen_columns.min(self.display_columns.len());
        let frozen_w = self.frozen_width();
        if frozen_n > 0 && x < rhw + frozen_w {
            let mut acc = rhw;
            for &src in &self.display_columns[..frozen_n] {
                let w = self.column_width(src);
                if x >= acc && x < acc + w {
                    return Some((src, x - acc, w));
                }
                acc += w;
            }
            return None;
        }
        let local = x - rhw - frozen_w + sx;
        let mut acc = 0.0;
        for &src in &self.display_columns[frozen_n..] {
            let w = self.column_width(src);
            if local >= acc && local < acc + w {
                return Some((src, local - acc, w));
            }
            acc += w;
        }
        None
    }

    /// Column whose right edge is within 5px of `x` (the resize handle).
    pub(super) fn hit_test_column_border(&self, x: f32, sx: f32) -> Option<usize> {
        let mut found = None;
        self.visit_display_geom(sx, |src, left, w, _frozen| {
            let right = left + w;
            if x >= right - 5.0 && x <= right + 5.0 {
                found = Some(src);
            }
        });
        found
    }

    pub(super) fn visit_display_geom(&self, sx: f32, mut visit: impl FnMut(usize, f32, f32, bool)) {
        let rhw = self.row_header_width;
        let frozen_n = self.frozen_columns.min(self.display_columns.len());
        let frozen_w = self.frozen_width();
        let mut frozen_acc = 0.0;
        let mut scroll_acc = 0.0;
        for (di, &src) in self.display_columns.iter().enumerate() {
            let w = self.column_width(src);
            if di < frozen_n {
                let left = rhw + frozen_acc;
                frozen_acc += w;
                visit(src, left, w, true);
            } else {
                let left = rhw + frozen_w + scroll_acc - sx;
                scroll_acc += w;
                visit(src, left, w, false);
            }
        }
    }

    #[must_use]
    pub fn wants_edge_scroll_tick(&self) -> bool {
        self.is_dragging
    }
}
