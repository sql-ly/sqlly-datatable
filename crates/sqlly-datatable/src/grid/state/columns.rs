//! Column layout: display order, hidden and frozen columns, widths, and
//! per-row / per-cell highlight overlays.

use super::*;

impl GridState {
    /// Pin the first `n` display columns. Values above the visible column
    /// count are clamped.
    pub fn set_frozen_columns(&mut self, n: usize) {
        self.frozen_columns = n.min(self.display_columns.len());
    }

    #[must_use]
    pub fn frozen_columns(&self) -> usize {
        self.frozen_columns
    }

    /// Width of the frozen leading display columns, in pixels.
    #[must_use]
    pub(crate) fn frozen_width(&self) -> f32 {
        self.display_columns
            .iter()
            .take(self.frozen_columns)
            .map(|&src| self.column_width(src))
            .sum()
    }

    /// Grid-relative x of the left edge of source column `col`.
    pub(super) fn column_left_x(&self, col: usize, sx: f32) -> f32 {
        let rhw = self.row_header_width;
        let frozen_n = self.frozen_columns.min(self.display_columns.len());
        let frozen_w = self.frozen_width();
        let mut acc = 0.0;
        for (di, &src) in self.display_columns.iter().enumerate() {
            if src == col {
                return if di < frozen_n {
                    rhw + acc
                } else {
                    rhw + frozen_w + (acc - frozen_w) - sx
                };
            }
            acc += self.column_width(src);
        }
        rhw
    }

    pub(super) fn column_width(&self, src: usize) -> f32 {
        self.data.columns.get(src).map(|c| c.width).unwrap_or(0.0)
    }

    /// Sum of currently displayed (not hidden) column widths.
    pub(super) fn display_content_width(&self) -> f32 {
        self.display_columns
            .iter()
            .map(|&src| self.column_width(src))
            .sum()
    }

    /// Replace the display order. `order` must be a duplicate-free subset of
    /// `0..column_count`; omitted indices are hidden. Invalid input is ignored.
    pub fn set_column_order(&mut self, order: &[usize]) {
        let n = self.data.columns.len();
        if !Self::is_valid_column_order(order, n) {
            return;
        }
        self.display_columns = order.to_vec();
        self.frozen_columns = self.frozen_columns.min(self.display_columns.len());
    }

    pub(super) fn is_valid_column_order(order: &[usize], n: usize) -> bool {
        let mut seen = vec![false; n];
        for &idx in order {
            if idx >= n || seen[idx] {
                return false;
            }
            seen[idx] = true;
        }
        true
    }

    #[must_use]
    pub fn column_order(&self) -> &[usize] {
        &self.display_columns
    }

    pub fn hide_column(&mut self, col: usize) {
        if col >= self.data.columns.len() {
            return;
        }
        self.display_columns.retain(|&src| src != col);
        self.frozen_columns = self.frozen_columns.min(self.display_columns.len());
    }

    pub fn show_all_columns(&mut self) {
        self.display_columns = (0..self.data.columns.len()).collect();
        self.frozen_columns = self.frozen_columns.min(self.display_columns.len());
    }

    #[must_use]
    pub fn hidden_columns(&self) -> Vec<usize> {
        let n = self.data.columns.len();
        let mut visible = vec![false; n];
        for &src in &self.display_columns {
            if src < n {
                visible[src] = true;
            }
        }
        (0..n).filter(|&i| !visible[i]).collect()
    }

    pub(super) fn display_index_of(&self, col: usize) -> Option<usize> {
        self.display_columns.iter().position(|&src| src == col)
    }

    /// On-screen position of source column `col`; hidden columns sort after
    /// every displayed one.
    pub(crate) fn display_position(&self, col: usize) -> usize {
        self.display_index_of(col).unwrap_or(usize::MAX)
    }

    pub(super) fn move_column(&mut self, col: usize, delta: isize) {
        let Some(idx) = self.display_index_of(col) else {
            return;
        };
        let Some(target) = idx.checked_add_signed(delta) else {
            return;
        };
        if target >= self.display_columns.len() {
            return;
        }
        self.display_columns.swap(idx, target);
    }

    /// Replace per-source-row background colors. Empty / shorter vectors
    /// leave later rows on the default zebra stripe.
    pub fn set_row_backgrounds(&mut self, backgrounds: Vec<Option<Hsla>>) {
        self.row_backgrounds = Arc::new(backgrounds);
    }

    /// Outline cells and tint columns in the colors of the formula parts
    /// that reference them (the way a spreadsheet shows a formula's inputs
    /// while you edit it). Pass the default to clear.
    pub fn set_reference_highlights(&mut self, highlights: ReferenceHighlights) {
        self.reference_highlights = Arc::new(highlights);
    }
}
