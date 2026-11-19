//! Canvas paint functions and the lightweight snapshot that GPUI's
//! `canvas(...)` closure hands to the painter.
//!
//! `PaintData` is constructed once per layout pass; it clones the small
//! state needed for paint (selection, scroll offsets, resolved formats) but
//! keeps the bulk [`crate::data::GridData`] behind a count of visible rows
//! rather than copying the entire dataset.

use crate::config::ResolvedColumnFormat;
use crate::data::Column;
use crate::grid::menu::{self};
use crate::grid::selection::{
    is_cell_selected, is_column_selected, is_row_selected, HitResult, Selection, SortDirection,
};
use crate::grid::state::{
    row_action_edit_x, row_action_view_x, state_inner, GridDisplayRow, GridState, RowGroup,
    ROW_ACTION_ICON_SIZE, SCROLLBAR_SIZE,
};
use crate::grid::theme::GridTheme;

use gpui::{
    point, px, size, App, Bounds, ContentMask, CursorStyle, Hsla, PaintQuad, Pixels, Point,
    TextAlign, Window,
};
use std::sync::Arc;

const fn hsla_const(h: f32, s: f32, l: f32, a: f32) -> Hsla {
    Hsla { h, s, l, a }
}

/// The face used for all canvas-painted text (cells, headers, pivot, status
/// bar): the host's [`crate::set_grid_font_family`] choice, else the platform
/// monospace. The generic `"monospace"` request resolves to a single-face
/// family on macOS, which silently drops the bold and italic variants the
/// painters ask for — so name a real family per platform and carry the others
/// as fallbacks.
pub(crate) fn grid_font() -> gpui::Font {
    #[cfg(target_os = "macos")]
    let platform = "Menlo";
    #[cfg(target_os = "windows")]
    let platform = "Consolas";
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let platform = "DejaVu Sans Mono";
    let family = crate::font::grid_font_family().unwrap_or_else(|| platform.into());
    gpui::Font {
        family,
        features: gpui::FontFeatures::default(),
        weight: gpui::FontWeight::NORMAL,
        style: gpui::FontStyle::Normal,
        fallbacks: Some(gpui::FontFallbacks::from_fonts(vec![
            "Menlo".into(),
            "Consolas".into(),
            "DejaVu Sans Mono".into(),
            "monospace".into(),
        ])),
    }
}

/// Advance width of one glyph of [`grid_font`] at the given size, from the
/// family's em-square metrics (Menlo and DejaVu Sans Mono ≈ 0.602 em,
/// Consolas ≈ 0.55 em). Seed value for the `char_width` approximations;
/// hosts that change the font size or family can override the stored field.
pub(crate) fn default_char_width(font_size: f32) -> f32 {
    #[cfg(target_os = "windows")]
    let ratio = 0.55;
    #[cfg(not(target_os = "windows"))]
    let ratio = 0.6022;
    font_size * ratio
}

#[derive(Clone)]
pub(crate) struct PaintData {
    pub(crate) display_rows: Arc<Vec<GridDisplayRow>>,
    pub(crate) row_groups: Arc<Vec<RowGroup>>,
    pub(crate) grouped_column: Option<usize>,
    /// Windowed-row mode (see [`crate::grid::state::RowWindow`]): the grid
    /// presents `total_rows` virtual rows while `rows` holds only a resident
    /// window starting at `offset`.
    pub(crate) window: Option<crate::grid::state::RowWindow>,
    pub(crate) selection: Selection,
    pub(crate) sort: Option<(usize, SortDirection)>,
    pub(crate) theme: GridTheme,
    pub(crate) columns: Vec<Column>,
    pub(crate) resolved_formats: Arc<Vec<ResolvedColumnFormat>>,
    /// Resolved conditional-formatting rules; empty (one cheap check) when
    /// [`crate::config::GridConfig::conditional_rules`] is unset.
    pub(crate) conditionals: Arc<crate::conditional::ResolvedConditionals>,
    /// Host text styling (syntax colors) and its per-cell span cache.
    pub(crate) text_styling: Arc<crate::text_style::TextStyling>,
    pub(crate) rows: Arc<Vec<Vec<crate::data::CellValue>>>,
    pub(crate) filters_active: Vec<bool>,
    pub(crate) scroll_offset: Point<Pixels>,
    pub(crate) row_height: f32,
    pub(crate) header_height: f32,
    pub(crate) row_header_width: f32,
    pub(crate) font_size: f32,
    pub(crate) char_width: f32,
    pub(crate) drag_rect: Option<(Point<Pixels>, Point<Pixels>)>,
    pub(crate) hover_hit: Option<HitResult>,
    /// Whether the host registered per-row action icons (paint the View icon,
    /// and Edit too when `row_actions_edit`). The gutter width is already
    /// widened on `GridState`, so paint only needs to know whether/what to draw.
    pub(crate) row_actions_enabled: bool,
    pub(crate) row_actions_edit: bool,
    /// Hint painted centered in the data area when there are zero rows.
    pub(crate) empty_text: String,
    /// Whether the grid currently holds keyboard focus. Drives the
    /// focus-visible ring (WCAG 2.4.7). Set by the widget in the canvas
    /// prepaint, where a `Window` is available to query the focus handle.
    pub(crate) focused: bool,
    /// `(display_row, col)` cells matching the active grid-wide search, for
    /// the find highlight. Empty when no search is active. Shared as an `Arc`
    /// so the paint snapshot is O(1) even for a large match set.
    pub(crate) search_matches: Arc<std::collections::HashSet<(usize, usize)>>,
    /// The focused match, drawn with a stronger highlight.
    pub(crate) search_active: Option<(usize, usize)>,
    /// Rubber-band overscroll translation (px added to the paint origin):
    /// the whole content surface — headers included — shifts by this while a
    /// gesture pulls past an edge or the bounce-back spring runs. Scrollbars
    /// and the focus ring stay pinned to the true bounds. `(0, 0)` at rest.
    pub(crate) overscroll: (f32, f32),
    /// Display position → source column. Hidden columns are omitted.
    pub(crate) display_columns: Vec<usize>,
    pub(crate) frozen_columns: usize,
    pub(crate) row_backgrounds: Arc<Vec<Option<Hsla>>>,
    pub(crate) reference_highlights: Arc<super::state::ReferenceHighlights>,
    pub(crate) shape_cache: Arc<super::shape_cache::ShapeCache>,
}

impl PaintData {
    pub(crate) fn from_state(s: &GridState) -> Self {
        Self {
            display_rows: Arc::clone(&s.display_rows),
            row_groups: Arc::clone(&s.row_groups),
            grouped_column: s.grouped_column(),
            window: s.window,
            selection: s.selection.clone(),
            sort: s.sort,
            theme: s.theme.clone(),
            columns: s.data.columns.clone(),
            resolved_formats: Arc::clone(&s.resolved_formats),
            conditionals: Arc::clone(&s.resolved_conditionals),
            text_styling: Arc::clone(&s.text_styling),
            rows: Arc::clone(&s.data_rows),
            filters_active: s.filters.iter().map(|f| f.is_active()).collect(),
            scroll_offset: s.scroll_handle.offset(),
            row_height: s.row_height,
            header_height: s.header_height,
            row_header_width: s.row_header_width,
            font_size: s.font_size,
            char_width: s.char_width,
            drag_rect: s.drag_screen_rect(),
            hover_hit: s.hover_hit,
            row_actions_enabled: s.row_actions.is_some(),
            row_actions_edit: s.row_actions.as_ref().is_some_and(|r| r.edit_enabled),
            empty_text: if !s.empty_state_hint {
                String::new()
            } else if s.config.empty_text == "No rows" {
                crate::localization::text("datatable.grid.empty_state.no_rows")
            } else {
                s.config.empty_text.clone()
            },
            // Overridden by the widget's canvas prepaint, which has the
            // `Window` needed to query focus; `from_state` alone cannot.
            focused: false,
            search_matches: Arc::clone(&s.search.match_set),
            search_active: s.search_active_cell(),
            overscroll: s.scroll_overscroll_shift(),
            display_columns: s.display_columns.clone(),
            frozen_columns: s.frozen_columns.min(s.display_columns.len()),
            row_backgrounds: Arc::clone(&s.row_backgrounds),
            reference_highlights: Arc::clone(&s.reference_highlights),
            shape_cache: Arc::clone(&s.shape_cache),
        }
    }

    /// Number of rows the grid presents (virtual total in windowed mode).
    fn display_row_count(&self) -> usize {
        self.window
            .map(|w| w.total_rows)
            .unwrap_or(self.display_rows.len())
    }

    /// Maps a display row to an index into `rows`, or `None` when the row is
    /// not resident (windowed rows that have not been paged in yet — painted
    /// as an empty placeholder row).
    fn resident_row(&self, display_row: usize) -> Option<usize> {
        match self.window {
            Some(w) => display_row
                .checked_sub(w.offset)
                .filter(|r| *r < self.rows.len()),
            None => match self.display_rows.get(display_row) {
                Some(GridDisplayRow::Data { source_row, .. }) => Some(*source_row),
                _ => None,
            },
        }
    }

    fn group(&self, display_row: usize) -> Option<&RowGroup> {
        match self.display_rows.get(display_row) {
            Some(GridDisplayRow::GroupHeader { group }) => self.row_groups.get(*group),
            _ => None,
        }
    }

    fn row_number(&self, display_row: usize) -> usize {
        match self.display_rows.get(display_row) {
            Some(GridDisplayRow::Data { flat_row, .. }) => flat_row + 1,
            _ => display_row + 1,
        }
    }

    fn display_content_width(&self) -> f32 {
        self.display_columns
            .iter()
            .map(|&src| self.columns.get(src).map(|c| c.width).unwrap_or(0.0))
            .sum()
    }

    fn frozen_width(&self) -> f32 {
        self.display_columns
            .iter()
            .take(self.frozen_columns)
            .map(|&src| self.columns.get(src).map(|c| c.width).unwrap_or(0.0))
            .sum()
    }

    fn visit_display_columns(&self, sx: f32, mut visit: impl FnMut(usize, f32, f32, bool)) {
        let rhw = self.row_header_width;
        let frozen_n = self.frozen_columns.min(self.display_columns.len());
        let frozen_w = self.frozen_width();
        let mut frozen_acc = 0.0;
        let mut scroll_acc = 0.0;
        for (di, &src) in self.display_columns.iter().enumerate() {
            let w = self.columns.get(src).map(|c| c.width).unwrap_or(0.0);
            if di < frozen_n {
                let x = rhw + frozen_acc;
                frozen_acc += w;
                visit(src, x, w, true);
            } else {
                let x = rhw + frozen_w + scroll_acc - sx;
                scroll_acc += w;
                visit(src, x, w, false);
            }
        }
    }
}

pub(crate) struct StatusBarData {
    pub(crate) text: String,
    pub(crate) theme: GridTheme,
    pub(crate) font_size: f32,
}

impl StatusBarData {
    pub(crate) fn from_state(s: &GridState) -> Self {
        Self {
            text: state_inner::format_current_status(s),
            theme: s.theme.clone(),
            font_size: s.font_size,
        }
    }
}

/// Largest index `<= idx` that falls on a UTF-8 char boundary of `text`.
/// Guards the truncation slice: the shaper's byte index should always land
/// on a boundary, but a mid-char index from a foreign glyph cluster would
/// otherwise panic the paint pass on multi-byte input (emoji, CJK).
/// Marker painted in place of each line break in a cell.
pub const LINE_BREAK_MARKER: char = '\u{23CE}';

/// `text` as one paintable line: every line break (`\r\n`, `\n`, `\r`)
/// becomes [`LINE_BREAK_MARKER`], so a multi-line value reads as one line
/// with visible break markers. The text shaper takes a single line only (it
/// asserts in debug builds and mis-shapes in release), so everything the
/// grid paints goes through here. Paint-only: copy, export, and editing read
/// the cell value, which keeps its real line breaks. Borrowed (no
/// allocation) when there is nothing to replace.
#[must_use]
pub fn single_line(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains(['\n', '\r']) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 4);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(LINE_BREAK_MARKER);
            }
            '\n' => out.push(LINE_BREAK_MARKER),
            other => out.push(other),
        }
    }
    std::borrow::Cow::Owned(out)
}

pub(crate) fn floor_char_boundary(text: &str, idx: usize) -> usize {
    let mut idx = idx.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn fill_quad(window: &mut Window, x: f32, y: f32, w: f32, h: f32, color: Hsla) {
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    window.paint_quad(PaintQuad {
        bounds: Bounds {
            origin: point(px(x), px(y)),
            size: size(px(w), px(h)),
        },
        background: color.into(),
        border_color: Hsla {
            h: 0.0,
            s: 0.0,
            l: 0.0,
            a: 0.0,
        },
        border_widths: Default::default(),
        corner_radii: Default::default(),
        border_style: Default::default(),
    });
}

/// Painted size multiplier for indicator glyphs (sort arrows, hover hints,
/// the active-filter marker), relative to the grid font size.
pub(crate) const ICON_SCALE: f32 = 4.0 / 3.0;

/// Horizontal padding between a cell's edge and its text, in pixels. Shared by
/// the flat grid and the pivot grid so both data surfaces gutter their cells
/// identically (the pivot's tighter 4px floors are a separate min-clamp for
/// narrow numeric columns).
pub(crate) const CELL_TEXT_INSET: f32 = 8.0;

/// Paint a small filled triangle caret pointing right (collapsed) or down
/// (expanded) inside a `size`-square box at `(x, y)`. Vector paint rather
/// than a font glyph, so it renders identically on every platform — the web
/// build's embedded fonts have no ▶ / ▼ coverage.
pub(crate) fn paint_caret(window: &mut Window, x: f32, y: f32, size: f32, down: bool, color: Hsla) {
    let mut b = gpui::PathBuilder::fill();
    let inset = size * 0.22;
    if down {
        b.move_to(point(px(x + inset), px(y + size * 0.34)));
        b.line_to(point(px(x + size - inset), px(y + size * 0.34)));
        b.line_to(point(px(x + size * 0.5), px(y + size - inset)));
    } else {
        b.move_to(point(px(x + size * 0.34), px(y + inset)));
        b.line_to(point(px(x + size * 0.34), px(y + size - inset)));
        b.line_to(point(px(x + size - inset), px(y + size * 0.5)));
    }
    b.close();
    if let Ok(path) = b.build() {
        window.paint_path(path, color);
    }
}

/// Paint a small filter funnel inside a `size`-square box at `(x, y)`.
/// Replaces the old "🔽" emoji marker, which the web build cannot render
/// (no color-emoji font is embedded).
pub(crate) fn paint_funnel(window: &mut Window, x: f32, y: f32, size: f32, color: Hsla) {
    let mut b = gpui::PathBuilder::fill();
    let pt = |fx: f32, fy: f32| point(px(x + fx * size), px(y + fy * size));
    b.move_to(pt(0.02, 0.10));
    b.line_to(pt(0.98, 0.10));
    b.line_to(pt(0.62, 0.55));
    b.line_to(pt(0.62, 0.92));
    b.line_to(pt(0.38, 0.92));
    b.line_to(pt(0.38, 0.55));
    b.close();
    if let Ok(path) = b.build() {
        window.paint_path(path, color);
    }
}

/// Paint an "eye" icon (the per-row View affordance) inside a `size`-square
/// box at `(x, y)`. Two mirrored quadratic arcs form the almond outline and a
/// filled disc is the pupil. Drawn as vector paths rather than a font/emoji
/// glyph so it renders identically on every backend — the web build embeds no
/// emoji font (see [`paint_funnel`] / [`paint_caret`]).
pub(crate) fn paint_eye(window: &mut Window, x: f32, y: f32, size: f32, color: Hsla) {
    let pt = |fx: f32, fy: f32| point(px(x + fx * size), px(y + fy * size));
    // Almond outline: from the left corner, arc over the top to the right
    // corner, then arc back under the bottom to close.
    let mut outline = gpui::PathBuilder::stroke(px((size * 0.09).max(1.0)));
    outline.move_to(pt(0.06, 0.5));
    outline.curve_to(pt(0.94, 0.5), pt(0.5, 0.12));
    outline.curve_to(pt(0.06, 0.5), pt(0.5, 0.88));
    if let Ok(path) = outline.build() {
        window.paint_path(path, color);
    }
    // Pupil: a small filled disc at the center, approximated by a diamond of
    // curves (PathBuilder has no ellipse primitive; a 4-arc blob reads as a
    // dot at this size).
    let r = size * 0.16;
    let cx = x + size * 0.5;
    let cy = y + size * 0.5;
    let p = |fx: f32, fy: f32| point(px(fx), px(fy));
    let mut pupil = gpui::PathBuilder::fill();
    pupil.move_to(p(cx, cy - r));
    pupil.curve_to(p(cx + r, cy), p(cx + r, cy - r));
    pupil.curve_to(p(cx, cy + r), p(cx + r, cy + r));
    pupil.curve_to(p(cx - r, cy), p(cx - r, cy + r));
    pupil.curve_to(p(cx, cy - r), p(cx - r, cy - r));
    if let Ok(path) = pupil.build() {
        window.paint_path(path, color);
    }
}

/// Paint a diagonal "pencil" icon (the per-row Edit affordance) inside a
/// `size`-square box at `(x, y)`: a stroked barrel running from the lower-left
/// to the upper-right with a filled triangular tip. Vector-drawn for the same
/// platform-safety reason as [`paint_eye`].
pub(crate) fn paint_pencil(window: &mut Window, x: f32, y: f32, size: f32, color: Hsla) {
    let pt = |fx: f32, fy: f32| point(px(x + fx * size), px(y + fy * size));
    // Barrel: two parallel strokes from the eraser (bottom-left) toward the
    // tip (top-right).
    let mut barrel = gpui::PathBuilder::stroke(px((size * 0.12).max(1.0)));
    barrel.move_to(pt(0.14, 0.86));
    barrel.line_to(pt(0.70, 0.30));
    if let Ok(path) = barrel.build() {
        window.paint_path(path, color);
    }
    // Nib: a small filled triangle at the top-right point of the pencil.
    let mut nib = gpui::PathBuilder::fill();
    nib.move_to(pt(0.66, 0.20));
    nib.line_to(pt(0.86, 0.14));
    nib.line_to(pt(0.80, 0.34));
    nib.close();
    if let Ok(path) = nib.build() {
        window.paint_path(path, color);
    }
}

pub(crate) fn paint_scrollbars(
    data: &PaintData,
    window: &mut Window,
    ox: f32,
    oy: f32,
    sw: f32,
    sh: f32,
    theme: &GridTheme,
) {
    let scroll = data.scroll_offset;
    let (content_w, content_h) = (
        data.display_content_width(),
        data.display_row_count() as f32 * data.row_height,
    );
    let vw_full = sw - data.row_header_width;
    let vh_full = sh - data.header_height;
    let frozen_w = data.frozen_width();
    let has_v = content_h > vh_full;
    let scrollable_w = (content_w - frozen_w).max(0.0);
    let has_h = scrollable_w > (vw_full - frozen_w).max(0.0);
    let reserved_w = if has_v { SCROLLBAR_SIZE } else { 0.0 };
    let reserved_h = if has_h { SCROLLBAR_SIZE } else { 0.0 };
    let vw = (vw_full - reserved_w - frozen_w).max(0.0);
    let vh = vh_full - reserved_h;
    let max_x = (scrollable_w - vw).max(0.0);
    let max_y = (content_h - vh).max(0.0);
    let (sx, sy) = (f32::from(scroll.x), f32::from(scroll.y));
    let track_bg = theme.row_header_bg;

    if has_v {
        let track_x = ox + sw - SCROLLBAR_SIZE;
        let track_y = oy + data.header_height;
        let track_h = sh - data.header_height - reserved_h;
        if track_h > 0.0 {
            fill_quad(window, track_x, track_y, SCROLLBAR_SIZE, track_h, track_bg);
            // 1px separator so the track reads as a scrollbar gutter rather
            // than blending into the last column.
            fill_quad(window, track_x, track_y, 1.0, track_h, theme.grid_line);
            let thumb_h = ((track_h * (vh / content_h)).max(20.0)).min(track_h);
            let frac = if max_y > 0.0 { sy / max_y } else { 0.0 };
            let thumb_y = track_y + frac * (track_h - thumb_h);
            fill_quad(
                window,
                track_x + 3.0,
                thumb_y,
                SCROLLBAR_SIZE - 6.0,
                thumb_h,
                theme.scrollbar_thumb,
            );
        }
    }
    if has_h {
        let track_x = ox + data.row_header_width;
        let track_y = oy + sh - SCROLLBAR_SIZE;
        let track_w = sw - data.row_header_width - reserved_w;
        if track_w > 0.0 {
            fill_quad(window, track_x, track_y, track_w, SCROLLBAR_SIZE, track_bg);
            // 1px separator so the track reads as a scrollbar gutter rather
            // than blending into the bottom row.
            fill_quad(window, track_x, track_y, track_w, 1.0, theme.grid_line);
            let thumb_w = ((track_w * (vw / scrollable_w.max(1.0))).max(20.0)).min(track_w);
            let frac = if max_x > 0.0 { sx / max_x } else { 0.0 };
            let thumb_x = track_x + frac * (track_w - thumb_w);
            fill_quad(
                window,
                thumb_x,
                track_y + 3.0,
                thumb_w,
                SCROLLBAR_SIZE - 6.0,
                theme.scrollbar_thumb,
            );
        }
    }
    if has_v && has_h {
        fill_quad(
            window,
            ox + sw - SCROLLBAR_SIZE,
            oy + sh - SCROLLBAR_SIZE,
            SCROLLBAR_SIZE,
            SCROLLBAR_SIZE,
            track_bg,
        );
    }
}

pub(crate) fn paint_grid(
    data: &PaintData,
    window: &mut Window,
    cx: &mut App,
    bounds: Bounds<Pixels>,
) {
    // While rubber-banding, the content paints translated past the grid's
    // edges; clip to the true bounds so it never bleeds over neighboring UI
    // (tab bar, status bar, host chrome). At rest, skip the extra mask.
    if data.overscroll == (0.0, 0.0) {
        paint_grid_content(data, window, cx, bounds);
    } else {
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            paint_grid_content(data, window, cx, bounds);
        });
    }
}

fn paint_grid_content(data: &PaintData, window: &mut Window, cx: &mut App, bounds: Bounds<Pixels>) {
    if matches!(data.hover_hit, Some(HitResult::ColumnBorder(_))) {
        window.set_window_cursor_style(CursorStyle::ResizeLeftRight);
    }
    // True origin (scrollbars and the focus ring pin here) vs the content
    // origin, which carries the rubber-band overscroll translation so the
    // whole surface — headers included — pulls with the gesture.
    let ox0 = f32::from(bounds.origin.x);
    let oy0 = f32::from(bounds.origin.y);
    let ox = ox0 + data.overscroll.0;
    let oy = oy0 + data.overscroll.1;
    let sw = f32::from(bounds.size.width);
    let sh = f32::from(bounds.size.height);
    let (sx, sy) = (
        f32::from(data.scroll_offset.x),
        f32::from(data.scroll_offset.y),
    );
    let row_h = data.row_height;
    let hdr_h = data.header_height;
    let rhw = data.row_header_width;
    let fs = data.font_size;
    let cw = data.char_width;
    let theme = &data.theme;

    let text_system = window.text_system().clone();
    let font_size = px(fs);
    let line_height = px(fs * 1.2);
    let font = grid_font();
    let italic_font = {
        let mut f = font.clone();
        f.style = gpui::FontStyle::Italic;
        f
    };
    let bold_font = {
        let mut f = font.clone();
        f.weight = gpui::FontWeight::BOLD;
        f
    };
    // Shape a line and fit it to `max_w` (truncating on a char boundary and
    // ending in an ellipsis when it overflows, so a cut-off value or header
    // always reads as cut off), returning the final `ShapedLine` — or `None` when the box
    // is too narrow to paint anything. Callers read `shaped.width` for the
    // *true* laid-out width (double-width CJK/emoji included) and position by
    // it, so right/center alignment lands correctly rather than relying on a
    // monospace char-count estimate. Shaping happens exactly once per visible
    // cell here, so measuring costs nothing extra over painting.
    let shape_fitted_spans = |text: &str,
                              color: Hsla,
                              max_w: Option<f32>,
                              italic: bool,
                              bold: bool,
                              spans: Option<&[crate::text_style::TextSpan]>|
     -> Option<gpui::ShapedLine> {
        // Bound the shaping cost by the box, not the value: a cell holding a
        // 50 KB document is cut to the prefix that could possibly fit (plus
        // slack for the ellipsis fit below) before it is scanned, hashed, or
        // shaped. Cut on a char boundary, so span offsets inside the prefix
        // are unchanged; `color_runs` clips spans past the end.
        let text: &str = match max_w {
            Some(mw) => crate::text_style::visible_prefix(text, mw, cw),
            None => text,
        };
        // Callers that style spans pass already single-line text (so span
        // offsets match); this is a no-op for them.
        let text: &str = &single_line(text);
        let face = if italic {
            &italic_font
        } else if bold {
            &bold_font
        } else {
            &font
        };
        let mk_run = |t: &str| gpui::TextRun {
            len: t.len(),
            color,
            font: face.clone(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        // Host syntax colors: the first `len` bytes of `t` split into colored
        // runs, the rest (an ellipsis) in the cell color.
        let mk_runs = |t: &str, len: usize| -> Vec<gpui::TextRun> {
            match spans {
                Some(spans) if !spans.is_empty() => {
                    let mut runs: Vec<gpui::TextRun> =
                        crate::text_style::color_runs(t, len, spans, color)
                            .into_iter()
                            .map(|(n, c)| gpui::TextRun {
                                len: n,
                                color: c,
                                font: face.clone(),
                                background_color: None,
                                underline: None,
                                strikethrough: None,
                            })
                            .collect();
                    let covered: usize = runs.iter().map(|r| r.len).sum();
                    if covered < t.len() {
                        runs.push(gpui::TextRun {
                            len: t.len() - covered,
                            ..mk_run(t)
                        });
                    }
                    runs
                }
                _ => vec![mk_run(t)],
            }
        };
        let shaped = text_system.shape_line(
            text.to_owned().into(),
            font_size,
            &mk_runs(text, text.len()),
            None,
        );
        match max_w {
            Some(mw) if mw <= 0.0 => None,
            Some(mw) if f32::from(shaped.width) > mw => {
                const ELLIPSIS: &str = "\u{2026}";
                let ellipsis_w = f32::from(
                    text_system
                        .shape_line(ELLIPSIS.into(), font_size, &[mk_run(ELLIPSIS)], None)
                        .width,
                );
                if mw <= ellipsis_w {
                    // No room for the mark: cut as before.
                    let byte_idx = shaped.index_for_x(px(mw)).unwrap_or(0);
                    let truncated = &text[..floor_char_boundary(text, byte_idx)];
                    return Some(text_system.shape_line(
                        truncated.to_owned().into(),
                        font_size,
                        &mk_runs(truncated, truncated.len()),
                        None,
                    ));
                }
                let byte_idx = shaped.index_for_x(px(mw - ellipsis_w)).unwrap_or(0);
                let kept = text[..floor_char_boundary(text, byte_idx)].trim_end();
                let fitted = format!("{kept}{ELLIPSIS}");
                Some(text_system.shape_line(
                    fitted.clone().into(),
                    font_size,
                    &mk_runs(&fitted, kept.len()),
                    None,
                ))
            }
            _ => Some(shaped),
        }
    };
    let shape_fitted = |text: &str, color: Hsla, max_w: Option<f32>, italic: bool, bold: bool| {
        shape_fitted_spans(text, color, max_w, italic, bold, None)
    };
    let paint_txt_styled = |win: &mut Window,
                            cx: &mut App,
                            text: &str,
                            x: f32,
                            y: f32,
                            color: Hsla,
                            max_w: Option<f32>,
                            italic: bool,
                            bold: bool| {
        if let Some(shaped) = shape_fitted(text, color, max_w, italic, bold) {
            let _ = shaped.paint(
                Point { x: px(x), y: px(y) },
                line_height,
                TextAlign::Left,
                None,
                win,
                cx,
            );
        }
    };
    let paint_txt = |win: &mut Window,
                     cx: &mut App,
                     text: &str,
                     x: f32,
                     y: f32,
                     color: Hsla,
                     max_w: Option<f32>| {
        paint_txt_styled(win, cx, text, x, y, color, max_w, false, false);
    };
    let paint_txt_bold = |win: &mut Window,
                          cx: &mut App,
                          text: &str,
                          x: f32,
                          y: f32,
                          color: Hsla,
                          max_w: Option<f32>| {
        paint_txt_styled(win, cx, text, x, y, color, max_w, false, true);
    };
    // Indicator glyphs (sort arrows, hover hints) paint larger than cell
    // text so they read at a glance.
    let icon_fs = px(fs * ICON_SCALE);
    let icon_line_height = px(fs * ICON_SCALE * 1.2);
    let paint_icon =
        |win: &mut Window, cx: &mut App, text: &str, x: f32, y: f32, color: Hsla, bold: bool| {
            let face = if bold { &bold_font } else { &font };
            let run = gpui::TextRun {
                len: text.len(),
                color,
                font: face.clone(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let shaped = text_system.shape_line(text.to_owned().into(), icon_fs, &[run], None);
            let _ = shaped.paint(
                Point { x: px(x), y: px(y) },
                icon_line_height,
                TextAlign::Left,
                None,
                win,
                cx,
            );
        };

    // Base canvas fill pins to the true bounds: while rubber-banding, the
    // strip revealed past the pulled content shows the plain background.
    fill_quad(window, ox0, oy0, sw, sh, theme.bg);
    fill_quad(window, ox, oy, rhw, sh, theme.row_header_bg);

    let data_y = hdr_h;
    let visible_h = sh - data_y;
    let first_row = ((sy / row_h) as usize).min(data.display_row_count());
    let vis_rows = ((visible_h / row_h) as usize) + 1;
    let last_row = (first_row + vis_rows).min(data.display_row_count());

    // Scrollbar reservations — mirrors `paint_scrollbars`. Cell/header
    // painting is clipped so partially visible rows/columns never bleed
    // past the grid bounds or under the scrollbar strips.
    let (content_w, content_h) = (
        data.display_content_width(),
        data.display_row_count() as f32 * row_h,
    );
    let rsv_w = if content_h > sh - hdr_h {
        SCROLLBAR_SIZE
    } else {
        0.0
    };
    let rsv_h = {
        let frozen_w = data.frozen_width();
        let scrollable_w = (content_w - frozen_w).max(0.0);
        if scrollable_w > (sw - rhw - frozen_w).max(0.0) {
            SCROLLBAR_SIZE
        } else {
            0.0
        }
    };
    let clip = |x: f32, y: f32, w: f32, h: f32| {
        Some(ContentMask {
            bounds: Bounds {
                origin: point(px(x), px(y)),
                size: size(px(w.max(0.0)), px(h.max(0.0))),
            },
        })
    };

    // Row backgrounds and horizontal grid lines stop at the last column's
    // right edge; the area past the columns stays blank.
    // `.max(0.0)` on the upper bound: on the web the first frame can paint
    // with zero-sized bounds, where `sw - rhw` goes negative and an inverted
    // `clamp` range panics.
    let cols_w = (content_w - sx).clamp(0.0, (sw - rhw).max(0.0));
    let cells_clip = clip(ox + rhw, oy + data_y, sw - rhw - rsv_w, sh - data_y - rsv_h);
    window.with_content_mask(cells_clip, |window| {
        for dr in first_row..last_row {
            let y = oy + data_y + (dr as f32 * row_h) - sy;
            if y + row_h < oy + data_y || y > oy + sh {
                continue;
            }
            if let Some(group) = data.group(dr) {
                fill_quad(window, ox + rhw, y, cols_w, row_h, theme.pivot_group_bg);
                let marker = if group.collapsed { ">" } else { "v" };
                let row_count = group.row_count.to_string();
                let key = if group.row_count == 1 {
                    "datatable.grid.group_header.row_singular"
                } else {
                    "datatable.grid.group_header.row_plural"
                };
                let label = crate::localization::format(
                    key,
                    &[
                        ("marker", marker),
                        ("group_label", &group.label),
                        ("row_count", &row_count),
                    ],
                );
                paint_txt_bold(
                    window,
                    cx,
                    &label,
                    ox + rhw + 8.0,
                    y + (row_h - fs) * 0.5,
                    theme.pivot_total_fg,
                    Some(cols_w - 16.0),
                );
                fill_quad(window, ox, y + row_h, rhw + cols_w, 1.0, theme.grid_line);
                continue;
            }
            let row_sel = is_row_selected(&data.selection, dr);
            let alt = dr % 2 == 1;
            if row_sel {
                fill_quad(window, ox + rhw, y, cols_w, row_h, theme.selection_bg);
            } else if alt {
                fill_quad(window, ox + rhw, y, cols_w, row_h, theme.alt_row_bg);
            }
            // Windowed rows that are not resident paint as an empty
            // placeholder row (background + grid lines only) — the host is
            // already paging them in.
            let Some(row_idx) = data.resident_row(dr) else {
                fill_quad(window, ox, y + row_h, rhw + cols_w, 1.0, theme.grid_line);
                continue;
            };
            if !row_sel {
                if let Some(Some(bg)) = data.row_backgrounds.get(row_idx) {
                    fill_quad(window, ox + rhw, y, cols_w, row_h, *bg);
                }
            }

            let freeze_edge = ox + rhw + data.frozen_width();
            data.visit_display_columns(sx, |ci, col_x, w, is_frozen| {
                let x = ox + col_x;
                if is_frozen {
                    if x + w < ox + rhw || x > freeze_edge {
                        return;
                    }
                } else if x + w <= freeze_edge || x > ox + sw {
                    return;
                }
                if ci >= data.rows[row_idx].len() || ci >= data.resolved_formats.len() {
                    return;
                }
                let cell_sel = is_cell_selected(&data.selection, dr, ci);
                if cell_sel {
                    fill_quad(window, x, y, w, row_h, theme.selection_bg);
                }
                let cell = &data.rows[row_idx][ci];
                let fmt = &data.resolved_formats[ci];
                // Conditional formatting: the single `is_empty` check keeps
                // the common no-rules case at zero per-cell cost.
                let effect = if data.conditionals.is_empty() {
                    None
                } else {
                    data.conditionals
                        .column(ci)
                        .and_then(|cc| cc.evaluate(cell))
                };
                let is_null = matches!(cell, crate::data::CellValue::None);
                if is_null && fmt.null.background && !cell_sel {
                    fill_quad(window, x, y, w, row_h, theme.null_bg);
                }
                if let Some(effect) = &effect {
                    // Conditional backgrounds and data bars layer like the
                    // zebra stripe and null fill: the selection highlight
                    // replaces them, so a selected cell stays unmistakably
                    // selected. (`cell_sel` is also true for cells inside a
                    // selected row/column.)
                    if !cell_sel {
                        if let Some(bg) = effect.bg {
                            fill_quad(window, x, y, w, row_h, bg);
                        }
                        if let (Some(frac), Some(bar)) = (effect.bar_fraction, effect.bar_color) {
                            // Slightly inset so the bar reads as a bar
                            // against the row, not a full-cell fill.
                            fill_quad(window, x + 1.0, y + 2.0, (w - 2.0) * frac, row_h - 4.0, bar);
                        }
                    }
                }
                // Grid-wide find highlight (theme-agnostic amber, the universal
                // find convention). Painted AFTER the null fill and conditional
                // backgrounds/bars so a match stays visible on cells those
                // opaque fills cover; a plain match still yields to the
                // selection highlight, while the focused match overlays
                // everything so it can never be lost.
                if !data.search_matches.is_empty() {
                    let is_active_match = data.search_active == Some((dr, ci));
                    if is_active_match {
                        fill_quad(window, x, y, w, row_h, gpui::hsla(0.09, 0.95, 0.55, 0.60));
                    } else if !cell_sel && data.search_matches.contains(&(dr, ci)) {
                        fill_quad(window, x, y, w, row_h, gpui::hsla(0.14, 0.90, 0.55, 0.38));
                    }
                }
                // Formula references: a faint column tint, and a colored
                // outline on each referenced cell (drawn over the selection).
                if !data.reference_highlights.is_empty() {
                    if let Some(tint) = data.reference_highlights.columns.get(&ci) {
                        fill_quad(window, x, y, w, row_h, Hsla { a: 0.10, ..*tint });
                    }
                    if let Some(outline) = data.reference_highlights.cells.get(&(row_idx, ci)) {
                        fill_quad(
                            window,
                            x,
                            y,
                            w,
                            row_h,
                            Hsla {
                                a: 0.16,
                                ..*outline
                            },
                        );
                        fill_quad(window, x, y, w, 2.0, *outline);
                        fill_quad(window, x, y + row_h - 2.0, w, 2.0, *outline);
                        fill_quad(window, x, y, 2.0, row_h, *outline);
                        fill_quad(window, x + w - 2.0, y, 2.0, row_h, *outline);
                    }
                }
                let (text, is_neg) = if is_null {
                    (fmt.null.text.clone(), false)
                } else {
                    crate::format::format_cell(cell, fmt)
                };
                let paint = if is_null {
                    crate::format::ValueLabelPaint {
                        primary: text.clone(),
                        suffix: None,
                        tooltip: None,
                    }
                } else {
                    crate::format::value_label_paint(&text, fmt)
                };
                // One paintable line, bounded by the column: a value far
                // longer than the box is cut before it is scanned, so a cell
                // holding a document costs the same as a short one. Spans
                // below are computed on this same text.
                let text = single_line(crate::text_style::visible_prefix(&paint.primary, w, cw))
                    .into_owned();
                // A conditional foreground beats every default text color;
                // it stays applied over a selection so rule-driven emphasis
                // survives highlighting.
                let color = if let Some(fg) = effect.as_ref().and_then(|e| e.fg) {
                    fg
                } else if is_null {
                    theme.null_fg
                } else if is_neg && fmt.number.show_negative_red {
                    theme.negative_fg
                } else {
                    theme.text_fg
                };
                let ty = y + (row_h - fs) * 0.5;
                // Shape once, then align by the true laid-out width so
                // right/center columns holding double-width glyphs (CJK, emoji)
                // land correctly rather than drifting by the monospace estimate.
                // Conditional bold rides the existing bold face. When a null
                // placeholder is italic AND a rule asks for bold, italic wins
                // (`shape_fitted` picks one face; a bold-italic face is not
                // shaped today).
                // Host syntax colors, unless a conditional text color (the
                // user's own rule) already decided the color. Only the
                // visible prefix is ever styled, and spans are cached per
                // cell, so huge values cost nothing extra per frame.
                let spans = if is_null
                    || !data.text_styling.is_active()
                    || effect.as_ref().is_some_and(|e| e.fg.is_some())
                {
                    None
                } else {
                    data.columns.get(ci).and_then(|column| {
                        data.text_styling
                            .spans_for(row_idx, ci, &column.name, &text)
                    })
                };
                let italic = is_null && fmt.null.italic;
                let bold = effect.as_ref().is_some_and(|e| e.bold);
                let max_w = w - 2.0 * CELL_TEXT_INSET;
                // Shaped once per cell and kept across frames; a steady
                // scroll pays one hash per visible cell.
                let fingerprint = super::shape_cache::fingerprint(
                    &text,
                    color,
                    max_w,
                    italic,
                    bold,
                    fs,
                    spans.as_deref(),
                );
                let shaped = data
                    .shape_cache
                    .get_or_shape((row_idx, ci), fingerprint, || {
                        shape_fitted_spans(
                            &text,
                            color,
                            Some(max_w),
                            italic,
                            bold,
                            spans.as_deref(),
                        )
                    });
                if let Some(shaped) = shaped {
                    let text_w = f32::from(shaped.width);
                    let tx = match fmt.alignment() {
                        crate::config::TextAlignment::Left => x + CELL_TEXT_INSET,
                        crate::config::TextAlignment::Center => x + (w - text_w) * 0.5,
                        crate::config::TextAlignment::Right => x + w - text_w - CELL_TEXT_INSET,
                    };
                    let _ = shaped.paint(
                        Point {
                            x: px(tx),
                            y: px(ty),
                        },
                        line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                    if let Some(suffix) = &paint.suffix {
                        let suffix_x = tx + text_w;
                        paint_txt(
                            window,
                            cx,
                            suffix,
                            suffix_x,
                            ty,
                            theme.muted_text,
                            Some(w - suffix_x - CELL_TEXT_INSET),
                        );
                    }
                }
                fill_quad(window, x + w, y, 1.0, row_h, theme.grid_line);
            });
            fill_quad(window, ox, y + row_h, rhw + cols_w, 1.0, theme.grid_line);
        }
    });

    let row_header_clip = clip(ox, oy + data_y, rhw, sh - data_y - rsv_h);
    window.with_content_mask(row_header_clip, |window| {
        for dr in first_row..last_row {
            let y = oy + data_y + (dr as f32 * row_h) - sy;
            if y + row_h < oy + data_y || y > oy + sh {
                continue;
            }
            if data.group(dr).is_some() {
                fill_quad(window, ox, y, rhw, row_h, theme.pivot_group_bg);
                fill_quad(window, ox, y + row_h, rhw, 1.0, theme.grid_line);
                continue;
            }
            let row_sel = is_row_selected(&data.selection, dr);
            let alt = dr % 2 == 1;
            let rh_bg = if row_sel {
                theme.selection_bg
            } else if alt {
                theme.alt_row_bg
            } else {
                theme.row_header_bg
            };
            fill_quad(window, ox, y, rhw, row_h, rh_bg);
            // Row numbers right-align against the frozen separator, the way
            // Excel and Numbers rail them — reads as a deliberate gutter, not
            // stray digits. Clamped to a 4px left inset so a 6-digit number
            // (100k+ rows) can't spill out the left of the gutter.
            let num = data.row_number(dr).to_string();
            let num_w = text_w_approx(&num, cw);
            let num_x = (ox + rhw - num_w - 6.0).max(ox + 4.0);
            paint_txt(
                window,
                cx,
                &num,
                num_x,
                y + (row_h - fs) * 0.5,
                theme.header_fg,
                None,
            );
            // Per-row action icons on the LEFT of the gutter (the widened
            // width was already reserved on `GridState`). Muted at rest, lit to
            // the accent on hover — mirroring how the column SortButton reveals
            // itself. Painted as vector paths (no font/emoji dependency).
            if data.row_actions_enabled {
                let icon_y = y + (row_h - ROW_ACTION_ICON_SIZE) * 0.5;
                // A dimmed rest color so the icons read as quiet affordances,
                // not data; the accent on hover signals they are clickable.
                let mut rest = theme.header_fg;
                rest.a *= 0.55;
                let vx = ox + row_action_view_x();
                let view_hovered =
                    matches!(data.hover_hit, Some(HitResult::RowHeaderView(h)) if h == dr);
                let view_color = if view_hovered {
                    theme.sort_indicator
                } else {
                    rest
                };
                paint_eye(window, vx, icon_y, ROW_ACTION_ICON_SIZE, view_color);
                if data.row_actions_edit {
                    let ex = ox + row_action_edit_x();
                    let edit_hovered =
                        matches!(data.hover_hit, Some(HitResult::RowHeaderEdit(h)) if h == dr);
                    let edit_color = if edit_hovered {
                        theme.sort_indicator
                    } else {
                        rest
                    };
                    paint_pencil(window, ex, icon_y, ROW_ACTION_ICON_SIZE, edit_color);
                }
            }
            fill_quad(window, ox, y + row_h, rhw, 1.0, theme.grid_line);
        }
    });

    fill_quad(window, ox, oy, sw, hdr_h, theme.header_bg);
    let header_clip = clip(ox + rhw, oy, sw - rhw - rsv_w, hdr_h);
    window.with_content_mask(header_clip, |window| {
        let freeze_edge = ox + rhw + data.frozen_width();
        data.visit_display_columns(sx, |ci, col_x, w, is_frozen| {
            let x = ox + col_x;
            if is_frozen {
                if x + w < ox + rhw || x > freeze_edge {
                    return;
                }
            } else if x + w <= freeze_edge || x > ox + sw {
                return;
            }
            if ci >= data.columns.len() {
                return;
            }
            let col = &data.columns[ci];
            if is_column_selected(&data.selection, ci) {
                fill_quad(window, x, oy, w, hdr_h, theme.selection_bg);
            }
            if data.grouped_column == Some(ci) {
                fill_quad(window, x, oy + hdr_h - 3.0, w, 3.0, theme.sort_indicator);
            }
            if let Some(tint) = data.reference_highlights.columns.get(&ci) {
                fill_quad(window, x, oy, w, hdr_h, Hsla { a: 0.16, ..*tint });
                fill_quad(window, x, oy + hdr_h - 3.0, w, 3.0, *tint);
            }
            // Column headers echo their column's data alignment, so a numeric
            // column's label sits over its right-aligned values instead of
            // floating hard-left across the gap. The right gutter is always
            // reserved for the hover/sort button (28px), widening to clear the
            // 🔽 active-filter marker (→ 46px, its glyph starts ~42.7px in from
            // the column's right edge) when this column is filtered, so neither
            // a right-aligned label nor a truncated left-aligned one collides
            // with the glyphs. A right-aligned label only shifts right when it
            // genuinely fits; otherwise it falls back to the left edge and
            // ellipsizes there.
            let filter_active = data.filters_active.get(ci).copied().unwrap_or(false);
            let right_reserve = if filter_active { 46.0 } else { 28.0 };
            let label_max = w - right_reserve;
            let label_y = oy + (hdr_h - fs) * 0.5;
            let right_aligned = data
                .resolved_formats
                .get(ci)
                .is_some_and(|fmt| matches!(fmt.alignment(), crate::config::TextAlignment::Right));
            // Shape once, then right-align by the true laid-out width when it
            // fits (double-width glyphs included); otherwise fall back to the
            // left edge and let it ellipsize there.
            if let Some(shaped) =
                shape_fitted(&col.name, theme.header_fg, Some(label_max), false, true)
            {
                let tw = f32::from(shaped.width);
                let label_x = if right_aligned && tw <= label_max - 8.0 {
                    x + w - right_reserve - tw
                } else {
                    x + 8.0
                };
                let _ = shaped.paint(
                    Point {
                        x: px(label_x),
                        y: px(label_y),
                    },
                    line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            let btn_w = 20.0;
            let btn_x = x + w - btn_w;
            let btn_y = oy + 4.0;
            let btn_h = hdr_h - 8.0;
            let sorted = matches!(data.sort, Some((sc, _)) if sc == ci);
            let hovered = matches!(
                data.hover_hit,
                Some(HitResult::SortButton(h) | HitResult::ColumnHeader(h)) if h == ci
            );
            // The sort affordance stays quiet at rest: the outlined button
            // (with a "-" cycle hint) appears only while the column header is
            // hovered, and a sorted column shows just the accent direction
            // glyph. The hit target itself is unchanged.
            if hovered && !sorted {
                fill_quad(window, btn_x, btn_y, btn_w, btn_h, theme.header_bg);
                // 1px outline around the button (top, bottom, left, right).
                fill_quad(window, btn_x, btn_y, btn_w, 1.0, theme.grid_line);
                fill_quad(
                    window,
                    btn_x,
                    btn_y + btn_h - 1.0,
                    btn_w,
                    1.0,
                    theme.grid_line,
                );
                fill_quad(window, btn_x, btn_y, 1.0, btn_h, theme.grid_line);
                fill_quad(
                    window,
                    btn_x + btn_w - 1.0,
                    btn_y,
                    1.0,
                    btn_h,
                    theme.grid_line,
                );
            }
            let indicator = match data.sort {
                Some((sc, SortDirection::Ascending)) if sc == ci => {
                    Some(("↑", theme.sort_indicator, true))
                }
                Some((sc, SortDirection::Descending)) if sc == ci => {
                    Some(("↓", theme.sort_indicator, true))
                }
                _ if hovered => Some(("-", theme.header_fg, false)),
                _ => None,
            };
            if let Some((ind, ind_color, ind_bold)) = indicator {
                paint_icon(
                    window,
                    cx,
                    ind,
                    btn_x + (btn_w - cw * ICON_SCALE) * 0.5,
                    oy + (hdr_h - fs * ICON_SCALE) * 0.5,
                    ind_color,
                    ind_bold,
                );
            }
            if filter_active {
                paint_funnel(
                    window,
                    btn_x - fs * ICON_SCALE - 4.0,
                    oy + (hdr_h - fs * ICON_SCALE) * 0.5,
                    fs * ICON_SCALE,
                    theme.sort_indicator,
                );
            }
            fill_quad(window, x + w, oy, 1.0, hdr_h, theme.grid_line);
        });
    });
    fill_quad(window, ox, oy, rhw, hdr_h, theme.row_header_bg);

    fill_quad(window, ox, oy + hdr_h, sw, 1.0, theme.grid_line);
    fill_quad(window, ox + rhw, oy, 1.0, sh, theme.grid_line);
    let frozen_w = data.frozen_width();
    if frozen_w > 0.0 {
        fill_quad(window, ox + rhw + frozen_w, oy, 1.0, sh, theme.grid_line);
    }

    // Empty result set: a quiet centered hint instead of a bare void. The
    // text is host-configurable (and localizable) via `GridConfig::empty_text`.
    if data.display_row_count() == 0 && !data.empty_text.is_empty() {
        let ty = oy + hdr_h + (sh - hdr_h - fs).max(0.0) * 0.35;
        // Shape once, then center by the true laid-out width so a localized
        // hint (CJK, RTL) sits centered rather than off by the estimate.
        if let Some(shaped) = shape_fitted(
            &data.empty_text,
            theme.muted_text,
            Some(sw - rhw - 16.0),
            false,
            false,
        ) {
            let tw = f32::from(shaped.width);
            let tx = (ox + rhw + ((sw - rhw) - tw) * 0.5).max(ox + rhw + 8.0);
            let _ = shaped.paint(
                Point {
                    x: px(tx),
                    y: px(ty),
                },
                line_height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
    }

    if let Some((start, current)) = data.drag_rect {
        // `drag_rect` corners are grid-relative; shift by the grid origin to
        // paint them in the window's absolute coordinate space. Clipped to the
        // grid bounds so a drag past the edge cannot paint outside the grid.
        let (sx0, sy0) = (ox + f32::from(start.x), oy + f32::from(start.y));
        let (sx1, sy1) = (ox + f32::from(current.x), oy + f32::from(current.y));
        let (rx, ry) = (sx0.min(sx1), sy0.min(sy1));
        let (rw, rh) = ((sx1 - sx0).abs(), (sy1 - sy0).abs());
        // Accent marquee outline so the drag rectangle reads while cells
        // beneath are still catching up with the live selection.
        window.with_content_mask(clip(ox, oy, sw, sh), |window| {
            window.paint_quad(PaintQuad {
                bounds: Bounds {
                    origin: Point {
                        x: px(rx),
                        y: px(ry),
                    },
                    size: size(px(rw), px(rh)),
                },
                background: hsla_const(0.0, 0.0, 0.0, 0.0).into(),
                border_color: theme.sort_indicator,
                border_widths: gpui::Edges::all(px(1.0)),
                corner_radii: Default::default(),
                border_style: Default::default(),
            });
        });
    }

    paint_scrollbars(data, window, ox0, oy0, sw, sh, theme);

    // Focus-visible ring (WCAG 2.4.7): a 1px accent frame around the grid
    // signals that it holds keyboard focus, so a keyboard user always knows
    // where input goes even before a cell is selected. Painted last so it sits
    // above cells, grid lines, and scrollbars; themable via `sort_indicator`
    // (the accent role already used for sort/selection affordances).
    if data.focused {
        let ring = theme.sort_indicator;
        fill_quad(window, ox0, oy0, sw, 1.0, ring);
        fill_quad(window, ox0, oy0 + sh - 1.0, sw, 1.0, ring);
        fill_quad(window, ox0, oy0, 1.0, sh, ring);
        fill_quad(window, ox0 + sw - 1.0, oy0, 1.0, sh, ring);
    }

    // The context menu is no longer painted here. It is rendered as a
    // `deferred` + `anchored` overlay in `widget.rs` so that it paints — and
    // receives mouse events — on top of everything, including regions outside
    // the grid widget's layout bounds (e.g. a host header above the grid). The
    // filter panel uses the same overlay mechanism, so it is not painted here
    // either.
}

fn text_w_approx(text: &str, char_width: f32) -> f32 {
    text.chars().count() as f32 * char_width
}

pub(crate) fn paint_status_bar(
    data: &StatusBarData,
    window: &mut Window,
    cx: &mut App,
    bounds: Bounds<Pixels>,
) {
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);
    let sw = f32::from(bounds.size.width);
    let sh = f32::from(bounds.size.height);
    let theme = &data.theme;
    let fs = data.font_size;

    fill_quad(window, ox, oy, sw, sh, theme.header_bg);
    fill_quad(window, ox, oy, sw, 1.0, theme.grid_line);

    let text_system = window.text_system().clone();
    let font_size = px(fs);
    let line_height = px(fs * 1.2);
    let font = grid_font();
    let run = gpui::TextRun {
        len: data.text.len(),
        color: theme.text_fg,
        font,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let shaped = text_system.shape_line(data.text.clone().into(), font_size, &[run], None);
    let _ = shaped.paint(
        Point {
            x: px(ox + 8.0),
            y: px(oy + (sh - fs) * 0.5),
        },
        line_height,
        TextAlign::Left,
        None,
        window,
        cx,
    );
}

// Re-export MenuAction so widget code can mention it without a long path.
#[allow(unused_imports)]
pub(crate) use menu::MenuAction as _MenuAction;

#[cfg(test)]
mod tests {
    use super::floor_char_boundary;

    /// The truncation slice must land on char boundaries for multi-byte
    /// input — a mid-char index would panic the paint pass.
    #[test]
    fn floor_char_boundary_handles_multibyte_input() {
        let s = "a👍字م"; // ASCII, emoji (4 bytes), CJK (3), Arabic (2)
        for idx in 0..=s.len() + 2 {
            let b = floor_char_boundary(s, idx);
            assert!(b <= s.len());
            assert!(
                s.is_char_boundary(b),
                "idx {idx} floored to non-boundary {b}"
            );
            // Never floors past the char containing `idx`.
            assert!(idx.min(s.len()) - b < 4);
        }
        assert_eq!(floor_char_boundary(s, 0), 0);
        assert_eq!(floor_char_boundary(s, s.len()), s.len());
        assert_eq!(floor_char_boundary("", 5), 0);
        // Slicing at the floored index never panics.
        let _ = &s[..floor_char_boundary(s, 3)];
        let _ = &s[..floor_char_boundary(s, 6)];
    }
}
