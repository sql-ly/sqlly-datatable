//! Keyboard navigation, selection queries, and clipboard copy.

use super::*;

impl GridState {
    pub fn select_all(&mut self) {
        let nrows = self.display_row_count();
        let ncols = self.data.columns.len();
        if nrows > 0 && ncols > 0 {
            self.selection = Selection::CellRange(0, 0, nrows - 1, ncols - 1);
        }
    }

    /// Display-row indices of fully selected rows, sorted ascending and
    /// clamped to the current row count. Empty when the selection is not
    /// row-oriented.
    #[must_use]
    pub fn selected_rows(&self) -> Vec<usize> {
        let nrows = self.display_row_count();
        let rows = match &self.selection {
            Selection::Row(r) if *r < nrows => vec![*r],
            Selection::RowRange(r1, r2) => {
                (*r1.min(r2)..=*r1.max(r2)).filter(|&r| r < nrows).collect()
            }
            Selection::Rows(rows) => rows.iter().copied().filter(|&r| r < nrows).collect(),
            _ => Vec::new(),
        };
        rows.into_iter()
            .filter(|&row| self.is_data_display_row(row))
            .collect()
    }

    /// Column indices of fully selected columns, sorted ascending and clamped
    /// to the current column count. Empty when the selection is not
    /// column-oriented.
    #[must_use]
    pub fn selected_columns(&self) -> Vec<usize> {
        let ncols = self.data.columns.len();
        match &self.selection {
            Selection::Column(c) if *c < ncols => vec![*c],
            Selection::Columns(cols) => cols.iter().copied().filter(|&c| c < ncols).collect(),
            _ => Vec::new(),
        }
    }

    /// Every selected `(display_row, column)` cell, expanded from whatever
    /// the current selection variant is (single cell, ranges, whole rows or
    /// columns, or discontiguous cmd-click sets), clamped to the current data
    /// dimensions. Row-major order.
    #[must_use]
    pub fn selected_cells(&self) -> Vec<(usize, usize)> {
        let nrows = self.display_row_count();
        let ncols = self.data.columns.len();
        if nrows == 0 || ncols == 0 {
            return Vec::new();
        }
        match &self.selection {
            Selection::None => Vec::new(),
            Selection::Cell(r, c) if *r < nrows && *c < ncols && self.is_data_display_row(*r) => {
                vec![(*r, *c)]
            }
            Selection::Cell(..) => Vec::new(),
            Selection::Cells(cells) => cells
                .iter()
                .copied()
                .filter(|&(r, c)| r < nrows && c < ncols && self.is_data_display_row(r))
                .collect(),
            Selection::Column(_) | Selection::Columns(_) => {
                let cols = self.selected_columns();
                (0..nrows)
                    .filter(|&r| self.is_data_display_row(r))
                    .flat_map(|r| cols.iter().map(move |&c| (r, c)))
                    .collect()
            }
            Selection::Row(_) | Selection::RowRange(..) | Selection::Rows(_) => self
                .selected_rows()
                .into_iter()
                .flat_map(|r| (0..ncols).map(move |c| (r, c)))
                .collect(),
            Selection::CellRange(r1, c1, r2, c2) => {
                let (rmin, rmax) = (*r1.min(r2), *r1.max(r2));
                let (cmin, cmax) = (*c1.min(c2), *c1.max(c2));
                (rmin..=rmax.min(nrows.saturating_sub(1)))
                    .filter(|&r| self.is_data_display_row(r))
                    .flat_map(|r| (cmin..=cmax.min(ncols.saturating_sub(1))).map(move |c| (r, c)))
                    .collect()
            }
        }
    }

    pub fn copy_selection(&self, with_headers: bool, cx: &mut App) {
        if let Some(mut job) = self.selection_copy_job(with_headers) {
            self.run_copy_job_inline(&mut job);
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(job.text));
        }
    }

    /// [`Self::copy_selection`] for interactive use: a selection of more than
    /// [`COPY_INLINE_CELLS`] cells is formatted in slices between frames,
    /// with the busy overlay showing progress, so the window keeps drawing
    /// while a large copy is built. Smaller copies happen at once.
    pub(crate) fn copy_selection_in_slices(&mut self, with_headers: bool, cx: &mut App) {
        if let Some(job) = self.selection_copy_job(with_headers) {
            self.start_copy_job(job, cx);
        }
    }

    /// Copy one whole column (in display order), optionally under its name.
    pub(crate) fn copy_column_in_slices(&mut self, col: usize, with_header: bool, cx: &mut App) {
        let Some(column) = self.data.columns.get(col) else {
            return;
        };
        let header = with_header.then(|| column.name.clone());
        let rows = self.display_indices.iter().copied().collect();
        let job = ClipboardJob::new(header, rows, vec![col], self.rows_epoch);
        self.start_copy_job(job, cx);
    }

    /// The rows and columns a selection copy covers, captured now.
    fn selection_copy_job(&self, with_headers: bool) -> Option<ClipboardJob> {
        let (raw_r1, raw_c1, raw_r2, raw_c2) = self.selection.normalized_bounds()?;
        if self.display_row_count() == 0 || self.data.columns.is_empty() {
            return None;
        }
        let last_row = self.display_row_count() - 1;
        let last_col = self.data.columns.len() - 1;
        let (r1, r2) = (raw_r1.min(last_row), raw_r2.min(last_row));
        let (c1, c2) = (raw_c1.min(last_col), raw_c2.min(last_col));
        let header = with_headers.then(|| {
            self.data.columns[c1..=c2]
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join("\t")
        });
        let rows = (r1..=r2)
            .filter_map(|dr| self.resident_row_for_display(dr))
            .collect();
        Some(ClipboardJob::new(
            header,
            rows,
            (c1..=c2).collect(),
            self.rows_epoch,
        ))
    }

    fn run_copy_job_inline(&self, job: &mut ClipboardJob) {
        while !job.is_done() {
            self.copy_job_step(job, usize::MAX);
        }
    }

    /// Format up to `cells` more cells of `job`.
    fn copy_job_step(&self, job: &mut ClipboardJob, cells: usize) {
        let per_row = job.cols.len().max(1);
        let rows = (cells / per_row).max(1);
        let end = job.next_row.saturating_add(rows).min(job.rows.len());
        for &row_idx in &job.rows[job.next_row..end] {
            if let Some(row) = self.data.rows.get(row_idx) {
                for (i, &c) in job.cols.iter().enumerate() {
                    if i > 0 {
                        job.text.push('\t');
                    }
                    if let (Some(cell), Some(fmt)) = (row.get(c), self.resolved_formats.get(c)) {
                        crate::format::format_cell_into(cell, fmt, &mut job.cell);
                        job.text.push_str(&job.cell);
                    }
                }
            }
            job.text.push('\n');
        }
        job.next_row = end;
    }

    /// Run `job` at once when it is small (or there is no entity to resume
    /// on), else in slices on the foreground executor.
    fn start_copy_job(&mut self, mut job: ClipboardJob, cx: &mut App) {
        let weak = match &self.self_weak {
            Some(weak) if job.cell_count() > COPY_INLINE_CELLS => weak.clone(),
            _ => {
                self.run_copy_job_inline(&mut job);
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(job.text));
                return;
            }
        };
        self.busy = Some(BusyState {
            label: crate::localization::text("datatable.grid.busy.copying"),
            progress: Some(0.0),
        });
        cx.spawn(async move |cx| {
            loop {
                // Yield so the window can draw a frame between slices.
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(1))
                    .await;
                let step = weak.update(cx, |s, cx| {
                    if s.rows_epoch != job.epoch {
                        // The rows were replaced under the copy; abandon it
                        // rather than copy rows the user didn't select.
                        s.busy = None;
                        cx.notify();
                        return None;
                    }
                    s.copy_job_step(&mut job, COPY_SLICE_CELLS);
                    if job.is_done() {
                        s.busy = None;
                        cx.notify();
                        return Some(true);
                    }
                    s.set_busy_progress(job.progress());
                    cx.notify();
                    Some(false)
                });
                match step {
                    Ok(Some(false)) => {}
                    Ok(Some(true)) => {
                        let text = std::mem::take(&mut job.text);
                        cx.update(|cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                        });
                        break;
                    }
                    _ => break,
                }
            }
        })
        .detach();
    }

    pub fn page_up(&mut self) {
        let vh: f32 = self.bounds.size.height.into();
        let rows = ((vh - self.header_height) / self.row_height) as i32;
        self.move_selection(0, -rows);
    }

    pub fn page_down(&mut self) {
        let vh: f32 = self.bounds.size.height.into();
        let rows = ((vh - self.header_height) / self.row_height) as i32;
        self.move_selection(0, rows);
    }

    pub fn handle_key(&mut self, keystroke: &Keystroke) {
        if self.filter_panel.is_some() {
            match keystroke.key.as_str() {
                "escape" => {
                    self.close_filter_panel();
                    return;
                }
                "enter" => {
                    self.apply_filter_panel();
                    return;
                }
                _ => {}
            }
            let mut edited = false;
            let mut edited_operand = false;
            if let Some(panel) = &mut self.filter_panel {
                edited_operand = panel.focus != FilterInput::Search;
                let input = panel.active_input_mut();
                match keystroke.key.as_str() {
                    "backspace" => {
                        input.backspace();
                        edited = true;
                    }
                    "left" => input.move_left(),
                    "right" => input.move_right(),
                    _ => {
                        if let Some(ch) = keystroke_to_char(keystroke) {
                            input.insert_char(ch);
                            edited = true;
                        }
                    }
                }
            }
            // Typing into an operand re-applies live; on a large grid, once
            // typing pauses. The value-list search only narrows the rendered
            // checklist, so it never re-filters the grid.
            if edited && edited_operand {
                if self.data.rows.len() >= FILTER_DEBOUNCE_ROWS {
                    self.filter_edit_count += 1;
                    self.filter_apply_due = Some(self.filter_edit_count);
                } else {
                    self.maybe_auto_apply();
                }
            }
            return;
        }
        if let Some(menu) = self.context_menu.as_mut() {
            match menu.key(keystroke.key.as_str()) {
                menu_mod::MenuKeyOutcome::Close => self.context_menu = None,
                menu_mod::MenuKeyOutcome::Activate(activation) => {
                    self.activate_context_menu(activation);
                }
                menu_mod::MenuKeyOutcome::Handled | menu_mod::MenuKeyOutcome::Ignored => {}
            }
            return;
        }
        let shift = keystroke.modifiers.shift;
        if keystroke.key.as_str() == "escape" {
            self.selection = Selection::None;
            self.range_anchor = None;
            self.range_active = None;
            return;
        }
        // Full spreadsheet navigation set. Home/End jump to the first/last
        // column of the active row; PageUp/PageDown move by one viewport of
        // rows (clamped inside `move_selection`/`extend_selection`). Every
        // move is followed by `reveal_active_cell` so the active cell is
        // scrolled into view rather than lost off-screen.
        let ncols = self.data.columns.len() as i32;
        let page = {
            let vh: f32 = self.bounds.size.height.into();
            (((vh - self.header_height) / self.row_height) as i32 - 1).max(1)
        };
        let step = match keystroke.key.as_str() {
            "up" => Some((0, -1)),
            "down" => Some((0, 1)),
            "left" => Some((-1, 0)),
            "right" => Some((1, 0)),
            "home" => Some((-ncols, 0)),
            "end" => Some((ncols, 0)),
            "pageup" => Some((0, -page)),
            "pagedown" => Some((0, page)),
            _ => None,
        };
        if let Some((dx, dy)) = step {
            if shift {
                self.extend_selection(dx, dy);
            } else {
                self.move_selection(dx, dy);
            }
            self.reveal_active_cell();
        }
    }

    pub(super) fn move_selection(&mut self, dx: i32, dy: i32) {
        let nrows = self.display_row_count() as i32;
        let ncols = self.data.columns.len() as i32;
        if nrows == 0 || ncols == 0 {
            return;
        }
        let last_col = ncols - 1;
        match self.selection {
            Selection::Cell(row, col) => {
                let nr = self.move_data_row(row, dy);
                let nc = (col as i32 + dx).clamp(0, last_col) as usize;
                self.selection = Selection::Cell(nr, nc);
                self.range_anchor = Some((nr, nc));
                self.range_active = Some((nr, nc));
            }
            Selection::Row(row) if dy != 0 => {
                let nr = self.move_data_row(row, dy);
                self.selection = Selection::Row(nr);
            }
            Selection::Column(col) if dx != 0 => {
                let nc = (col as i32 + dx).clamp(0, last_col) as usize;
                self.selection = Selection::Column(nc);
            }
            _ => {
                if let Some(row) = self.first_data_row() {
                    self.selection = Selection::Cell(row, 0);
                    self.range_anchor = Some((row, 0));
                    self.range_active = Some((row, 0));
                }
            }
        }
    }

    pub(super) fn first_data_row(&self) -> Option<usize> {
        if self.window.is_some() {
            return (self.display_row_count() > 0).then_some(0);
        }
        match &self.grouped_rows {
            Some(rows) => rows
                .iter()
                .position(|row| matches!(row, GridDisplayRow::Data { .. })),
            None => (!self.display_indices.is_empty()).then_some(0),
        }
    }

    pub(super) fn is_data_display_row(&self, row: usize) -> bool {
        if let Some(window) = self.window {
            return row < window.total_rows;
        }
        matches!(self.display_row(row), Some(GridDisplayRow::Data { .. }))
    }

    pub(super) fn move_data_row(&self, row: usize, delta: i32) -> usize {
        if delta == 0 || self.grouped_column.is_none() || self.window.is_some() {
            let last = self.display_row_count().saturating_sub(1) as i32;
            return (row as i32 + delta).clamp(0, last) as usize;
        }

        let direction = delta.signum();
        let mut current = row as i32;
        let mut remaining = delta.unsigned_abs();
        let last = self.display_row_count().saturating_sub(1) as i32;
        while remaining > 0 {
            let mut candidate = current;
            loop {
                let next = candidate + direction;
                if next < 0 || next > last {
                    return current as usize;
                }
                candidate = next;
                if matches!(
                    self.display_row(candidate as usize),
                    Some(GridDisplayRow::Data { .. })
                ) {
                    break;
                }
            }
            current = candidate;
            remaining -= 1;
        }
        current as usize
    }

    /// Extend a rectangular cell selection by moving the active corner while
    /// holding the anchor corner fixed (shift+arrow). Mirrors the Swift grid's
    /// anchor/extent range model. Row and column selections are left unchanged.
    pub(super) fn extend_selection(&mut self, dx: i32, dy: i32) {
        let nrows = self.display_row_count() as i32;
        let ncols = self.data.columns.len() as i32;
        if nrows == 0 || ncols == 0 {
            return;
        }
        let last_col = ncols - 1;

        // Seed anchor/active from the current selection when not already set.
        if self.range_anchor.is_none() || self.range_active.is_none() {
            match self.selection {
                Selection::Cell(r, c) => {
                    self.range_anchor = Some((r, c));
                    self.range_active = Some((r, c));
                }
                Selection::CellRange(r1, c1, r2, c2) => {
                    self.range_anchor = Some((r1, c1));
                    self.range_active = Some((r2, c2));
                }
                _ => {
                    let Some(row) = self.first_data_row() else {
                        return;
                    };
                    self.range_anchor = Some((row, 0));
                    self.range_active = Some((row, 0));
                    self.selection = Selection::Cell(row, 0);
                }
            }
        }

        let anchor = self.range_anchor.unwrap_or((0, 0));
        let active = self.range_active.unwrap_or(anchor);
        let nr = self.move_data_row(active.0, dy);
        let nc = (active.1 as i32 + dx).clamp(0, last_col) as usize;
        self.range_active = Some((nr, nc));

        self.selection = if (nr, nc) == anchor {
            Selection::Cell(nr, nc)
        } else {
            Selection::CellRange(
                anchor.0.min(nr),
                anchor.1.min(nc),
                anchor.0.max(nr),
                anchor.1.max(nc),
            )
        };
    }

    /// Scroll the minimum amount needed to bring the given display row and/or
    /// column fully inside the data viewport. `None` on an axis leaves that
    /// axis untouched. Used after keyboard navigation so the active cell never
    /// slips off-screen — the spreadsheet convention a keyboard user expects.
    pub(crate) fn ensure_visible(&mut self, row: Option<usize>, col: Option<usize>) {
        // Keyboard navigation is direct position control: cancel any wheel
        // glide or bounce so stale physics can't tug the viewport back.
        self.scroll_physics.reset();
        let (rw, rh) = self.scrollbar_reserved();
        let vw: f32 = self.bounds.size.width.into();
        let vh: f32 = self.bounds.size.height.into();
        let frozen_w = self.frozen_width();
        // Horizontal scrolling only moves the columns right of the frozen
        // block, so the usable width excludes it (matching `max_scroll`).
        let view_w = (vw - self.row_header_width - rw - frozen_w).max(0.0);
        let view_h = (vh - self.header_height - rh).max(0.0);
        let (max_x, max_y) = self.max_scroll();
        let offset = self.scroll_handle.offset();
        let (ox, oy) = (f32::from(offset.x), f32::from(offset.y));
        let mut sx = ox;
        let mut sy = oy;

        // `col` is a source column. Walk the display order (which skips
        // hidden columns and may be reordered); frozen columns never scroll,
        // and hidden ones cannot be revealed by scrolling.
        let frozen_n = self.frozen_columns.min(self.display_columns.len());
        let span = col.and_then(|col| {
            let mut acc = 0.0;
            for (di, &src) in self.display_columns.iter().enumerate() {
                let width = self.column_width(src);
                if src == col {
                    return (di >= frozen_n).then_some((acc - frozen_w, width));
                }
                acc += width;
            }
            None
        });
        if let Some((left, width)) = span {
            if left < sx {
                sx = left;
            } else if left + width > sx + view_w {
                // A column wider than the viewport shows its left edge.
                sx = (left + width - view_w).min(left);
            }
        }
        if let Some(row) = row {
            let top = row as f32 * self.row_height;
            if top < sy {
                sy = top;
            } else if top + self.row_height > sy + view_h {
                sy = top + self.row_height - view_h;
            }
        }
        sx = sx.clamp(0.0, max_x);
        sy = sy.clamp(0.0, max_y);
        if sx != ox || sy != oy {
            self.scroll_handle.set_offset(Point {
                x: px(sx),
                y: px(sy),
            });
        }
    }

    /// Reveal whichever cell the keyboard is currently driving: the moving
    /// corner of a range extension (`range_active`) when present, else the
    /// point/row/column of the current selection.
    pub(super) fn reveal_active_cell(&mut self) {
        let (row, col) = if let Some((r, c)) = self.range_active {
            (Some(r), Some(c))
        } else {
            match self.selection {
                Selection::Cell(r, c) => (Some(r), Some(c)),
                Selection::Row(r) => (Some(r), None),
                Selection::Column(c) => (None, Some(c)),
                _ => return,
            }
        };
        self.ensure_visible(row, col);
    }
}

pub(super) fn keystroke_to_char(k: &Keystroke) -> Option<char> {
    if k.modifiers.control || k.modifiers.platform || k.modifiers.alt {
        return None;
    }
    if let Some(key_char) = k.key_char.as_ref() {
        return key_char.chars().next();
    }
    if k.key.chars().count() == 1 {
        let c = k.key.chars().next()?;
        if k.modifiers.shift {
            Some(c.to_ascii_uppercase())
        } else {
            Some(c)
        }
    } else {
        None
    }
}

/// Copies of at most this many cells are built at once; larger ones in
/// slices between frames.
pub(crate) const COPY_INLINE_CELLS: usize = 50_000;

/// Cells formatted per slice of a large copy (a few milliseconds of work).
const COPY_SLICE_CELLS: usize = 25_000;

/// A clipboard copy in progress: the rows and columns it covers (captured
/// when it started) and the text built so far.
pub(crate) struct ClipboardJob {
    rows: Vec<usize>,
    cols: Vec<usize>,
    next_row: usize,
    text: String,
    cell: String,
    epoch: u64,
}

impl ClipboardJob {
    fn new(header: Option<String>, rows: Vec<usize>, cols: Vec<usize>, epoch: u64) -> Self {
        let mut text = String::new();
        if let Some(header) = header {
            text.push_str(&header);
            text.push('\n');
        }
        Self {
            rows,
            cols,
            next_row: 0,
            text,
            cell: String::new(),
            epoch,
        }
    }

    fn cell_count(&self) -> usize {
        self.rows.len().saturating_mul(self.cols.len())
    }

    fn is_done(&self) -> bool {
        self.next_row >= self.rows.len()
    }

    fn progress(&self) -> f32 {
        if self.rows.is_empty() {
            1.0
        } else {
            self.next_row as f32 / self.rows.len() as f32
        }
    }
}
