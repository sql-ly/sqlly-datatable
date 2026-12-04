//! `GridState` plus all non-paint behaviour: input, scrollbars, drag,
//! sort/filter, scrolling, hit-testing, edge-scroll coordination, filter-prompt
//! cursor handling.

use crate::compare_cells;
use crate::data::{CellValue, ColumnKind, GridData, GridDataError};
use crate::filter::{
    parse_ymd_to_unix, uses_number_ops, ColumnFilter, CompiledFilter, FilterPredicate,
    FilterScratch, NumberOp, TextOp,
};
use crate::format::format_cell;
use crate::grid::scroll_physics::{scroll_now, ScrollPhysics};
use crate::grid::state::state_inner::apply_edge_scroll;
use crate::grid::theme::{GridTheme, GridThemePair};

use crate::config::{GridConfig, ResolvedColumnFormat};
use gpui::{
    px, App, Bounds, FocusHandle, Hsla, Keystroke, MouseButton, Pixels, Point, ScrollHandle, Size,
    TouchPhase,
};
use std::collections::{HashMap, HashSet};
// The wall clock: `std::time::Instant` panics on wasm32-unknown-unknown, so
// the web build swaps in `web_time` (same API) — mirroring scroll_physics.
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

// Pull selection / menu types into scope unqualified for this module's impl.
use crate::grid::menu as menu_mod;
#[allow(unused_imports)]
pub(crate) use crate::grid::menu::{ContextMenu, MenuAction, MenuItem};
use crate::grid::selection::{
    is_cell_selected, is_row_selected, HitResult, ScrollbarAxis, Selection, SortDirection,
};

use crate::grid::context_menu::{
    ColumnContext, ContextMenuItem, ContextMenuProviderHandle, ContextMenuRequest,
    ContextMenuSelection, ContextMenuTarget, PendingCustomContextMenuAction, RequestRows,
};
use crate::grid::widget::{ContextMenuVisibilityHandler, RowAction, RowActionsHandle};

mod columns;
mod context_menu_ops;
mod filter_panel;
mod hit_test;
mod keyboard;
mod mouse;
mod scroll;

pub use filter_panel::{FilterInput, FilterPanel, FilterValueRow, TextInput};

/// See [`GridState::row_lookup`].
#[derive(Clone, Copy)]
pub(crate) struct RowLookup<'a> {
    window: Option<RowWindow>,
    grouped_rows: Option<&'a [GridDisplayRow]>,
    display_indices: &'a [usize],
    resident_rows: usize,
}

impl RowLookup<'_> {
    /// Same as [`GridState::resident_row_for_display`].
    pub(crate) fn resident(&self, display_row: usize) -> Option<usize> {
        match self.window {
            Some(w) => display_row
                .checked_sub(w.offset)
                .filter(|r| *r < self.resident_rows && display_row < w.total_rows),
            None => match self.grouped_rows {
                Some(rows) => match rows.get(display_row) {
                    Some(GridDisplayRow::Data { source_row, .. }) => Some(*source_row),
                    _ => None,
                },
                None => self.display_indices.get(display_row).copied(),
            },
        }
    }
}

/// Inline constructor / state mutators used by the widget's render loop.
/// Kept in its own submodule so this module remains the public surface while
/// its helpers are exposed for unit tests.
pub mod state_inner {
    use super::{
        format_cell, CellValue, GridState, HitResult, Pixels, Point, ResolvedColumnFormat,
    };
    pub use crate::grid::selection::screen_to_content;
    pub use crate::grid::selection::to_grid_relative;
    use std::fmt::Write as _;

    /// Per-tick edge-scroll velocity in pixels (positive scrolls the content
    /// forward; the caller applies sign). Three staged bands spaced 30 px
    /// apart, each a little faster than the last as the pointer approaches the
    /// edge, with a final "really fast" tier inside 30 px. Ticks fire every
    /// [`EDGE_SCROLL_TICK_MS`] (~60 fps), so px/sec ≈ px/tick × 62.5:
    ///
    /// | distance from edge | px/tick |  ~px/sec @ 60fps |
    /// |--------------------|---------|------------------|
    /// | > 90               | 0       | (no scroll)      |
    /// | 60 ..= 90          | 4       | 250              |
    /// | 30 ..= 60          | 8       | 500              |
    /// | < 30               | 16      | 1000 (really fast)|
    /// | < 0 (past edge)    | 16      | (saturate)       |
    const REALLY_FAST: f32 = 16.0;
    pub fn edge_scroll_speed(dist_from_edge: f32) -> f32 {
        if dist_from_edge > 90.0 {
            return 0.0;
        }
        if dist_from_edge < 0.0 {
            // Cursor dragged past the edge: saturate at the really-fast speed
            // so going further out never exceeds the closest in-bounds band.
            return REALLY_FAST;
        }
        if dist_from_edge < 30.0 {
            REALLY_FAST
        } else if dist_from_edge < 60.0 {
            8.0
        } else {
            4.0
        }
    }

    pub fn apply_edge_scroll(state: &mut GridState) -> bool {
        if !state.is_dragging {
            return false;
        }
        let Some(pos) = state.last_mouse_pos else {
            return false;
        };
        let bounds = state.bounds;
        // `pos` (last_mouse_pos) is grid-relative, and the viewport edges are
        // FIXED in that same frame — they don't move when the content scrolls
        // underneath. So distance-from-edge MUST be measured grid-relative.
        // Adding the scroll offset here (as this once did) slides the 90 px
        // trigger bands along with the content: the forward band collapses to
        // zero the moment any scrolling begins (instant max speed, no staged
        // acceleration) and the reverse band grows past 90 px and never
        // fires — so edge-scroll works only before you've scrolled at all.
        let vw: f32 = bounds.size.width.into();
        let vh: f32 = bounds.size.height.into();
        let px: f32 = pos.x.into();
        let py: f32 = pos.y.into();
        let right_dist = vw - px;
        let left_dist = px - state.row_header_width;
        let bottom_dist = vh - py;
        let top_dist = py - state.header_height;
        let mut dx = 0.0_f32;
        let mut dy = 0.0_f32;
        if right_dist < 90.0 && right_dist <= left_dist {
            dx = edge_scroll_speed(right_dist);
        } else if left_dist < 90.0 {
            dx = -edge_scroll_speed(left_dist);
        }
        if bottom_dist < 90.0 && bottom_dist <= top_dist {
            dy = edge_scroll_speed(bottom_dist);
        } else if top_dist < 90.0 {
            dy = -edge_scroll_speed(top_dist);
        }
        if dx == 0.0 && dy == 0.0 {
            return false;
        }
        state.scroll_one_edge_tick(dx, dy);
        if state.drag_start.is_some() {
            state.update_drag_from_last();
        }
        true
    }

    #[must_use]
    pub fn format_current_status(state: &GridState) -> String {
        let scroll = state.scroll_handle.offset();
        let (click_col, click_row) = col_row_from_hit(state.click_hit);
        let (hover_col, hover_row) = col_row_from_hit(state.hover_hit);
        let mut out = String::new();
        let _ = write!(
            out,
            "Click: {}  Scroll@Click: {}  Cell: {}  |  Cur: {}  Scroll: {}  Over: {}",
            fmt_point(state.click_pos),
            fmt_point(state.scroll_at_click),
            fmt_cr(click_col, click_row),
            fmt_point(state.last_mouse_pos),
            fmt_point(Some(scroll)),
            fmt_cr(hover_col, hover_row),
        );
        out
    }

    fn col_row_from_hit(hit: Option<HitResult>) -> (Option<usize>, Option<usize>) {
        match hit {
            Some(HitResult::Cell(r, c)) => (Some(c), Some(r)),
            Some(HitResult::RowHeader(r)) => (None, Some(r)),
            Some(HitResult::ColumnHeader(c)) | Some(HitResult::SortButton(c)) => (Some(c), None),
            _ => (None, None),
        }
    }

    fn fmt_point(p: Option<Point<Pixels>>) -> String {
        match p {
            Some(p) => format!("({:.0}, {:.0})", f32::from(p.x), f32::from(p.y)),
            None => "—".into(),
        }
    }

    fn fmt_cr(c: Option<usize>, r: Option<usize>) -> String {
        match (c, r) {
            (Some(c), Some(r)) => format!("(col {c}, row {r})"),
            (Some(c), None) => format!("(col {c})"),
            (None, Some(r)) => format!("(row {r})"),
            (None, None) => "—".into(),
        }
    }

    #[must_use]
    pub fn cell_text(cell: &CellValue, fmt: &ResolvedColumnFormat) -> String {
        format_cell(cell, fmt).0
    }
}

/// Width, in pixels, of vertical and horizontal scrollbar strips.
/// Selections spanning at most this many rows hand their context-menu
/// request a private copy of just those rows; larger ones share the grid's
/// row snapshot.
const CONTEXT_MENU_SUBSET_ROWS: usize = 4096;

pub const SCROLLBAR_SIZE: f32 = 20.0;
/// Polling interval used to drive auto-scroll during drag.
pub const EDGE_SCROLL_TICK_MS: u64 = 16;

/// Row-number gutter width, in pixels, when no row-action icons are shown.
pub(crate) const DEFAULT_ROW_HEADER_WIDTH: f32 = 50.0;
/// Painted (and hit-tested) size of each row-action gutter icon.
pub(crate) const ROW_ACTION_ICON_SIZE: f32 = 14.0;
/// Left inset from the gutter's left edge to the View icon.
pub(crate) const ROW_ACTION_LEFT_PAD: f32 = 4.0;
/// Horizontal gap between the View and Edit icons.
pub(crate) const ROW_ACTION_GAP: f32 = 6.0;
/// Width reclaimed from the blank space between Edit and the row number when
/// both actions are present. This keeps the widened icon pair balanced within
/// the existing gutter width instead of pushing the data columns right.
pub(crate) const ROW_ACTION_NUMBER_GAP_RECLAIM: f32 = 4.0;

/// Extra gutter width, in pixels, reserved on the LEFT for the row-action
/// icons so they never overlap the right-aligned row number. View-only fits
/// one icon (`+18`); an editable grid fits both View and Edit (`+34`). Paint
/// and hit-test both derive the icon x-positions from the same constants, so
/// widening here keeps the whole grid layout (columns, scrollbars, hit-test)
/// consistent — every consumer already reads the single `row_header_width`.
#[must_use]
pub(crate) fn row_actions_gutter_extra(edit_enabled: bool) -> f32 {
    if edit_enabled {
        ROW_ACTION_LEFT_PAD + ROW_ACTION_ICON_SIZE + ROW_ACTION_GAP + ROW_ACTION_ICON_SIZE
            - ROW_ACTION_NUMBER_GAP_RECLAIM
    } else {
        ROW_ACTION_LEFT_PAD + ROW_ACTION_ICON_SIZE
    }
}

/// Left x of the View icon, relative to the gutter's left edge.
#[must_use]
pub(crate) fn row_action_view_x() -> f32 {
    ROW_ACTION_LEFT_PAD
}

/// Left x of the Edit icon, relative to the gutter's left edge.
#[must_use]
pub(crate) fn row_action_edit_x() -> f32 {
    ROW_ACTION_LEFT_PAD + ROW_ACTION_ICON_SIZE + ROW_ACTION_GAP
}

/// Read-only description of one section in a grouped flat grid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowGroup {
    /// Formatted value shown in the section header.
    pub label: String,
    /// Number of filtered rows in this section, including hidden rows when
    /// the section is collapsed.
    pub row_count: usize,
    /// Whether the section currently hides its rows.
    pub collapsed: bool,
}

/// One visual row in the flat grid's presentation layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GridDisplayRow {
    GroupHeader { group: usize },
    Data { source_row: usize, flat_row: usize },
}

/// Windowed-row mode: the grid presents `total_rows` virtual rows (scrollbar,
/// row numbers, hit-testing, selection all speak the virtual index space)
/// while `data.rows` holds only a resident window of them starting at
/// `offset`. The host pages rows in/out with [`GridState::set_row_window`] as
/// the user scrolls, keeping memory O(window) for arbitrarily large sets.
/// Sorting and filtering are disabled while a window is active — the grid
/// only sees a slice of the data, so a resident-only sort would lie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowWindow {
    /// Total rows in the virtual set.
    pub total_rows: usize,
    /// Virtual index of `data.rows[0]`.
    pub offset: usize,
}

/// Cells and columns a formula being edited refers to, each in the color of
/// its part of the formula. See [`GridState::set_reference_highlights`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReferenceHighlights {
    /// `(source row, column)` → outline color.
    pub cells: std::collections::HashMap<(usize, usize), Hsla>,
    /// Column → tint color (painted faintly behind the column, and as a
    /// header underline).
    pub columns: std::collections::HashMap<usize, Hsla>,
}

impl ReferenceHighlights {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty() && self.columns.is_empty()
    }
}

/// Complete grid state owned by a GPUI `Entity<GridState>`.
#[derive(Debug)]
pub struct GridState {
    pub data: GridData,
    pub config: GridConfig,
    /// When `Some`, the grid is in windowed-row mode (see [`RowWindow`]).
    pub window: Option<RowWindow>,
    /// Cached resolved-format list, kept in sync with `data.columns` and
    /// `config`. Paint, copy, and filter read this directly instead of
    /// recomputing per cell.
    /// Resolved per-column formats, behind an `Arc` so the pivot and
    /// background work can share them without deep-copying every column's
    /// format. Indexing and iteration are unchanged via `Deref`.
    pub resolved_formats: Arc<Vec<ResolvedColumnFormat>>,
    /// Resolved conditional-formatting rules (see [`crate::conditional`]),
    /// kept in sync with `config.conditional_rules`, the columns, and the
    /// resident rows (the color-scale / data-bar min/max statistics are
    /// computed over the rows currently in memory). Arc'd so a rebuild is a
    /// pointer swap.
    pub resolved_conditionals: Arc<crate::conditional::ResolvedConditionals>,
    /// Which columns the host's [`crate::text_style::CellTextStyler`] colors,
    /// plus the per-cell span cache. Rebuilt with the conditionals.
    pub(crate) text_styling: Arc<crate::text_style::TextStyling>,
    /// Finished cell paint retained across frames (see `grid::shape_cache`).
    /// Only touched by the canvas prepaint.
    pub(crate) paint_cache: crate::grid::shape_cache::PaintCache,
    /// Bumped whenever something every cell's paint depends on changes in
    /// place (formats, conditional rules or their statistics, the resident
    /// rows), so the paint cache starts over.
    pub(crate) paint_generation: u64,
    /// Bumped whenever `data.rows` changes; tags [`Self::rows_snapshot`].
    pub(crate) rows_generation: u64,
    /// Shared copy of `data.rows` for consumers off the grid entity (pivot,
    /// chart, wide context-menu requests). Built on first need and dropped
    /// as soon as the rows change, so a grid nobody asks keeps one copy.
    rows_snapshot: Option<Arc<Vec<Vec<CellValue>>>>,
    /// A paced scroll repaint is already scheduled (see
    /// [`Self::scroll_repaint_delay`]).
    pub(crate) scroll_notify_pending: bool,
    /// When the last scroll-driven repaint was requested.
    pub(crate) last_scroll_notify: Option<Instant>,
    pub display_indices: Arc<Vec<usize>>,
    /// The presentation rows (section headers interleaved with data rows)
    /// while grouped. `None` when ungrouped: display row `i` is then simply
    /// data row `display_indices[i]`, so no per-row mapping is stored.
    grouped_rows: Option<Arc<Vec<GridDisplayRow>>>,
    grouped_column: Option<usize>,
    pub(crate) row_groups: Arc<Vec<RowGroup>>,
    collapsed_group_labels: HashSet<String>,
    pub selection: Selection,
    /// Fixed corner of a keyboard/shift range selection (row, col). Set when a
    /// single cell is selected; held steady while shift+arrow moves the active
    /// corner. Mirrors the Swift grid's `ResultGridCellRange.anchor`.
    pub(crate) range_anchor: Option<(usize, usize)>,
    /// Moving corner of a keyboard/shift range selection (row, col). Mirrors
    /// the Swift grid's `ResultGridCellRange.extent`.
    pub(crate) range_active: Option<(usize, usize)>,
    pub sort: Option<(usize, SortDirection)>,
    pub filters: Vec<ColumnFilter>,
    /// Number of leading *display* columns that stay pinned while the rest
    /// scroll horizontally. Clamped to `display_columns.len()`.
    pub frozen_columns: usize,
    /// Display position → source column index. Columns omitted from this
    /// list are hidden. Default is identity (`0..n`).
    pub(crate) display_columns: Vec<usize>,
    /// Optional per-source-row background, painted after the zebra stripe
    /// and skipped on a selected cell. Empty means no override.
    pub row_backgrounds: Arc<Vec<Option<Hsla>>>,
    /// Formula-reference highlights, Excel style: `(source row, column)`
    /// cells outlined in a color, and whole columns tinted (with a colored
    /// header underline). Empty when nothing is highlighted.
    pub reference_highlights: Arc<ReferenceHighlights>,
    pub scroll_handle: ScrollHandle,
    pub focus_handle: FocusHandle,
    pub bounds: Bounds<Pixels>,
    pub row_height: f32,
    pub header_height: f32,
    pub row_header_width: f32,
    pub font_size: f32,
    pub char_width: f32,
    pub theme: GridTheme,
    /// The light/dark pair used when the widget follows the OS window
    /// appearance. Swap it (e.g. via
    /// [`crate::grid::widget::SqllyDataTable::set_theme_family`]) to change
    /// the shipped family — or supply a custom pair — while keeping
    /// automatic light/dark following.
    pub theme_family: GridThemePair,
    pub is_dragging: bool,
    pub drag_start: Option<Point<Pixels>>,
    pub drag_start_hit: Option<HitResult>,
    pub scroll_at_click: Option<Point<Pixels>>,
    pub last_mouse_pos: Option<Point<Pixels>>,
    pub status_bar_height: f32,
    /// When `true`, the debug status bar is painted at the bottom of the grid
    /// showing click position, scroll offset, and hovered cell. Off by
    /// default; enable via [`crate::SqllyDataTableBuilder::debug_bar`] or
    /// [`GridState::set_debug_bar_enabled`].
    pub debug_bar_enabled: bool,
    /// Paint the empty-result hint ([`GridConfig::empty_text`]). Mirrors
    /// [`crate::GridChrome::empty_state`]; set by the host widget.
    pub(crate) empty_state_hint: bool,
    pub click_pos: Option<Point<Pixels>>,
    pub click_hit: Option<HitResult>,
    pub hover_hit: Option<HitResult>,
    /// Header hover dwell: the hovered header's source column index and when
    /// the pointer began resting on it. Drives the header tooltip overlay
    /// once [`crate::tooltip::tooltip_show_delay`] elapses.
    pub header_hover: Option<(usize, Instant)>,
    /// Single-loop guard for the header-tooltip dwell timer (same pattern as
    /// `edge_scroll_active`).
    pub header_tooltip_timer_active: bool,
    pub resizing_col: Option<usize>,
    pub resize_start_x: f32,
    pub resize_start_width: f32,
    pub context_menu: Option<ContextMenu>,
    pub filter_panel: Option<FilterPanel>,
    pub pending_action: Option<(MenuAction, usize)>,
    pub(crate) pending_custom_context_menu_action: Option<PendingCustomContextMenuAction>,
    pub(crate) context_menu_provider: Option<ContextMenuProviderHandle>,
    /// Host callback for context-menu open/close, registered via
    /// [`crate::grid::SqllyDataTableBuilder::context_menu_visibility`].
    pub(crate) context_menu_visibility: Option<ContextMenuVisibilityHandler>,
    /// What the widget last reported to `context_menu_visibility`, so it can
    /// report edges rather than every frame.
    pub(crate) context_menu_reported_visible: bool,
    /// Optional per-row action icons (View / Edit) painted in the gutter.
    /// Registered via [`crate::grid::SqllyDataTableBuilder::row_actions`].
    /// `None` leaves the gutter unchanged (number only, default width).
    pub(crate) row_actions: Option<RowActionsHandle>,
    pub scrollbar_drag: Option<ScrollbarAxis>,
    pub scrollbar_drag_start_offset: f32,
    pub scrollbar_drag_start_pos: f32,
    /// Full window viewport size (updated each paint). Used to position the
    /// context menu against the window edges so it is never clipped by the
    /// grid area and flips up only when there is no room below on-screen.
    pub(crate) window_viewport: Size<Pixels>,
    /// `true` while a single edge-scroll timer task is running. Guards against
    /// `render` spawning a new task on every frame/notify during a drag, which
    /// would stack many concurrent 16 ms loops and multiply the scroll speed.
    pub(crate) edge_scroll_active: bool,
    /// macOS-style scroll feel: rubber-band overscroll with bounce-back and
    /// smooth wheel glide (see [`crate::grid::scroll_physics`]). Inert when
    /// [`crate::GridConfig::animations`] is off.
    pub(crate) scroll_physics: ScrollPhysics,
    /// `true` while a single scroll-physics timer task is running; same
    /// stacking guard as [`Self::edge_scroll_active`].
    pub(crate) scroll_anim_active: bool,
    /// Shared, immutable column metadata (index/name/kind) built once in
    /// `new()`. Cloned (O(1)) into every [`ContextMenuRequest`] so building a
    /// right-click request never walks the columns.
    pub(crate) column_meta: Arc<[ColumnContext]>,
    /// Weak handle to this state's own entity, set in
    /// [`SqllyDataTableBuilder::build`]. Lets [`GridState::spawn_background`]
    /// deliver results back to `self` from an async task.
    pub(crate) self_weak: Option<gpui::WeakEntity<GridState>>,
    /// When `Some`, a background task is in progress and the widget paints a
    /// loading overlay. Set by [`GridState::spawn_background`] /
    /// [`GridState::set_busy`]; cleared on completion.
    pub(crate) busy: Option<BusyState>,
    /// Bumped when the resident rows are replaced wholesale (row-window
    /// paging), so a long clipboard copy in progress knows its row indices
    /// no longer mean the same rows. Appends don't bump it.
    pub(crate) rows_epoch: u64,
    /// Grid-wide value search (see [`crate::grid::search`]). Empty query means
    /// no search is active. Matches are `(display_row, col)` pairs over the
    /// currently resident/visible rows, highlighted by the paint layer.
    pub(crate) search: SearchState,
    /// A typed filter-panel operand edit on a large grid is waiting to apply
    /// once typing pauses (see [`FILTER_APPLY_DEBOUNCE`]). Holds the edit
    /// count at the last keystroke, so the timer can tell whether typing
    /// continued while it slept.
    pub(crate) filter_apply_due: Option<u64>,
    filter_edit_count: u64,
    /// Single-loop guard for the filter-apply debounce timer.
    pub(crate) filter_apply_timer_active: bool,
}

/// Grids with at least this many rows apply typed filter operands once
/// typing pauses rather than on every keystroke.
const FILTER_DEBOUNCE_ROWS: usize = 50_000;

/// How long typing must pause before a typed operand is applied on a large
/// grid.
pub(crate) const FILTER_APPLY_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(150);

/// Grid-wide find state: the query, every matching cell, and which match is
/// currently focused. Populated by [`GridState::set_search_query`].
#[derive(Clone, Debug, Default)]
pub struct SearchState {
    /// The active query. Empty means search is off.
    pub query: String,
    /// `(display_row, col)` of every matching cell, in row-major order, capped
    /// at [`crate::grid::search::MAX_SEARCH_MATCHES`].
    pub matches: Vec<(usize, usize)>,
    /// The same matches as a set for O(1) per-cell lookup during paint. Rebuilt
    /// with `matches` so the paint layer never scans the vector per cell.
    pub match_set: std::sync::Arc<std::collections::HashSet<(usize, usize)>>,
    /// Index into `matches` of the focused match, if any.
    pub active: Option<usize>,
    /// True when the match scan hit the cap and stopped early.
    pub truncated: bool,
}

/// State backing the built-in loading overlay shown while a background task
/// runs. Construct indirectly via [`GridState::spawn_background`] or set
/// directly with [`GridState::set_busy`].
#[derive(Clone, Debug)]
pub struct BusyState {
    /// Text shown in the overlay (e.g. `"Exporting…"`).
    pub label: String,
    /// Optional determinate progress in `0.0..=1.0`. `None` renders an
    /// indeterminate animated bar.
    pub progress: Option<f32>,
}

impl GridState {
    #[must_use]
    pub fn new(data: GridData, config: GridConfig, focus_handle: FocusHandle) -> Self {
        let resolved_formats = Arc::new(config.resolve_all(&data.columns));
        let resolved_conditionals = Arc::new(crate::conditional::ResolvedConditionals::resolve(
            &config.conditional_rules,
            &data.columns,
            &data.rows,
        ));
        let text_styling = Arc::new(crate::text_style::TextStyling::resolve(
            config.cell_text_styler.as_ref(),
            &data.columns,
        ));
        let col_count = data.columns.len();
        let display_indices = Arc::new((0..data.rows.len()).collect::<Vec<_>>());
        let column_meta: Arc<[ColumnContext]> = data
            .columns
            .iter()
            .enumerate()
            .map(|(index, col)| ColumnContext {
                index,
                name: col.name.clone(),
                kind: col.kind,
            })
            .collect();
        Self {
            data,
            config,
            window: None,
            resolved_formats,
            resolved_conditionals,
            text_styling,
            paint_cache: crate::grid::shape_cache::PaintCache::default(),
            paint_generation: 0,
            rows_generation: 0,
            rows_snapshot: None,
            scroll_notify_pending: false,
            last_scroll_notify: None,
            display_indices,
            grouped_rows: None,
            grouped_column: None,
            row_groups: Arc::new(Vec::new()),
            collapsed_group_labels: HashSet::new(),
            selection: Selection::None,
            range_anchor: None,
            range_active: None,
            sort: None,
            filters: vec![ColumnFilter::default(); col_count],
            frozen_columns: 0,
            display_columns: (0..col_count).collect(),
            row_backgrounds: Arc::new(Vec::new()),
            reference_highlights: Arc::new(ReferenceHighlights::default()),
            scroll_handle: ScrollHandle::new(),
            focus_handle,
            bounds: Bounds::default(),
            row_height: 24.0,
            header_height: 32.0,
            row_header_width: DEFAULT_ROW_HEADER_WIDTH,
            font_size: 14.0,
            char_width: crate::grid::paint::default_char_width(14.0),
            theme: GridTheme::default(),
            theme_family: GridThemePair::default(),
            is_dragging: false,
            drag_start: None,
            drag_start_hit: None,
            scroll_at_click: None,
            last_mouse_pos: None,
            status_bar_height: 24.0,
            debug_bar_enabled: false,
            empty_state_hint: true,
            click_pos: None,
            click_hit: None,
            hover_hit: None,
            header_hover: None,
            header_tooltip_timer_active: false,
            resizing_col: None,
            resize_start_x: 0.0,
            resize_start_width: 0.0,
            context_menu: None,
            filter_panel: None,
            pending_action: None,
            pending_custom_context_menu_action: None,
            context_menu_provider: None,
            context_menu_visibility: None,
            context_menu_reported_visible: false,
            row_actions: None,
            scrollbar_drag: None,
            scrollbar_drag_start_offset: 0.0,
            scrollbar_drag_start_pos: 0.0,
            window_viewport: Size::default(),
            edge_scroll_active: false,
            scroll_physics: ScrollPhysics::default(),
            scroll_anim_active: false,
            column_meta,
            self_weak: None,
            busy: None,
            rows_epoch: 0,
            search: SearchState::default(),
            filter_apply_due: None,
            filter_edit_count: 0,
            filter_apply_timer_active: false,
        }
    }

    pub fn set_config(&mut self, config: GridConfig) {
        self.config = config;
        self.rebuild_resolved_formats();
        self.rebuild_resolved_conditionals();
        self.recompute();
    }

    /// Append rows to the grid in place — the streaming-results fast path.
    ///
    /// Rows are validated against the rectangular invariant, then moved into
    /// `data.rows` and the display order. With no active sort, grouping, or
    /// per-column filter this is O(new rows): the fresh indices are pushed
    /// onto `display_indices` directly, an active search scans only the new
    /// rows, and conditional-format statistics fold in only the new values.
    /// When a sort, grouping, or filter is active, [`GridState::recompute`]
    /// re-derives the full display order so the new rows land in the right
    /// place. Existing rows are never copied. Selection, scroll position,
    /// filters, and sort state are untouched.
    ///
    /// # Errors
    ///
    /// Returns [`GridDataError::RaggedRow`] (with the would-be absolute row
    /// index) if any incoming row's length differs from the column count; the
    /// grid is left unmodified in that case.
    pub fn append_rows(&mut self, rows: Vec<Vec<CellValue>>) -> Result<(), GridDataError> {
        let expected = self.data.columns.len();
        let base = self.data.rows.len();
        for (offset, row) in rows.iter().enumerate() {
            if row.len() != expected {
                return Err(GridDataError::RaggedRow {
                    row_index: base + offset,
                    expected,
                    actual: row.len(),
                });
            }
        }
        if rows.is_empty() {
            return Ok(());
        }
        // Fold the new rows into the color-scale / data-bar statistics
        // before they move (appending only widens a min/max).
        if !self.config.conditional_rules.is_empty() {
            Arc::make_mut(&mut self.resolved_conditionals).extend_stats(&rows);
            // Wider statistics recolor existing scale/bar cells.
            self.paint_generation += 1;
        }
        self.data.rows.extend(rows);
        self.rows_changed();
        if self.sort.is_some()
            || self.grouped_column.is_some()
            || self.filters.iter().any(ColumnFilter::is_active)
        {
            self.recompute();
        } else {
            Arc::make_mut(&mut self.display_indices).extend(base..self.data.rows.len());
            // The fast path bypasses rebuild_display_rows; an active search
            // must still see the appended rows — only the new ones need a
            // scan, since every earlier display row is unchanged.
            self.extend_search_matches(base);
        }
        if let Some(window) = &mut self.window {
            window.total_rows += self.data.rows.len() - base;
        }
        Ok(())
    }

    /// Number of rows the grid PRESENTS — the basis for the scrollbar, row
    /// numbers, hit-testing, and selection clamping. Equal to the sort/filter
    /// display order length normally, or the virtual total in windowed mode.
    #[must_use]
    pub fn display_row_count(&self) -> usize {
        self.window
            .map(|w| w.total_rows)
            .unwrap_or_else(|| self.display_rows_len())
    }

    /// Number of presentation rows (section headers included) outside
    /// windowed mode.
    pub(crate) fn display_rows_len(&self) -> usize {
        self.grouped_rows
            .as_ref()
            .map_or(self.display_indices.len(), |rows| rows.len())
    }

    /// The presentation row at `display_row`, outside windowed mode.
    pub(crate) fn display_row(&self, display_row: usize) -> Option<GridDisplayRow> {
        match &self.grouped_rows {
            Some(rows) => rows.get(display_row).copied(),
            None => self
                .display_indices
                .get(display_row)
                .map(|&source_row| GridDisplayRow::Data {
                    source_row,
                    flat_row: display_row,
                }),
        }
    }

    /// Maps a display-row index to an index into `data.rows`. Normal mode
    /// goes through the sort/filter display order; windowed mode subtracts
    /// the window offset. `None` when the display row is out of range or not
    /// currently resident (windowed rows that have not been paged in).
    #[must_use]
    pub fn resident_row_for_display(&self, display_row: usize) -> Option<usize> {
        self.row_lookup().resident(display_row)
    }

    /// The display-row → resident-row mapping as a small `Sync` view, for
    /// scans that run on worker threads.
    pub(crate) fn row_lookup(&self) -> RowLookup<'_> {
        RowLookup {
            window: self.window,
            grouped_rows: self.grouped_rows.as_deref().map(Vec::as_slice),
            display_indices: &self.display_indices,
            resident_rows: self.data.rows.len(),
        }
    }

    /// Column currently used to group the flat grid, or `None` when rows are
    /// displayed without section headers.
    #[must_use]
    pub fn grouped_column(&self) -> Option<usize> {
        self.grouped_column
    }

    /// Group the flat grid by `column`, or clear grouping with `None`.
    /// Invalid column indices and grouping requests in windowed-row mode are
    /// ignored because only a resident slice is available there.
    pub fn set_grouped_column(&mut self, column: Option<usize>) {
        if self.window.is_some() && column.is_some() {
            return;
        }
        if let Some(column) = column {
            if column >= self.data.columns.len() {
                return;
            }
        }
        if self.grouped_column != column {
            self.grouped_column = column;
            self.collapsed_group_labels.clear();
            self.selection = Selection::None;
            self.range_anchor = None;
            self.range_active = None;
        }
        self.rebuild_display_rows();
        self.clamp_scroll_to_bounds();
    }

    /// Current grouped sections in display order.
    #[must_use]
    pub fn row_groups(&self) -> &[RowGroup] {
        &self.row_groups
    }

    /// Expand or collapse a grouped section by its current display index.
    pub fn set_group_collapsed(&mut self, group: usize, collapsed: bool) {
        let Some(label) = self.row_groups.get(group).map(|group| group.label.clone()) else {
            return;
        };
        if collapsed {
            self.collapsed_group_labels.insert(label);
        } else {
            self.collapsed_group_labels.remove(&label);
        }
        self.selection = Selection::None;
        self.range_anchor = None;
        self.range_active = None;
        self.clear_drag();
        self.rebuild_display_rows();
        self.clamp_scroll_to_bounds();
    }

    /// Toggle a grouped section by its current display index.
    pub fn toggle_group(&mut self, group: usize) {
        if let Some(section) = self.row_groups.get(group) {
            self.set_group_collapsed(group, !section.collapsed);
        }
    }

    /// Enter (or update) windowed-row mode: the grid presents `total_rows`
    /// virtual rows while holding only `rows` in memory, positioned so that
    /// `rows[0]` is virtual row `offset`. Replaces the resident rows, the
    /// paint snapshot, and the display order in one step; selection and
    /// scroll position (both in virtual space) are untouched. Clears any
    /// active sort/filter — they are unsupported while windowed.
    ///
    /// # Errors
    ///
    /// Returns [`GridDataError::RaggedRow`] if any incoming row's length
    /// differs from the column count; the grid is left unmodified.
    pub fn set_row_window(
        &mut self,
        total_rows: usize,
        offset: usize,
        rows: Vec<Vec<CellValue>>,
    ) -> Result<(), GridDataError> {
        let expected = self.data.columns.len();
        for (i, row) in rows.iter().enumerate() {
            if row.len() != expected {
                return Err(GridDataError::RaggedRow {
                    row_index: offset + i,
                    expected,
                    actual: row.len(),
                });
            }
        }
        self.sort = None;
        self.grouped_column = None;
        self.row_groups = Arc::new(Vec::new());
        self.collapsed_group_labels.clear();
        for filter in &mut self.filters {
            *filter = ColumnFilter::default();
        }
        self.display_indices = Arc::new((0..rows.len()).collect());
        self.data.rows = rows;
        self.rows_changed();
        self.paint_generation += 1;
        self.rows_epoch += 1;
        self.window = Some(RowWindow { total_rows, offset });
        self.rebuild_display_rows();
        // Windowed paging replaces the resident rows wholesale; the
        // color-scale / data-bar statistics describe the resident window, so
        // recompute them here. Free when no rules are configured.
        if !self.config.conditional_rules.is_empty() {
            self.rebuild_resolved_conditionals();
        }
        Ok(())
    }

    /// The half-open display-row range currently visible in the viewport,
    /// derived from the scroll offset and painted bounds — the same math the
    /// paint pass uses. Hosts drive window paging from this: when the range
    /// nears the resident window's edges, page more rows in via
    /// [`GridState::set_row_window`]. Returns `(0, 0)` before first paint.
    #[must_use]
    pub fn visible_row_range(&self) -> (usize, usize) {
        let total = self.display_row_count();
        let sy: f32 = self.scroll_handle.offset().y.into();
        let vh: f32 = self.bounds.size.height.into();
        let visible_h = vh - self.header_height;
        if visible_h <= 0.0 || self.row_height <= 0.0 {
            return (0, 0);
        }
        let first = ((sy / self.row_height) as usize).min(total);
        let last = (first + (visible_h / self.row_height) as usize + 1).min(total);
        (first, last)
    }

    /// Enable or disable the debug status bar at runtime. When enabled, a bar
    /// is painted at the bottom of the grid showing click position, scroll
    /// offset, and hovered cell coordinates.
    pub fn set_debug_bar_enabled(&mut self, enabled: bool) {
        self.debug_bar_enabled = enabled;
    }

    /// Whether a background task is currently running (the loading overlay is
    /// shown).
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.busy.is_some()
    }

    /// The current busy state, if any.
    #[must_use]
    pub fn busy(&self) -> Option<&BusyState> {
        self.busy.as_ref()
    }

    /// Show the loading overlay with the given label and indeterminate
    /// progress. Call [`GridState::clear_busy`] to hide it. For work that
    /// should run off the UI thread, prefer [`GridState::spawn_background`],
    /// which manages this automatically.
    pub fn set_busy(&mut self, label: impl Into<String>) {
        self.busy = Some(BusyState {
            label: label.into(),
            progress: None,
        });
    }

    /// Update the determinate progress (`0.0..=1.0`) of the current busy
    /// state. No-op if not busy.
    pub fn set_busy_progress(&mut self, progress: f32) {
        if let Some(b) = self.busy.as_mut() {
            b.progress = Some(progress.clamp(0.0, 1.0));
        }
    }

    /// Hide the loading overlay.
    pub fn clear_busy(&mut self) {
        self.busy = None;
    }

    /// Run `work` on a background thread, showing the loading overlay labelled
    /// `label` for the duration, then deliver the result back on the UI thread
    /// via `on_done` (which receives `&mut GridState` and `&mut App`).
    ///
    /// This is the recommended way to do expensive work triggered from a
    /// context-menu action (e.g. building an export from a large selection):
    /// the right-click stays instant, the work does not block the UI, and a
    /// loading indicator is shown until it completes.
    ///
    /// `work` and its result `R` must be `Send + 'static`; `on_done` runs on
    /// the UI thread and need not be `Send`. A cloned [`ContextMenuRequest`]
    /// can be moved into `work` (it is `Send + Sync + 'static`).
    ///
    /// If this state has no entity handle yet (constructed via
    /// [`GridState::new`] directly, e.g. in tests rather than through the
    /// builder), `work` runs synchronously as a fallback.
    pub fn spawn_background<R, W, D>(
        &mut self,
        cx: &mut App,
        label: impl Into<String>,
        work: W,
        on_done: D,
    ) where
        R: Send + 'static,
        W: FnOnce() -> R + Send + 'static,
        D: FnOnce(R, &mut GridState, &mut App) + 'static,
    {
        let Some(weak) = self.self_weak.clone() else {
            // No entity handle: run synchronously so the callback still fires.
            let result = work();
            on_done(result, self, cx);
            return;
        };

        self.busy = Some(BusyState {
            label: label.into(),
            progress: None,
        });

        let background = cx.background_executor().clone();
        cx.spawn(async move |cx| {
            // Paint the overlay before starting the heavy work.
            cx.update(|app| {
                let _ = weak.update(app, |_s, c| c.notify());
            });
            let result = background.spawn(async move { work() }).await;
            cx.update(|app| {
                let _ = weak.update(app, |s, c| {
                    s.busy = None;
                    on_done(result, s, c);
                    c.notify();
                });
            });
        })
        .detach();
    }

    fn rebuild_resolved_formats(&mut self) {
        self.resolved_formats = Arc::new(self.config.resolve_all(&self.data.columns));
        self.paint_generation += 1;
    }

    /// The grid's rows as a shared, immutable snapshot for consumers that
    /// need them off the grid entity (the pivot and chart tabs, background
    /// context-menu work). Built on first request and shared by every
    /// consumer until the rows change, when it is dropped (consumers keep the
    /// copy they hold until they next sync). A grid nobody asks keeps no
    /// second copy of its data.
    pub(crate) fn rows_snapshot(&mut self) -> Arc<Vec<Vec<CellValue>>> {
        Arc::clone(
            self.rows_snapshot
                .get_or_insert_with(|| Arc::new(self.data.rows.clone())),
        )
    }

    /// Whether [`Self::rows_snapshot`] would hand out rows other than
    /// `rows` (i.e. `rows` is out of date).
    pub(crate) fn rows_snapshot_differs(&self, rows: &Arc<Vec<Vec<CellValue>>>) -> bool {
        self.rows_snapshot
            .as_ref()
            .is_none_or(|current| !Arc::ptr_eq(current, rows))
    }

    /// Record that `data.rows` changed.
    fn rows_changed(&mut self) {
        self.rows_generation += 1;
        self.rows_snapshot = None;
    }

    fn rebuild_resolved_conditionals(&mut self) {
        self.resolved_conditionals = Arc::new(crate::conditional::ResolvedConditionals::resolve(
            &self.config.conditional_rules,
            &self.data.columns,
            &self.data.rows,
        ));
        self.paint_generation += 1;
        // Same triggers (config, columns, rows): re-resolve the styled
        // columns. A styler or column change must not reuse cached spans;
        // appended rows keep the cache (entries are checked against the
        // cell's text anyway).
        let styler_changed = self.text_styling.styler() != self.config.cell_text_styler.as_ref();
        let columns_changed = self.text_styling.column_count() != self.data.columns.len();
        if styler_changed || columns_changed {
            self.text_styling = Arc::new(crate::text_style::TextStyling::resolve(
                self.config.cell_text_styler.as_ref(),
                &self.data.columns,
            ));
        }
    }

    pub fn recompute(&mut self) {
        // Windowed-row mode: sort/filter are unsupported, the display order
        // is always the identity over the resident window.
        if self.window.is_some() {
            self.display_indices = Arc::new((0..self.data.rows.len()).collect());
            self.rebuild_display_rows();
            return;
        }
        // Compile each active filter once (regexes, lower-cased operands);
        // inactive columns are skipped entirely.
        let active: Vec<(usize, CompiledFilter<'_>)> = self
            .filters
            .iter()
            .enumerate()
            .filter(|(col, filter)| filter.is_active() && *col < self.data.columns.len())
            .map(|(col, filter)| (col, CompiledFilter::new(filter)))
            .collect();
        let mut indices: Vec<usize> = if active.is_empty() {
            (0..self.data.rows.len()).collect()
        } else {
            let rows = &self.data.rows;
            let formats = &self.resolved_formats;
            let active = &active;
            crate::par::map_ranges(rows.len(), rows.len() * active.len(), |range| {
                let mut scratch = FilterScratch::default();
                range
                    .filter(|&row_idx| {
                        let row = &rows[row_idx];
                        active.iter().all(|(col, filter)| {
                            filter.matches(&row[*col], &formats[*col], &mut scratch)
                        })
                    })
                    .collect::<Vec<usize>>()
            })
            .concat()
        };

        if let Some((sort_col, direction)) = self.sort {
            indices.sort_by(|&a, &b| {
                let cell_a = &self.data.rows[a][sort_col];
                let cell_b = &self.data.rows[b][sort_col];
                let ord = compare_cells(cell_a, cell_b);
                match direction {
                    SortDirection::Ascending => ord,
                    SortDirection::Descending => ord.reverse(),
                }
            });
        }
        self.display_indices = Arc::new(indices);
        if self.grouped_column.is_some() {
            self.selection = Selection::None;
            self.range_anchor = None;
            self.range_active = None;
            self.clear_drag();
        }
        self.rebuild_display_rows();
    }

    fn rebuild_display_rows(&mut self) {
        let Some(group_col) = self.grouped_column.filter(|_| self.window.is_none()) else {
            self.row_groups = Arc::new(Vec::new());
            self.grouped_rows = None;
            // This branch covers the common ungrouped and windowed cases —
            // the refresh must run here too, not only after grouping below.
            self.refresh_search_after_display_change();
            return;
        };

        let mut group_positions = HashMap::<String, usize>::new();
        let mut grouped_rows = Vec::<(String, Vec<(usize, usize)>)>::new();
        for (flat_row, &source_row) in self.display_indices.iter().enumerate() {
            let (label, _) = format_cell(
                &self.data.rows[source_row][group_col],
                &self.resolved_formats[group_col],
            );
            let group = *group_positions.entry(label.clone()).or_insert_with(|| {
                let index = grouped_rows.len();
                grouped_rows.push((label, Vec::new()));
                index
            });
            grouped_rows[group].1.push((source_row, flat_row));
        }

        self.collapsed_group_labels
            .retain(|label| group_positions.contains_key(label));
        let groups: Vec<RowGroup> = grouped_rows
            .iter()
            .map(|(label, rows)| RowGroup {
                label: label.clone(),
                row_count: rows.len(),
                collapsed: self.collapsed_group_labels.contains(label),
            })
            .collect();
        let mut display_rows = Vec::with_capacity(
            groups.len()
                + groups
                    .iter()
                    .filter(|group| !group.collapsed)
                    .map(|group| group.row_count)
                    .sum::<usize>(),
        );
        for (group, (_, rows)) in grouped_rows.into_iter().enumerate() {
            display_rows.push(GridDisplayRow::GroupHeader { group });
            if !groups[group].collapsed {
                display_rows.extend(rows.into_iter().map(|(source_row, flat_row)| {
                    GridDisplayRow::Data {
                        source_row,
                        flat_row,
                    }
                }));
            }
        }
        self.row_groups = Arc::new(groups);
        self.grouped_rows = Some(Arc::new(display_rows));
        self.refresh_search_after_display_change();
    }

    /// Match positions are keyed by display row, so anything that changes the
    /// visible rows (filter, sort, group, window paging, appended rows) must
    /// refresh them while a search is active. Free when search is off.
    fn refresh_search_after_display_change(&mut self) {
        if !self.search.query.is_empty() {
            self.recompute_search_matches();
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::field_reassign_with_default
)]
mod tests {
    use super::*;
    use crate::data::{CellValue, Column, ColumnKind};
    use crate::grid::state::state_inner::{edge_scroll_speed, format_current_status};

    fn input_with(text: &str, cursor: usize) -> TextInput {
        let mut p = TextInput::new(text.to_owned());
        p.cursor_chars = cursor;
        p
    }

    #[test]
    fn text_input_new_cursors_at_char_count_not_bytes() {
        // "hé🙂" is 3 chars but 7 bytes (h=1, é=2, 🙂=4).
        let p = TextInput::new("hé🙂".into());
        assert_eq!(p.cursor_chars, 3);
        assert_eq!(p.value.len(), 7);
    }

    #[test]
    fn text_input_insert_emoji_at_start_does_not_panic() {
        let mut p = input_with("ab", 0);
        p.insert_char('\u{1F600}');
        assert_eq!(p.value, "\u{1F600}ab");
        assert_eq!(p.cursor_chars, 1);
    }

    #[test]
    fn text_input_insert_in_middle_keeps_cursor_at_char_position() {
        let mut p = input_with("helloworld", 5);
        p.insert_char(' ');
        assert_eq!(p.value, "hello world");
        assert_eq!(p.cursor_chars, 6);
    }

    #[test]
    fn text_input_backspace_at_zero_is_noop() {
        let mut p = input_with("abc", 0);
        p.backspace();
        assert_eq!(p.value, "abc");
        assert_eq!(p.cursor_chars, 0);
    }

    #[test]
    fn text_input_backspace_removes_one_char_value() {
        // Cursor sits after "hé" (2 chars); backspace should delete "é" only.
        let mut p = input_with("héx", 2);
        p.backspace();
        assert_eq!(p.value, "hx");
        assert_eq!(p.cursor_chars, 1);
    }

    #[test]
    fn text_input_clamp_cursor_pulls_back_past_end() {
        let mut p = input_with("abc", 99);
        p.clamp_cursor();
        assert_eq!(p.cursor_chars, 3);
    }

    #[test]
    fn text_input_move_left_and_right_respect_bounds() {
        let mut p = input_with("ab", 2);
        p.move_right();
        assert_eq!(p.cursor_chars, 2);
        p.move_left();
        p.move_left();
        p.move_left();
        assert_eq!(p.cursor_chars, 0);
    }

    #[test]
    fn edge_scroll_speed_stops_outside_band() {
        // Outside the 90 px trigger band: no scroll.
        assert_eq!(edge_scroll_speed(120.0), 0.0);
        assert_eq!(edge_scroll_speed(90.01), 0.0);
        // 60 ..= 90 -> 4 px/tick (slowest band).
        assert_eq!(edge_scroll_speed(90.0), 4.0);
        assert_eq!(edge_scroll_speed(60.0), 4.0);
        assert_eq!(edge_scroll_speed(59.99), 8.0);
        // 30 ..= 60 -> 8 px/tick.
        assert_eq!(edge_scroll_speed(30.0), 8.0);
        assert_eq!(edge_scroll_speed(29.99), 16.0);
        // < 30 -> 16 px/tick (really fast).
        assert_eq!(edge_scroll_speed(0.0), 16.0);
        assert_eq!(edge_scroll_speed(29.99), 16.0);
    }

    #[test]
    fn edge_scroll_speed_caps_negative_runaway() {
        // Past the edge: saturate at the really-fast speed (16), not higher.
        assert_eq!(edge_scroll_speed(-100.0), 16.0);
        assert_eq!(edge_scroll_speed(-1000.0), 16.0);
    }

    /// `GridState` requires a real GPUI `FocusHandle`, which needs an `App`.
    /// `TestAppContext::single()` (git gpui's replacement for the old
    /// `Application::headless()`) runs on `TestPlatform` with a deterministic
    /// dispatcher, so it works on the test runner's worker threads — no OS
    /// main thread or custom harness required.
    #[allow(clippy::expect_used, clippy::unwrap_used)]
    #[test]
    fn grid_state_behavior_under_application() {
        gpui::TestAppContext::single().update(|cx| {
            let focus = cx.focus_handle();

            // format_current_status_handles_initial_state
            let mut state = GridState::new(
                GridData::new(
                    vec![Column::new("n", ColumnKind::Integer, 100.0)],
                    vec![vec![CellValue::Integer(1)]],
                )
                .expect("rectangular"),
                crate::config::GridConfig::default(),
                focus.clone(),
            );
            let _ = format_current_status(&state);
            assert_eq!(state.selection, Selection::None);

            // scroll_repaint_delay: unpaced grids repaint every event; paced
            // grids repaint the first event now and defer the rest of the
            // interval.
            assert_eq!(state.scroll_repaint_delay(), None);
            assert_eq!(state.scroll_repaint_delay(), None);
            state.config.scroll_repaint_interval = Some(std::time::Duration::from_secs(3600));
            state.last_scroll_notify = None;
            assert_eq!(
                state.scroll_repaint_delay(),
                None,
                "first paced event paints now"
            );
            let deferred = state
                .scroll_repaint_delay()
                .expect("second event inside the interval is deferred");
            assert!(deferred <= std::time::Duration::from_secs(3600));
            assert!(deferred > std::time::Duration::from_secs(3500));
            state.config.scroll_repaint_interval = None;

            // format_current_status_replaces_with_supplied_pos
            state.last_mouse_pos = Some(Point {
                x: px(120.0),
                y: px(80.0),
            });
            let s = format_current_status(&state);
            assert!(s.contains("(120, 80)"), "missing positional, got: {s}");

            // recompute_filters_then_sorts_then_clears
            let mut state = GridState::new(
                GridData::new(
                    vec![Column::new("name", ColumnKind::Text, 100.0)],
                    vec![
                        vec![CellValue::Text("alpha".into())],
                        vec![CellValue::Text("beeb".into())],
                        vec![CellValue::Text("gamma".into())],
                    ],
                )
                .expect("rectangular"),
                crate::config::GridConfig::default(),
                focus.clone(),
            );
            state.filters[0] = ColumnFilter {
                predicate: FilterPredicate::Text {
                    op: TextOp::Contains,
                    operand: "a".into(),
                },
                values: None,
            };
            state.toggle_sort(0);
            state.recompute();
            assert_eq!(state.display_indices.as_slice(), &[0, 2]);
            state.toggle_sort(0);
            state.recompute();
            assert_eq!(state.display_indices.as_slice(), &[2, 0]);
            state.filters[0] = ColumnFilter::default();
            state.toggle_sort(0);
            state.recompute();
            assert_eq!(state.display_indices.as_slice(), &[0, 1, 2]);

            // toggle_sort_cycles_through_three_states
            let mut state = GridState::new(
                GridData::new(
                    vec![Column::new("v", ColumnKind::Integer, 80.0)],
                    vec![vec![CellValue::Integer(1)]],
                )
                .expect("rectangular"),
                crate::config::GridConfig::default(),
                focus.clone(),
            );
            state.toggle_sort(0);
            assert_eq!(state.sort, Some((0, SortDirection::Ascending)));
            state.toggle_sort(0);
            assert_eq!(state.sort, Some((0, SortDirection::Descending)));
            state.toggle_sort(0);
            assert_eq!(state.sort, None);

            // select_all_picks_full_range_when_data_present
            let mut state = GridState::new(
                GridData::new(
                    vec![
                        Column::new("a", ColumnKind::Integer, 80.0),
                        Column::new("b", ColumnKind::Integer, 80.0),
                    ],
                    vec![vec![CellValue::Integer(1), CellValue::Integer(2)]],
                )
                .expect("rectangular"),
                crate::config::GridConfig::default(),
                focus.clone(),
            );
            state.select_all();
            assert_eq!(state.selection, Selection::CellRange(0, 0, 0, 1));

            // select_all_is_noop_on_empty
            let mut state = GridState::new(
                GridData::new(vec![Column::new("a", ColumnKind::Integer, 80.0)], vec![])
                    .expect("rectangular"),
                crate::config::GridConfig::default(),
                focus.clone(),
            );
            state.select_all();
            assert_eq!(state.selection, Selection::None);

            // set_config_refreshes_resolved_formats
            let mut state = GridState::new(
                GridData::new(
                    vec![Column::new("v", ColumnKind::Decimal, 100.0)],
                    vec![vec![CellValue::Decimal(1.234)]],
                )
                .expect("rectangular"),
                crate::config::GridConfig::default(),
                focus.clone(),
            );
            assert_eq!(state.resolved_formats[0].number.decimals, 2);
            let mut cfg = crate::config::GridConfig::default();
            cfg.column_overrides = vec![crate::config::ColumnOverride {
                number: Some(crate::config::NumberFormat {
                    decimals: 6,
                    ..Default::default()
                }),
                ..Default::default()
            }];
            state.set_config(cfg);
            assert_eq!(state.resolved_formats[0].number.decimals, 6);

            // wants_edge_scroll_tick_mirrors_is_dragging
            let mut state = GridState::new(
                GridData::new(
                    vec![Column::new("a", ColumnKind::Integer, 80.0)],
                    vec![vec![CellValue::Integer(1)]],
                )
                .expect("rectangular"),
                crate::config::GridConfig::default(),
                focus.clone(),
            );
            assert!(!state.wants_edge_scroll_tick());
            state.is_dragging = true;
            assert!(state.wants_edge_scroll_tick());

            cx.quit();
        });
    }

    #[allow(clippy::expect_used, clippy::unwrap_used)]
    #[test]
    fn context_menu_request_construction() {
        use crate::grid::context_menu::ContextMenuTarget;

        gpui::TestAppContext::single().update(|cx| {
            let focus = cx.focus_handle();

            // 3 rows, 2 columns. Sort descending so display_indices != source.
            let mut state = GridState::new(
                GridData::new(
                    vec![
                        Column::new("id", ColumnKind::Integer, 80.0),
                        Column::new("name", ColumnKind::Text, 100.0),
                    ],
                    vec![
                        vec![CellValue::Integer(1), CellValue::Text("alpha".into())],
                        vec![CellValue::Integer(2), CellValue::Text("beta".into())],
                        vec![CellValue::Integer(3), CellValue::Text("gamma".into())],
                    ],
                )
                .expect("rectangular"),
                crate::config::GridConfig::default(),
                focus.clone(),
            );
            // Sort descending on column 0: display order is [2, 1, 0].
            state.sort = Some((0, SortDirection::Descending));
            state.recompute();
            assert_eq!(state.display_indices.as_slice(), &[2, 1, 0]);

            // Cell target at display row 0 -> source row 2.
            let target = ContextMenuTarget::Cell {
                display_row_index: 0,
                source_row_index: 2,
                column_index: 1,
            };
            let sel = Selection::Cell(0, 1);
            let req = state.build_context_menu_request(target, &sel);
            assert_eq!(req.target.column_index(), Some(1));
            let cells = req.selected_cells();
            assert_eq!(cells.len(), 1);
            assert_eq!(cells[0].source_row_index, 2);
            assert_eq!(cells[0].column_name, "name");
            assert_eq!(cells[0].value, CellValue::Text("gamma".into()));
            let rows = req.selected_rows();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].source_row_index, 2);
            assert_eq!(rows[0].value_by_name("id"), Some(&CellValue::Integer(3)));

            // Cell-range selection (display rows 0-1, cols 0-1).
            let target = ContextMenuTarget::Cell {
                display_row_index: 0,
                source_row_index: 2,
                column_index: 0,
            };
            let sel = Selection::CellRange(0, 0, 1, 1);
            let req = state.build_context_menu_request(target, &sel);
            assert_eq!(req.selected_cell_count(), 4); // 2 rows x 2 cols
            let rows = req.selected_rows();
            assert_eq!(rows.len(), 2);
            // Display row 0 -> source 2, display row 1 -> source 1.
            assert_eq!(rows[0].source_row_index, 2);
            assert_eq!(rows[1].source_row_index, 1);

            // Row-range selection (display rows 0-2).
            let target = ContextMenuTarget::RowHeader {
                display_row_index: 1,
                source_row_index: 1,
            };
            let sel = Selection::RowRange(0, 2);
            let req = state.build_context_menu_request(target, &sel);
            let rows = req.selected_rows();
            assert_eq!(rows.len(), 3);
            // Each row should have all column values.
            assert_eq!(rows[0].values.len(), 2);
            assert_eq!(req.selected_cell_count(), 6); // 3 rows x 2 cols

            // Column selection (all display rows, column 0). Column-oriented
            // targets do not populate `selected_rows` (see doc comment); the
            // column's values are exposed via `selected_cells`.
            let target = ContextMenuTarget::ColumnHeader { column_index: 0 };
            let sel = Selection::Column(0);
            let req = state.build_context_menu_request(target, &sel);
            assert!(req.is_column_oriented());
            assert_eq!(req.selected_row_count(), 0);
            assert!(req.selected_rows().is_empty());
            assert_eq!(req.selected_cells().len(), 3); // 3 rows x 1 col

            // Empty data — no panic, empty vectors.
            let mut empty_state = GridState::new(
                GridData::new(vec![Column::new("x", ColumnKind::Integer, 80.0)], vec![])
                    .expect("rectangular"),
                crate::config::GridConfig::default(),
                focus.clone(),
            );
            let target = ContextMenuTarget::Cell {
                display_row_index: 0,
                source_row_index: 0,
                column_index: 0,
            };
            let req = empty_state.build_context_menu_request(target, &Selection::None);
            assert!(req.selected_cells().is_empty());
            assert!(req.selected_rows().is_empty());

            cx.quit();
        });
    }

    #[allow(clippy::expect_used, clippy::unwrap_used)]
    #[test]
    fn effective_selection_for_context_target() {
        gpui::TestAppContext::single().update(|cx| {
            let focus = cx.focus_handle();
            let mut state = GridState::new(
                GridData::new(
                    vec![
                        Column::new("a", ColumnKind::Integer, 80.0),
                        Column::new("b", ColumnKind::Integer, 80.0),
                    ],
                    vec![
                        vec![CellValue::Integer(1), CellValue::Integer(2)],
                        vec![CellValue::Integer(3), CellValue::Integer(4)],
                    ],
                )
                .expect("rectangular"),
                crate::config::GridConfig::default(),
                focus,
            );

            // Outside current selection -> collapses to target cell.
            state.selection = Selection::Cell(0, 0);
            let target = ContextMenuTarget::Cell {
                display_row_index: 1,
                source_row_index: 1,
                column_index: 1,
            };
            let eff = state.effective_selection_for_context_target(&target);
            assert_eq!(eff, Selection::Cell(1, 1));

            // Inside current selection -> keeps selection.
            state.selection = Selection::CellRange(0, 0, 1, 1);
            let target = ContextMenuTarget::Cell {
                display_row_index: 1,
                source_row_index: 1,
                column_index: 1,
            };
            let eff = state.effective_selection_for_context_target(&target);
            assert_eq!(eff, Selection::CellRange(0, 0, 1, 1));

            // Row header outside -> collapses to row.
            state.selection = Selection::Cell(0, 0);
            let target = ContextMenuTarget::RowHeader {
                display_row_index: 1,
                source_row_index: 1,
            };
            let eff = state.effective_selection_for_context_target(&target);
            assert_eq!(eff, Selection::Row(1));

            // Row header inside row range -> keeps range.
            state.selection = Selection::RowRange(0, 1);
            let target = ContextMenuTarget::RowHeader {
                display_row_index: 1,
                source_row_index: 1,
            };
            let eff = state.effective_selection_for_context_target(&target);
            assert_eq!(eff, Selection::RowRange(0, 1));

            // Column header -> does not change selection.
            state.selection = Selection::Cell(1, 1);
            let target = ContextMenuTarget::ColumnHeader { column_index: 0 };
            let eff = state.effective_selection_for_context_target(&target);
            assert_eq!(eff, Selection::Cell(1, 1));

            cx.quit();
        });
    }

    #[allow(clippy::expect_used, clippy::unwrap_used)]
    #[test]
    fn context_menu_target_from_hit_maps_correctly() {
        gpui::TestAppContext::single().update(|cx| {
            let focus = cx.focus_handle();
            let state = GridState::new(
                GridData::new(
                    vec![Column::new("a", ColumnKind::Integer, 80.0)],
                    vec![vec![CellValue::Integer(1)], vec![CellValue::Integer(2)]],
                )
                .expect("rectangular"),
                crate::config::GridConfig::default(),
                focus,
            );

            // Cell hit -> Cell target with source mapping.
            let t = state
                .context_menu_target_from_hit(HitResult::Cell(1, 0))
                .unwrap();
            assert_eq!(
                t,
                ContextMenuTarget::Cell {
                    display_row_index: 1,
                    source_row_index: 1,
                    column_index: 0,
                }
            );

            // Row header -> RowHeader target.
            let t = state
                .context_menu_target_from_hit(HitResult::RowHeader(0))
                .unwrap();
            assert_eq!(
                t,
                ContextMenuTarget::RowHeader {
                    display_row_index: 0,
                    source_row_index: 0,
                }
            );

            // Column header -> ColumnHeader target.
            let t = state
                .context_menu_target_from_hit(HitResult::ColumnHeader(0))
                .unwrap();
            assert_eq!(t, ContextMenuTarget::ColumnHeader { column_index: 0 });

            // Sort button -> SortButton target.
            let t = state
                .context_menu_target_from_hit(HitResult::SortButton(0))
                .unwrap();
            assert_eq!(t, ContextMenuTarget::SortButton { column_index: 0 });

            // Unsupported hits -> None.
            assert!(state
                .context_menu_target_from_hit(HitResult::VerticalScrollbar)
                .is_none());
            assert!(state
                .context_menu_target_from_hit(HitResult::None)
                .is_none());

            cx.quit();
        });
    }

    #[allow(clippy::expect_used, clippy::unwrap_used)]
    #[test]
    fn convert_context_menu_items_maps_variants() {
        use crate::grid::context_menu::ContextMenuItem;

        let items = vec![
            ContextMenuItem::BuiltIn(MenuAction::SortAscending),
            ContextMenuItem::separator(),
            ContextMenuItem::action("copy", "Copy value"),
        ];
        let internal = GridState::convert_context_menu_items(items);
        assert!(matches!(
            internal[0],
            MenuItem::Action(MenuAction::SortAscending)
        ));
        assert!(matches!(internal[1], MenuItem::Separator));
        assert!(
            matches!(&internal[2], MenuItem::Custom { id, label } if id == "copy" && label == "Copy value")
        );
    }

    #[allow(clippy::expect_used, clippy::unwrap_used)]
    #[test]
    fn convert_context_menu_items_nests_and_tidies_submenus() {
        use crate::grid::context_menu::ContextMenuItem;

        let items = vec![
            ContextMenuItem::separator(),
            ContextMenuItem::action("copy", "Copy"),
            ContextMenuItem::submenu(
                "Copy As",
                vec![
                    ContextMenuItem::separator(),
                    ContextMenuItem::action("csv", "CSV"),
                    ContextMenuItem::separator(),
                    ContextMenuItem::separator(),
                    ContextMenuItem::submenu(
                        "More",
                        vec![ContextMenuItem::BuiltIn(MenuAction::CopyColumn)],
                    ),
                    ContextMenuItem::separator(),
                ],
            ),
            ContextMenuItem::separator(),
            ContextMenuItem::submenu("Empty", vec![ContextMenuItem::separator()]),
            ContextMenuItem::separator(),
        ];
        let internal = GridState::convert_context_menu_items(items);
        assert_eq!(internal.len(), 2, "{internal:?}");
        let MenuItem::Submenu { label, items } = &internal[1] else {
            panic!("expected a submenu: {internal:?}");
        };
        assert_eq!(label, "Copy As");
        assert_eq!(items.len(), 3, "{items:?}");
        assert!(matches!(&items[0], MenuItem::Custom { id, .. } if id == "csv"));
        assert!(matches!(items[1], MenuItem::Separator));
        assert!(matches!(
            items[2].submenu_items(),
            Some([MenuItem::Action(MenuAction::CopyColumn)])
        ));
    }

    /// A custom item two submenus deep, chosen with the keyboard, reaches the
    /// provider exactly like a top-level click.
    #[allow(clippy::expect_used, clippy::unwrap_used)]
    #[test]
    fn enter_inside_a_nested_submenu_dispatches_to_the_provider() {
        use crate::grid::context_menu::{
            ContextMenuProvider, ContextMenuProviderHandle, ContextMenuRequest,
        };
        use std::sync::{Arc, Mutex};

        struct TestProvider {
            last_action: Arc<Mutex<Option<String>>>,
        }
        impl ContextMenuProvider for TestProvider {
            fn menu_items(&self, _request: &ContextMenuRequest) -> Vec<ContextMenuItem> {
                Vec::new()
            }
            fn on_action(
                &self,
                action_id: &str,
                _request: &ContextMenuRequest,
                _state: &mut GridState,
                _cx: &mut gpui::App,
            ) {
                *self.last_action.lock().unwrap() = Some(action_id.to_string());
            }
        }

        fn key(name: &'static str) -> Keystroke {
            Keystroke::parse(name).expect("keystroke")
        }

        gpui::TestAppContext::single().update(|cx| {
            let focus = cx.focus_handle();
            let mut state = GridState::new(
                GridData::new(
                    vec![Column::new("a", ColumnKind::Integer, 80.0)],
                    vec![vec![CellValue::Integer(1)]],
                )
                .expect("rectangular"),
                crate::config::GridConfig::default(),
                focus,
            );
            let last = Arc::new(Mutex::new(None));
            state.context_menu_provider = Some(ContextMenuProviderHandle::new(TestProvider {
                last_action: last.clone(),
            }));
            let target = ContextMenuTarget::Cell {
                display_row_index: 0,
                source_row_index: 0,
                column_index: 0,
            };
            let request = state.build_context_menu_request(target, &Selection::Cell(0, 0));
            let items = GridState::convert_context_menu_items(vec![
                ContextMenuItem::action("top", "Top"),
                ContextMenuItem::submenu(
                    "Outer",
                    vec![
                        ContextMenuItem::action("outer-1", "Outer one"),
                        ContextMenuItem::submenu(
                            "Inner",
                            vec![ContextMenuItem::action("deep", "Deep")],
                        ),
                    ],
                ),
            ]);
            state.context_menu = Some(menu_mod::ContextMenu::custom(
                0,
                Point {
                    x: px(0.0),
                    y: px(0.0),
                },
                items,
                request,
            ));

            // Down to "Outer", Right into it, Down to "Inner", Enter opens it
            // (its first row highlighted), Enter again chooses "Deep".
            for k in ["down", "down", "right", "down", "enter"] {
                state.handle_key(&key(k));
            }
            assert_eq!(state.context_menu.as_ref().map(|m| m.open.len()), Some(2));
            state.handle_key(&key("enter"));
            assert!(state.context_menu.is_none());
            let pending = state
                .pending_custom_context_menu_action
                .take()
                .expect("a pending custom action");
            assert_eq!(pending.id, "deep");
            state.execute_custom_context_menu_action(pending, cx);
            assert_eq!(*last.lock().unwrap(), Some("deep".to_string()));

            cx.quit();
        });
    }

    #[allow(clippy::expect_used, clippy::unwrap_used)]
    #[test]
    fn execute_custom_context_menu_action_invokes_provider() {
        use crate::grid::context_menu::{
            ContextMenuProvider, ContextMenuProviderHandle, ContextMenuRequest,
        };
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct TestProvider {
            last_action: Arc<Mutex<Option<String>>>,
        }
        impl ContextMenuProvider for TestProvider {
            fn menu_items(&self, _request: &ContextMenuRequest) -> Vec<ContextMenuItem> {
                vec![ContextMenuItem::action("test", "Test")]
            }
            fn on_action(
                &self,
                action_id: &str,
                _request: &ContextMenuRequest,
                _state: &mut GridState,
                _cx: &mut gpui::App,
            ) {
                *self.last_action.lock().unwrap() = Some(action_id.to_string());
            }
        }

        gpui::TestAppContext::single().update(|cx| {
            let focus = cx.focus_handle();
            let mut state = GridState::new(
                GridData::new(
                    vec![Column::new("a", ColumnKind::Integer, 80.0)],
                    vec![vec![CellValue::Integer(1)]],
                )
                .expect("rectangular"),
                crate::config::GridConfig::default(),
                focus,
            );

            let last = Arc::new(Mutex::new(None));
            state.context_menu_provider = Some(ContextMenuProviderHandle::new(TestProvider {
                last_action: last.clone(),
            }));

            let target = ContextMenuTarget::Cell {
                display_row_index: 0,
                source_row_index: 0,
                column_index: 0,
            };
            let request = state.build_context_menu_request(target, &Selection::Cell(0, 0));
            state.execute_custom_context_menu_action(
                PendingCustomContextMenuAction {
                    id: "test".into(),
                    request,
                },
                cx,
            );
            assert_eq!(*last.lock().unwrap(), Some("test".to_string()));
            assert!(state.context_menu.is_none());

            cx.quit();
        });
    }

    #[test]
    fn filter_panel_to_filter_with_all_checked_has_no_value_set() {
        let panel = FilterPanel {
            col: 0,
            anchor: Point {
                x: px(0.0),
                y: px(0.0),
            },
            kind: ColumnKind::Text,
            search: TextInput::default(),
            op_index: 0,
            op_menu_open: false,
            operand_a: TextInput::default(),
            operand_b: TextInput::default(),
            focus: FilterInput::Search,
            auto_apply: true,
            distinct: vec![
                FilterValueRow {
                    label: "alpha".into(),
                    checked: true,
                },
                FilterValueRow {
                    label: "beta".into(),
                    checked: true,
                },
            ],
        };
        let f = panel.to_filter();
        assert!(f.values.is_none(), "all checked => no value allow-list");
        assert!(
            !f.is_active(),
            "default predicate + all checked => inactive"
        );
    }

    #[test]
    fn filter_panel_to_filter_with_unchecked_value_builds_allow_set() {
        let panel = FilterPanel {
            col: 0,
            anchor: Point {
                x: px(0.0),
                y: px(0.0),
            },
            kind: ColumnKind::Text,
            search: TextInput::default(),
            op_index: 0,
            op_menu_open: false,
            operand_a: TextInput::default(),
            operand_b: TextInput::default(),
            focus: FilterInput::Search,
            auto_apply: true,
            distinct: vec![
                FilterValueRow {
                    label: "alpha".into(),
                    checked: true,
                },
                FilterValueRow {
                    label: "beta".into(),
                    checked: false,
                },
            ],
        };
        let f = panel.to_filter();
        assert!(f.is_active(), "unchecked value => active filter");
        let set = f.values.expect("should have a value set");
        assert!(set.contains("alpha"));
        assert!(!set.contains("beta"));
    }

    #[test]
    fn filter_panel_visible_indices_respects_search() {
        let panel = FilterPanel {
            col: 0,
            anchor: Point {
                x: px(0.0),
                y: px(0.0),
            },
            kind: ColumnKind::Text,
            search: TextInput::new("al".into()),
            op_index: 0,
            op_menu_open: false,
            operand_a: TextInput::default(),
            operand_b: TextInput::default(),
            focus: FilterInput::Search,
            auto_apply: true,
            distinct: vec![
                FilterValueRow {
                    label: "alpha".into(),
                    checked: true,
                },
                FilterValueRow {
                    label: "beta".into(),
                    checked: true,
                },
                FilterValueRow {
                    label: "gamma".into(),
                    checked: true,
                },
            ],
        };
        let vis = panel.visible_indices();
        assert_eq!(vis, vec![0], "search 'al' matches only alpha");
    }

    #[test]
    fn filter_panel_all_checked_ignores_search() {
        let mut panel = FilterPanel {
            col: 0,
            anchor: Point {
                x: px(0.0),
                y: px(0.0),
            },
            kind: ColumnKind::Text,
            search: TextInput::new("al".into()),
            op_index: 0,
            op_menu_open: false,
            operand_a: TextInput::default(),
            operand_b: TextInput::default(),
            focus: FilterInput::Search,
            auto_apply: true,
            distinct: vec![
                FilterValueRow {
                    label: "alpha".into(),
                    checked: true,
                },
                FilterValueRow {
                    label: "beta".into(),
                    checked: false,
                },
                FilterValueRow {
                    label: "gamma".into(),
                    checked: true,
                },
            ],
        };
        // Even though the search "al" hides beta (unchecked), "(Select All)"
        // reflects the GLOBAL checked state, so it must be false.
        assert!(
            !panel.all_checked(),
            "beta is unchecked, so not all values are checked (search is irrelevant)"
        );

        // A search that matches nothing must not flip "(Select All)".
        panel.search = TextInput::new("zzz".into());
        for row in &mut panel.distinct {
            row.checked = true;
        }
        assert!(
            panel.all_checked(),
            "all values checked -> Select All stays checked regardless of empty search"
        );
    }

    #[allow(clippy::expect_used, clippy::unwrap_used)]
    #[test]
    fn filter_panel_open_apply_clear_state_flow() {
        gpui::TestAppContext::single().update(|cx| {
            let focus = cx.focus_handle();
            let mut state = GridState::new(
                GridData::new(
                    vec![Column::new("name", ColumnKind::Text, 100.0)],
                    vec![
                        vec![CellValue::Text("alpha".into())],
                        vec![CellValue::Text("bob".into())],
                        vec![CellValue::Text("gamma".into())],
                    ],
                )
                .expect("rectangular"),
                crate::config::GridConfig::default(),
                focus,
            );

            // Open filter panel for column 0. The anchor argument is a hint
            // the panel ignores: it always anchors to the column's horizontal
            // center at the top of the header (row header 50 + half the
            // 100px-wide column = x 100).
            let anchor = Point {
                x: px(50.0),
                y: px(20.0),
            };
            state.open_filter_panel(0, Some(anchor));
            let panel = state.filter_panel.as_ref().expect("panel should be open");
            assert_eq!(panel.col, 0);
            assert_eq!(
                panel.anchor,
                Point {
                    x: px(100.0),
                    y: px(0.0),
                }
            );
            assert_eq!(panel.distinct.len(), 3);
            assert!(
                panel.distinct.iter().all(|r| r.checked),
                "all checked by default"
            );
            assert!(panel.auto_apply, "auto_apply defaults to true");
            assert_eq!(panel.kind, ColumnKind::Text);

            // Uncheck "bob" (index 1) and apply.
            state.toggle_filter_value(1);
            state.apply_filter_panel();
            assert_eq!(
                state.display_indices.as_slice(),
                &[0, 2],
                "bob should be filtered out"
            );

            // Clear the filter panel.
            state.clear_filter_panel();
            assert_eq!(
                state.display_indices.as_slice(),
                &[0, 1, 2],
                "all rows visible after clear"
            );
            assert!(
                state.filters[0] == ColumnFilter::default(),
                "filter reset to default"
            );

            // Open with a text "contains" predicate.
            state.open_filter_panel(0, Some(anchor));
            let panel = state.filter_panel.as_mut().expect("panel open");
            panel.op_index = 1; // "contains"
            panel.operand_a = TextInput::new("a".into());
            state.apply_filter_panel();
            assert_eq!(
                state.display_indices.as_slice(),
                &[0, 2],
                "contains 'a' matches alpha and gamma but not bob"
            );

            // Clear and verify restored.
            state.clear_filter_panel();
            assert_eq!(state.display_indices.as_slice(), &[0, 1, 2]);

            cx.quit();
        });
    }

    #[test]
    fn editable_row_actions_balance_icon_and_row_number_spacing() {
        assert_eq!(ROW_ACTION_GAP, 6.0);
        assert_eq!(row_action_edit_x() - row_action_view_x(), 20.0);
        assert_eq!(row_actions_gutter_extra(true), 34.0);
    }
}
