//! `PivotState` — runtime state for the pivot view: the computed result,
//! expand/collapse, sorting, source filters, selection, scrolling, and
//! hit-testing.
//!
//! The state holds an `Arc` snapshot of the source rows shared with the flat
//! grid. **The source is never mutated**; every interaction either re-runs
//! the pure engine (config/filter changes) or just re-flattens the visible
//! row/column lists (expand/collapse/sort — no engine recompute).

use crate::config::{KeyBindings, NumberFormat, ResolvedColumnFormat, TextAlignment};
use crate::data::{compare_cells, CellValue, Column, ColumnKind};
use crate::format::format_cell;
use crate::fxhash::FxHashMap;
use crate::grid::selection::{ScrollbarAxis, SortDirection};
use crate::grid::state::{FilterValueRow, SCROLLBAR_SIZE};
use crate::grid::theme::GridTheme;
use crate::pivot::aggregation::AggregationFn;
use crate::pivot::config::{PivotConfig, PivotZone};
use crate::pivot::context_menu::{
    PivotCellContext, PivotContextMenuProviderHandle, PivotContextMenuRequest, PivotMenuItem,
    PivotMenuTarget, PivotPathComponent, PIVOT_ACTION_COPY_CSV, PIVOT_ACTION_COPY_VALUE,
    PIVOT_ACTION_SHOW_SOURCE_ROWS,
};
use crate::pivot::engine::{
    compute_pivot, group_label, sort_canonical, sort_tree, PivotBuilder, PivotNode, PivotResult,
    RawValueMap, NONE_CELL, TOTAL_KEY,
};
use crate::source::{
    progress_percent, scan_with_progress, RowSource, RowSourceDrill, RowSourceError, ScanControl,
};

use crate::grid::scroll_physics::{scroll_now, ScrollPhysics};
use crate::pivot::paint::PivotPaintCache;
use gpui::{px, App, Bounds, FocusHandle, Pixels, Point, ScrollHandle, Size, TouchPhase};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

/// Callback invoked when the user clicks the sidebar's save-configuration
/// button. Receives the live [`PivotConfig`] to persist.
pub type PivotSaveConfigHandler = Rc<dyn Fn(&PivotConfig, &mut App)>;

/// What kind of line a visible pivot row is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisibleRowKind {
    /// An innermost group — a plain data row.
    Leaf,
    /// A group header. `expanded == false` means the group is collapsed and
    /// this row shows the group's subtotals.
    GroupHeader {
        /// Whether the group's children are currently shown.
        expanded: bool,
    },
    /// The grand-total row at the bottom.
    GrandTotal,
}

/// One row of the flattened, display-ready pivot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisibleRow {
    /// Row node id, or [`TOTAL_KEY`] for the grand-total row (and for the
    /// single value row when no row fields are assigned).
    pub key: usize,
    /// Indent level (0 = outermost).
    pub depth: usize,
    /// What this line is.
    pub kind: VisibleRowKind,
    /// Alternating-shade flag for leaf rows; resets at every group header
    /// so striping restarts within each group.
    pub zebra: bool,
}

/// What kind of column a visible pivot column is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisibleColKind {
    /// An innermost column group — a plain value column.
    Leaf,
    /// A collapsed column group shown as a single subtotal column.
    Collapsed,
    /// The "Total" column appended after an expanded group
    /// (when [`PivotConfig::show_column_subtotals`] is on).
    Subtotal,
    /// The grand-total column at the right.
    GrandTotal,
}

/// One column of the flattened, display-ready pivot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisibleCol {
    /// Column node id, or [`TOTAL_KEY`] for the grand-total column (and for
    /// the single value column when no column fields are assigned).
    pub key: usize,
    /// Depth of the node this column represents.
    pub depth: usize,
    /// What this column is.
    pub kind: VisibleColKind,
}

/// What the row axis (and, for `ColLabel`, the column axis) is ordered by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PivotSortKey {
    /// Order row groups by their grouping value.
    RowLabel,
    /// Order row groups by their aggregated value in the given visible
    /// column key ([`TOTAL_KEY`] = the grand-total column, i.e. "by
    /// subtotal").
    RowsByColumn(usize),
    /// Order column groups by their grouping value.
    ColLabel,
}

/// What a pointer position over the pivot grid resolved to. Row/column
/// coordinates are indices into the visible row/column lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PivotHitResult {
    /// Nothing interactive.
    None,
    /// The top-left corner block.
    Corner,
    /// A column header cell (any header level) over visible column `col`.
    ColHeader {
        /// Header level (0 = caption row).
        level: usize,
        /// Visible column index.
        col: usize,
    },
    /// A row label cell.
    RowHeader {
        /// Visible row index.
        row: usize,
    },
    /// The lower edge of a visible row in the row-header area.
    RowBorder {
        /// Visible row index whose lower edge was hit.
        row: usize,
    },
    /// The right edge of a visible value column in the header area.
    ColBorder {
        /// Visible column index whose right edge was hit.
        col: usize,
    },
    /// The right edge of the row-label area (drag to resize its width).
    RowHeaderBorder,
    /// The expand/collapse chevron on a row group header.
    RowChevron {
        /// Visible row index.
        row: usize,
    },
    /// The expand/collapse chevron on a column group header.
    ColChevron {
        /// Visible column index the chevron was painted at (run start).
        col: usize,
        /// Depth of the group the chevron belongs to.
        depth: usize,
    },
    /// A data cell.
    Cell {
        /// Visible row index.
        row: usize,
        /// Visible column index.
        col: usize,
    },
    /// The vertical scrollbar strip.
    VScrollbar,
    /// The horizontal scrollbar strip.
    HScrollbar,
}

/// Working state of the checklist popover opened from a Filters-zone chip.
#[derive(Clone, Debug)]
pub struct PivotFilterPopover {
    /// The source column being filtered.
    pub field: usize,
    /// Distinct formatted values with their checked state.
    pub rows: Vec<FilterValueRow>,
    /// Window-absolute anchor where the popover opens (the click position).
    pub anchor: Point<Pixels>,
}

impl PivotFilterPopover {
    /// `true` when every value is checked (filter is inert).
    #[must_use]
    pub fn all_checked(&self) -> bool {
        !self.rows.is_empty() && self.rows.iter().all(|r| r.checked)
    }
}

/// Working state of the per-field format dialog opened by double-clicking a
/// sidebar zone chip.
#[derive(Clone, Copy, Debug)]
pub struct PivotFormatDialog {
    /// The source column being configured.
    pub field: usize,
    /// The zone whose chip was double-clicked. [`PivotZone::Values`] edits
    /// [`PivotConfig::value_format`] (value cells); every other zone edits
    /// [`PivotConfig::field_formats`] (that field's labels).
    pub zone: PivotZone,
    /// Window-absolute anchor where the dialog opens (the click position).
    pub anchor: Point<Pixels>,
}

/// An open pivot right-click menu: what to show, where, and the context it
/// was opened for.
#[derive(Clone, Debug)]
pub(crate) struct PivotMenu {
    /// Grid-relative anchor (the right-click position).
    pub(crate) anchor: Point<Pixels>,
    /// Items in display order.
    pub(crate) items: Vec<PivotMenuItem>,
    /// Index (into action items only) currently hovered.
    pub(crate) hovered: Option<usize>,
    /// The context snapshot handed to the provider.
    pub(crate) request: PivotContextMenuRequest,
    /// Precomputed drill-through filters for the built-in "Show source
    /// rows" action.
    pub(crate) drill: Vec<(usize, HashSet<String>)>,
    /// `(row key, column key)` the menu was opened for, so "Show source
    /// rows" can build a [`RowSourceDrill`] over a row source.
    pub(crate) keys: (usize, usize),
}

/// Fixed indent per row-group depth level, in pixels.
pub(crate) const ROW_INDENT: f32 = 16.0;
/// Square hit/paint size of an expand/collapse chevron.
pub(crate) const CHEVRON_SIZE: f32 = 14.0;
const RESIZE_HIT_SLOP: f32 = 3.0;
/// Default height of pivot data rows, in logical pixels.
pub const DEFAULT_PIVOT_ROW_HEIGHT: f32 = 24.0;
/// Default width of pivot value columns, in logical pixels.
pub const DEFAULT_PIVOT_COLUMN_WIDTH: f32 = 140.0;
/// Smallest supported pivot data-row height.
pub const MIN_PIVOT_ROW_HEIGHT: f32 = 18.0;
/// Smallest supported pivot value-column width.
pub const MIN_PIVOT_COLUMN_WIDTH: f32 = 40.0;
/// Smallest supported width of the pivot row-label area.
pub const MIN_PIVOT_ROW_HEADER_WIDTH: f32 = 60.0;
/// Default width of the pivot controls sidebar, in logical pixels.
pub const DEFAULT_PIVOT_SIDEBAR_WIDTH: f32 = 260.0;

/// Most distinct values a background pivot collects per Filters-zone field
/// for the checklist; a field with more values lists the first ones seen.
pub(crate) const MAX_SCANNED_FILTER_VALUES: usize = 10_000;

/// In-memory sources with more rows than this pivot on the background
/// executor (with the same progress label and generation guard as a
/// [`RowSource`]) instead of blocking the UI thread; smaller ones compute
/// inline so the result is readable right after [`PivotState::recompute`].
pub const BACKGROUND_PIVOT_MIN_ROWS: usize = 50_000;

/// The pivot's in-memory snapshot as a [`RowSource`], so a large source can
/// be pivoted by the background scan machinery. Shares the grid's `Arc`.
pub(crate) struct SharedRows(pub(crate) Arc<Vec<Vec<CellValue>>>);

impl RowSource for SharedRows {
    fn row_count(&self) -> usize {
        self.0.len()
    }

    fn scan(&self, visit: &mut dyn FnMut(&[CellValue]) -> bool) -> Result<(), RowSourceError> {
        for row in self.0.iter() {
            if !visit(row) {
                break;
            }
        }
        Ok(())
    }
}

/// Distinct `(formatted label, raw value)` pairs per Filters-zone field, in
/// first-seen order.
type FilterValues = HashMap<usize, Vec<(String, CellValue)>>;

/// A background pivot over a [`RowSource`]: queued by
/// [`PivotState::recompute`], started by the widget, and applied by
/// [`PivotState::apply_scan`] if nothing newer replaced it.
pub(crate) struct PivotScanJob {
    pub(crate) generation: u64,
    pub(crate) control: Arc<ScanControl>,
    source: Arc<dyn RowSource>,
    columns: Vec<Column>,
    config: PivotConfig,
    formats: Vec<ResolvedColumnFormat>,
    filters: Vec<(usize, HashSet<String>)>,
    /// Collect the Filters-zone checklist values while scanning. Only a
    /// [`RowSource`] needs this; in-memory rows are listed directly.
    collect_filter_values: bool,
}

/// What a finished background pivot produced: the result plus, when the job
/// collected them, the Filters-zone checklist values.
pub(crate) struct PivotScanOutput {
    generation: u64,
    outcome: Result<(PivotResult, Option<FilterValues>), RowSourceError>,
}

impl PivotScanJob {
    /// [`Self::run`] once the source's rows are ready (see
    /// [`RowSource::ready`]).
    pub(crate) async fn run_when_ready(self) -> Option<PivotScanOutput> {
        if let Some(ready) = self.source.ready() {
            if let Err(error) = ready.await {
                self.control.finish();
                return Some(PivotScanOutput {
                    generation: self.generation,
                    outcome: Err(error),
                });
            }
        }
        self.run()
    }

    /// Read every row once: collect the Filters-zone checklist values, and
    /// pivot the rows that pass the active filters. `None` when cancelled.
    /// Blocking; runs on the background executor.
    pub(crate) fn run(self) -> Option<PivotScanOutput> {
        let _finish = FinishOnDrop(Arc::clone(&self.control));
        let active: Vec<(usize, &HashSet<String>)> =
            self.filters.iter().map(|(f, set)| (*f, set)).collect();
        let mut filter = FilterTest::new(&active, &self.formats);
        let mut builder = PivotBuilder::new(&self.config, &self.formats);
        let collect_fields: &[usize] = if self.collect_filter_values {
            &self.config.filter_fields
        } else {
            &[]
        };
        let mut collector = FilterValueCollector::new(collect_fields, MAX_SCANNED_FILTER_VALUES);
        let complete = scan_with_progress(&*self.source, &self.control, 0, 1, &mut |row| {
            collector.visit(row, &self.formats);
            if filter.passes(row) {
                builder.ingest(row);
            }
        });
        let values = self.collect_filter_values.then(|| collector.finish());
        let outcome = match complete {
            Ok(true) => Ok((builder.finish(&self.columns), values)),
            Ok(false) => return None,
            Err(error) => Err(error),
        };
        Some(PivotScanOutput {
            generation: self.generation,
            outcome,
        })
    }
}

/// Marks a scan done however its job ends (finished, cancelled, panicked),
/// so the progress ticker always stops.
struct FinishOnDrop(Arc<ScanControl>);

impl Drop for FinishOnDrop {
    fn drop(&mut self) {
        self.0.finish();
    }
}

/// Whether rows pass every active Filters-zone filter: a row's formatted
/// value in each filtered field must be in that field's allow-list. Each
/// field's verdict is memoized per distinct raw value, so a scan formats
/// every distinct value once rather than once per row.
struct FilterTest<'a> {
    fields: Vec<(usize, Option<&'a ResolvedColumnFormat>, &'a HashSet<String>)>,
    memo: Vec<RawValueMap<bool>>,
}

impl<'a> FilterTest<'a> {
    fn new(active: &[(usize, &'a HashSet<String>)], formats: &'a [ResolvedColumnFormat]) -> Self {
        Self {
            fields: active
                .iter()
                .map(|&(field, allowed)| (field, formats.get(field), allowed))
                .collect(),
            memo: active.iter().map(|_| RawValueMap::new()).collect(),
        }
    }

    fn passes(&mut self, row: &[CellValue]) -> bool {
        self.fields
            .iter()
            .zip(&mut self.memo)
            .all(|(&(field, fmt, allowed), memo)| {
                let Some(fmt) = fmt else {
                    return false;
                };
                let cell = row.get(field).unwrap_or(&NONE_CELL);
                memo.get_or_insert_with(cell, || allowed.contains(&format_cell(cell, fmt).0))
            })
    }
}

/// Matches rows against grouping-path constraints (`(field, label)` pairs)
/// with the engine's labeling rule: null cells take the blank label,
/// everything else its formatted value. Memoized per distinct raw value.
struct PathTest<'a> {
    constraints: &'a [(usize, String)],
    formats: &'a [ResolvedColumnFormat],
    blank_label: &'a str,
    memo: Vec<RawValueMap<bool>>,
}

impl<'a> PathTest<'a> {
    fn new(
        constraints: &'a [(usize, String)],
        formats: &'a [ResolvedColumnFormat],
        blank_label: &'a str,
    ) -> Self {
        Self {
            constraints,
            formats,
            blank_label,
            memo: constraints.iter().map(|_| RawValueMap::new()).collect(),
        }
    }

    fn matches(&mut self, row: &[CellValue]) -> bool {
        let (formats, blank_label) = (self.formats, self.blank_label);
        self.constraints
            .iter()
            .zip(&mut self.memo)
            .all(|((field, label), memo)| {
                let cell = row.get(*field).unwrap_or(&NONE_CELL);
                memo.get_or_insert_with(cell, || {
                    group_label(cell, formats.get(*field), blank_label) == *label
                })
            })
    }
}

/// Collects the distinct `(formatted label, raw value)` pairs per
/// Filters-zone field in first-seen order, formatting each distinct raw
/// value once. A field stops collecting at `cap` labels.
struct FilterValueCollector<'f> {
    fields: &'f [usize],
    cap: usize,
    seen_raw: Vec<RawValueMap<()>>,
    seen_labels: Vec<HashSet<String>>,
    lists: Vec<Vec<(String, CellValue)>>,
}

impl<'f> FilterValueCollector<'f> {
    fn new(fields: &'f [usize], cap: usize) -> Self {
        Self {
            fields,
            cap,
            seen_raw: fields.iter().map(|_| RawValueMap::new()).collect(),
            seen_labels: fields.iter().map(|_| HashSet::new()).collect(),
            lists: fields.iter().map(|_| Vec::new()).collect(),
        }
    }

    fn visit(&mut self, row: &[CellValue], formats: &[ResolvedColumnFormat]) {
        for (i, &field) in self.fields.iter().enumerate() {
            let list = &mut self.lists[i];
            if list.len() >= self.cap {
                continue;
            }
            let Some(fmt) = formats.get(field) else {
                continue;
            };
            let cell = row.get(field).unwrap_or(&NONE_CELL);
            let labels = &mut self.seen_labels[i];
            self.seen_raw[i].get_or_insert_with(cell, || {
                let label = format_cell(cell, fmt).0;
                if labels.insert(label.clone()) {
                    list.push((label, cell.clone()));
                }
            });
        }
    }

    fn finish(self) -> FilterValues {
        self.fields.iter().copied().zip(self.lists).collect()
    }
}

/// Remove the "Show source rows" action (it cannot work over a row source)
/// and any separator it leaves at the top of the menu.
fn drop_show_source_rows(items: &mut Vec<PivotMenuItem>) {
    items.retain(
        |item| !matches!(item, PivotMenuItem::Action { id, .. } if id == PIVOT_ACTION_SHOW_SOURCE_ROWS),
    );
    while matches!(items.first(), Some(PivotMenuItem::Separator)) {
        items.remove(0);
    }
}

/// The background pivot currently queued or running for a [`RowSource`].
struct PivotScan {
    control: Arc<ScanControl>,
    total: usize,
    /// Taken by the widget when it starts the job.
    job: Option<PivotScanJob>,
}

#[derive(Clone, Copy, Debug)]
enum PivotResizeDrag {
    Row {
        boundary: usize,
        start_y: f32,
        start_height: f32,
    },
    Column {
        boundary: usize,
        start_x: f32,
        start_width: f32,
    },
    RowHeader {
        start_x: f32,
        start_width: f32,
    },
}

/// Complete pivot-view state owned by a GPUI `Entity<PivotState>`.
pub struct PivotState {
    /// Live pivot layout. Mutate it (or use the helper methods) and call
    /// [`PivotState::recompute`]; read it back for persistence — this struct
    /// *is* the "current configuration" API.
    pub config: PivotConfig,
    /// The computed pivot, Arc-wrapped so paint snapshots clone in O(1).
    pub result: Arc<PivotResult>,
    /// Shared, immutable source rows (same Arc as the flat grid's snapshot).
    /// Unused while [`Self::row_source`] is set.
    pub(crate) source_rows: Arc<Vec<Vec<CellValue>>>,
    /// The complete result when the grid holds only a window of it. While
    /// set, every recompute pivots it on the background executor (see
    /// [`Self::set_row_source`]) instead of pivoting `source_rows`.
    row_source: Option<Arc<dyn RowSource>>,
    /// The background pivot queued or running over `row_source`.
    scan: Option<PivotScan>,
    /// Bumped per queued scan; a finished scan applies only if it matches.
    scan_generation: u64,
    /// The last background pivot could not read the rows.
    scan_failed: bool,
    /// Checklist values per Filters-zone field, collected by the last
    /// background pivot (a row source cannot be scanned on the UI thread).
    scanned_filter_values: FilterValues,
    /// The host handles drill-through over the row source (it filters its
    /// own copy of the rows); set by the host grid.
    pub(crate) source_drill_enabled: bool,
    /// The user cannot be taken to the Grid tab (tab switching is off, or
    /// the Rows view is not offered), so drills go to the host's drill
    /// handler as a [`RowSourceDrill`] even over in-memory rows, or do
    /// nothing without one. Set by the host widget.
    pub(crate) drill_to_host: bool,
    /// Paint the "No data matches the current pivot filters." hint.
    /// Mirrors [`crate::GridChrome::empty_state`].
    pub(crate) empty_state_hint: bool,
    /// Paint the "Drag fields into Rows, Columns, and Values" prompt. Off
    /// with [`crate::GridChrome::empty_state`] and whenever the sidebar it
    /// points at is [`crate::SidebarMode::Hidden`].
    pub(crate) setup_hint: bool,
    /// A drill over the row source, drained by `SqllyDataTable::render` and
    /// handed to the host.
    pending_source_drill: Option<RowSourceDrill>,
    /// Source column metadata.
    pub(crate) source_columns: Vec<Column>,
    /// Resolved per-source-column formats; drive group labels and filters.
    pub(crate) resolved_formats: Vec<ResolvedColumnFormat>,
    /// [`Self::resolved_formats`] with [`PivotConfig::field_formats`]
    /// overrides applied. Rebuilt on every recompute; everything that
    /// formats group labels or filter values reads these.
    pub(crate) label_formats: Vec<ResolvedColumnFormat>,
    /// Format used for value cells (kind-adjusted for the aggregation).
    pub(crate) value_fmt: ResolvedColumnFormat,

    /// Flattened display rows, rebuilt on recompute/collapse/sort.
    /// Arc-wrapped so paint snapshots clone in O(1).
    pub(crate) visible_rows: Arc<Vec<VisibleRow>>,
    /// Flattened display columns.
    pub(crate) visible_cols: Arc<Vec<VisibleCol>>,
    /// Per column-header depth, the merged group run each visible column
    /// sits in (see [`ColRun`]). Rebuilt with [`Self::visible_cols`] so the
    /// header painter and hit-testing never scan runs per frame.
    pub(crate) col_runs: Arc<Vec<Vec<ColRun>>>,
    /// Bumped whenever [`Self::result`]'s values or labels change; keys the
    /// paint cache.
    pub(crate) result_generation: u64,
    /// Whether the row tree is currently in canonical order (as the engine
    /// produced it), so [`Self::resort`] can skip redundant re-sorts.
    rows_canonical: bool,
    /// Same for the column tree.
    cols_canonical: bool,
    /// Formatted, shaped value-cell text retained across frames.
    pub(crate) paint_cache: Rc<RefCell<PivotPaintCache>>,
    /// Collapsed row groups, keyed by label path so collapse state survives
    /// recomputes (node ids do not).
    pub(crate) collapsed_row_paths: HashSet<Vec<String>>,
    /// Collapsed column groups, keyed by label path.
    pub(crate) collapsed_col_paths: HashSet<Vec<String>>,
    /// Active ordering. `None` = canonical (ascending by grouping value).
    pub sort: Option<(PivotSortKey, SortDirection)>,
    /// Per filter-field allow-list of formatted labels. Absent entry = all
    /// values pass.
    pub(crate) filter_values: HashMap<usize, HashSet<String>>,
    /// Open Filters-zone checklist popover, if any.
    pub(crate) filter_popover: Option<PivotFilterPopover>,
    /// Open per-field format dialog (sidebar chip double-click), if any.
    pub(crate) format_dialog: Option<PivotFormatDialog>,
    /// Whether the sidebar's aggregation picker is expanded.
    pub agg_menu_open: bool,
    /// Registered save-configuration action. The sidebar's save button only
    /// renders while this is `Some`.
    pub(crate) save_config_handler: Option<PivotSaveConfigHandler>,
    /// Current width of the pivot controls sidebar, kept in sync by the host
    /// widget. The sidebar uses it to decide when chip labels are truncated.
    pub(crate) sidebar_width: f32,
    /// Registered right-click provider; `None` shows the built-in menu.
    pub(crate) context_menu_provider: Option<PivotContextMenuProviderHandle>,
    /// Open right-click menu, if any.
    pub(crate) menu: Option<PivotMenu>,
    /// Drill-through request produced by a double-click or the built-in
    /// "Show source rows" action: per-source-column allowed formatted
    /// values. Drained by `SqllyDataTable::render`, which applies them as
    /// grid filters and switches to the Grid tab.
    pub(crate) pending_drill_down: Option<Vec<(usize, HashSet<String>)>>,

    /// Selected rectangle in visible coordinates `(r1, c1, r2, c2)`,
    /// normalized.
    pub selection: Option<(usize, usize, usize, usize)>,
    pub(crate) select_anchor: Option<(usize, usize)>,
    pub(crate) is_selecting: bool,
    /// Last hit under the pointer (drives hover affordances).
    pub hover_hit: Option<PivotHitResult>,
    pub(crate) scrollbar_drag: Option<ScrollbarAxis>,
    resize_drag: Option<PivotResizeDrag>,
    /// macOS-style scroll feel — rubber-band overscroll with bounce-back and
    /// smooth wheel glide — shared with the flat grid (see
    /// [`crate::grid::scroll_physics`]). Inert when [`Self::animations`] is
    /// off.
    pub(crate) scroll_physics: ScrollPhysics,
    /// `true` while a single scroll-physics timer task is running; guards the
    /// widget against spawning stacked loops (same pattern as the grid's
    /// `edge_scroll_active`).
    pub(crate) scroll_anim_active: bool,

    /// Theme shared with the host grid.
    pub theme: GridTheme,
    /// Mirrors [`crate::GridConfig::animations`]: whether the pivot's transient
    /// surfaces (menu, filter popover, format dialog, drag ghost, accordion
    /// bodies) fade in on appear. Set from the host grid's config at build time.
    pub animations: bool,
    pub(crate) key_bindings: KeyBindings,
    /// Scroll offset of the data region.
    pub scroll_handle: ScrollHandle,
    /// Focus handle for keyboard input.
    pub focus_handle: FocusHandle,
    /// Painted bounds, updated each layout pass.
    pub bounds: Bounds<Pixels>,
    pub(crate) window_viewport: Size<Pixels>,
    /// Height of one data row.
    pub row_height: f32,
    /// Height of one column-header level.
    pub header_row_height: f32,
    /// Width of the row-label column.
    pub row_header_width: f32,
    /// Uniform width of every value column.
    pub value_col_width: f32,
    /// Font size for all pivot text.
    pub font_size: f32,
    /// Approximate monospace character width used for text measurement.
    pub char_width: f32,
}

impl Drop for PivotState {
    /// A pivot that goes away stops its background read of the source.
    fn drop(&mut self) {
        self.cancel_scan();
    }
}

impl PivotState {
    /// Build a pivot state over a shared source snapshot and compute the
    /// initial result.
    #[must_use]
    pub fn new(
        source_columns: Vec<Column>,
        source_rows: Arc<Vec<Vec<CellValue>>>,
        resolved_formats: Vec<ResolvedColumnFormat>,
        config: PivotConfig,
        key_bindings: KeyBindings,
        focus_handle: FocusHandle,
    ) -> Self {
        let mut state = Self {
            config,
            result: Arc::new(PivotResult::default()),
            source_rows,
            row_source: None,
            scan: None,
            scan_generation: 0,
            scan_failed: false,
            scanned_filter_values: HashMap::new(),
            source_drill_enabled: false,
            drill_to_host: false,
            empty_state_hint: true,
            setup_hint: true,
            pending_source_drill: None,
            source_columns,
            resolved_formats,
            label_formats: Vec::new(),
            value_fmt: default_value_format(),
            visible_rows: Arc::new(Vec::new()),
            visible_cols: Arc::new(Vec::new()),
            col_runs: Arc::new(Vec::new()),
            result_generation: 0,
            rows_canonical: true,
            cols_canonical: true,
            paint_cache: Rc::new(RefCell::new(PivotPaintCache::default())),
            collapsed_row_paths: HashSet::new(),
            collapsed_col_paths: HashSet::new(),
            sort: None,
            filter_values: HashMap::new(),
            filter_popover: None,
            format_dialog: None,
            agg_menu_open: false,
            save_config_handler: None,
            sidebar_width: DEFAULT_PIVOT_SIDEBAR_WIDTH,
            context_menu_provider: None,
            menu: None,
            pending_drill_down: None,
            selection: None,
            select_anchor: None,
            is_selecting: false,
            hover_hit: None,
            scrollbar_drag: None,
            scroll_physics: ScrollPhysics::default(),
            scroll_anim_active: false,
            theme: GridTheme::default(),
            animations: true,
            key_bindings,
            scroll_handle: ScrollHandle::new(),
            focus_handle,
            bounds: Bounds::default(),
            window_viewport: Size::default(),
            row_height: DEFAULT_PIVOT_ROW_HEIGHT,
            header_row_height: 26.0,
            row_header_width: 220.0,
            value_col_width: DEFAULT_PIVOT_COLUMN_WIDTH,
            // Match the flat grid's cell font (grid/state.rs) so cell text
            // doesn't change size when the user toggles Grid ↔ Pivot.
            font_size: 14.0,
            char_width: crate::grid::paint::default_char_width(14.0),
            resize_drag: None,
        };
        state.recompute();
        state
    }

    /// Replace the source snapshot (e.g. after the flat grid appended rows)
    /// and recompute. O(1) extra memory when `rows` shares the grid's Arc.
    pub fn set_source(&mut self, columns: Vec<Column>, rows: Arc<Vec<Vec<CellValue>>>) {
        self.source_columns = columns;
        self.source_rows = rows;
        self.recompute();
    }

    /// [`Self::set_source`] with [`Self::recompute_in_background`]: used
    /// while the pivot is on screen, where a large source must not stall
    /// the UI.
    pub(crate) fn set_source_in_background(
        &mut self,
        columns: Vec<Column>,
        rows: Arc<Vec<Vec<CellValue>>>,
    ) {
        self.source_columns = columns;
        self.source_rows = rows;
        self.recompute_in_background();
    }

    /// How many in-memory source rows the pivot holds. Zero for a pivot
    /// that hasn't been shown or synced yet, and for one reading a
    /// [`RowSource`].
    #[must_use]
    pub fn source_row_count(&self) -> usize {
        self.source_rows.len()
    }

    /// `true` when `rows` is a different snapshot than the current source.
    #[must_use]
    pub fn source_differs(&self, rows: &Arc<Vec<Vec<CellValue>>>) -> bool {
        !Arc::ptr_eq(&self.source_rows, rows)
    }

    /// Pivot `source` — the complete result — instead of the in-memory
    /// rows, or go back to the in-memory rows with `None`. Every recompute
    /// then reads `source` once on the background executor while the
    /// previous result stays on screen with a progress label. Drill-through
    /// is unavailable meanwhile: the grid only holds a window of the rows.
    pub fn set_row_source(&mut self, columns: Vec<Column>, source: Option<Arc<dyn RowSource>>) {
        self.source_columns = columns;
        self.row_source = source;
        self.scanned_filter_values.clear();
        self.recompute();
    }

    /// Whether this pivot reads a [`RowSource`] rather than in-memory rows.
    #[must_use]
    pub fn has_row_source(&self) -> bool {
        self.row_source.is_some()
    }

    /// Whether `source` is the row source already installed.
    #[must_use]
    pub fn row_source_is(&self, source: &Arc<dyn RowSource>) -> bool {
        self.row_source
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, source))
    }

    /// Whether a background pivot is queued or running.
    #[must_use]
    pub fn is_scanning(&self) -> bool {
        self.scan.is_some()
    }

    /// The label shown over the pivot while a background pivot runs, or
    /// after one failed; `None` otherwise.
    #[must_use]
    pub fn scan_status(&self) -> Option<String> {
        if let Some(scan) = &self.scan {
            let percent = progress_percent(scan.control.scanned(), scan.total);
            return Some(crate::localization::format(
                "datatable.pivot.scan.progress",
                &[
                    ("percent", &percent.to_string()),
                    ("total", &scan.total.to_string()),
                ],
            ));
        }
        self.scan_failed
            .then(|| crate::localization::text("datatable.pivot.scan.failed"))
    }

    /// Take the queued background pivot for the widget to run.
    pub(crate) fn take_pending_scan(&mut self) -> Option<PivotScanJob> {
        self.scan.as_mut().and_then(|scan| scan.job.take())
    }

    /// Install a finished background pivot, unless a newer one replaced it.
    pub(crate) fn apply_scan(&mut self, output: PivotScanOutput) {
        if output.generation != self.scan_generation {
            return;
        }
        self.scan = None;
        match output.outcome {
            Ok((result, values)) => {
                self.scan_failed = false;
                self.replace_result(result);
                if let Some(values) = values {
                    self.scanned_filter_values = values;
                }
                if let Some(p) = &mut self.filter_popover {
                    if p.rows.is_empty() {
                        let (field, anchor) = (p.field, p.anchor);
                        self.open_filter_popover(field, anchor);
                    }
                }
            }
            Err(_) => {
                self.scan_failed = true;
                self.replace_result(PivotResult::default());
            }
        }
        self.resort();
    }

    /// Queue a background pivot over `source` for the current layout,
    /// cancelling any earlier one. The current result stays until it lands.
    /// `collect_filter_values` also gathers the Filters-zone checklists
    /// (needed only for a [`RowSource`]).
    fn queue_scan(&mut self, source: Arc<dyn RowSource>, collect_filter_values: bool) {
        self.cancel_scan();
        self.scan_generation += 1;
        let control = ScanControl::new();
        let filters = self
            .config
            .filter_fields
            .iter()
            .filter_map(|&f| self.filter_values.get(&f).map(|set| (f, set.clone())))
            .collect();
        let total = source.row_count();
        let job = PivotScanJob {
            generation: self.scan_generation,
            control: Arc::clone(&control),
            source,
            columns: self.source_columns.clone(),
            config: self.config.clone(),
            formats: self.label_formats.clone(),
            filters,
            collect_filter_values,
        };
        self.scan = Some(PivotScan {
            control,
            total,
            job: Some(job),
        });
    }

    /// Stop the queued or running background pivot, if any.
    fn cancel_scan(&mut self) {
        if let Some(scan) = self.scan.take() {
            scan.control.cancel();
        }
    }

    /// Install a freshly computed result. Column node ids are positions in
    /// one result's tree, so a "sort rows by this column" key is carried over
    /// by the column's grouping path; when that column no longer exists the
    /// sort falls back to canonical order instead of reading a stranger.
    fn replace_result(&mut self, result: PivotResult) {
        if let Some((PivotSortKey::RowsByColumn(key), dir)) = self.sort {
            if key != TOTAL_KEY {
                let remapped = (key < self.result.col_nodes.len())
                    .then(|| node_path(&self.result.col_nodes, key))
                    .and_then(|path| {
                        find_node_by_path(&result.col_nodes, &result.col_roots, &path)
                    });
                self.sort = remapped.map(|k| (PivotSortKey::RowsByColumn(k), dir));
            }
        }
        self.result = Arc::new(result);
        self.result_generation += 1;
        // The engine emits both trees in canonical order.
        self.rows_canonical = true;
        self.cols_canonical = true;
    }

    /// Source column metadata (for building field lists).
    #[must_use]
    pub fn source_columns(&self) -> &[Column] {
        &self.source_columns
    }

    /// Re-run the pivot engine against the current config/filters, then
    /// rebuild the flattened display lists. Never mutates the source rows.
    ///
    /// In-memory rows are pivoted inline, so [`Self::result`] is current on
    /// return (a [`RowSource`] is always read in the background). The
    /// pivot's own controls use [`Self::recompute_in_background`] instead.
    pub fn recompute(&mut self) {
        self.recompute_with(true);
    }

    /// [`Self::recompute`] for interactive changes: in-memory sources larger
    /// than [`BACKGROUND_PIVOT_MIN_ROWS`] rows are queued for the background
    /// executor like [`Self::set_row_source`] scans, so the UI never stalls;
    /// the previous result stays on screen with a progress label
    /// ([`Self::is_scanning`], [`Self::scan_status`]) until the new one
    /// lands. The scan starts when the pivot view next renders.
    pub fn recompute_in_background(&mut self) {
        self.recompute_with(false);
    }

    fn recompute_with(&mut self, blocking: bool) {
        self.config.clamp_to_columns(self.source_columns.len());
        let filter_fields = self.config.filter_fields.clone();
        self.filter_values
            .retain(|field, _| filter_fields.contains(field));
        self.label_formats = self.build_label_formats();

        self.scan_failed = false;
        if !self.config.is_ready() {
            self.cancel_scan();
            self.replace_result(PivotResult::default());
        } else if let Some(source) = self.row_source.clone() {
            self.queue_scan(source, true);
        } else if !blocking && self.source_rows.len() > BACKGROUND_PIVOT_MIN_ROWS {
            let rows: Arc<dyn RowSource> = Arc::new(SharedRows(Arc::clone(&self.source_rows)));
            self.queue_scan(rows, false);
        } else {
            self.cancel_scan();
            let included = self.filtered_source_rows();
            let result = compute_pivot(
                &self.source_columns,
                &self.source_rows,
                &included,
                &self.config,
                &self.label_formats,
            );
            self.replace_result(result);
        }
        self.value_fmt = self.build_value_format();
        self.resort();
    }

    /// [`Self::resolved_formats`] with [`PivotConfig::field_formats`]
    /// applied: the override replaces the number format and its alignment
    /// carries over to every kind's alignment.
    fn build_label_formats(&self) -> Vec<ResolvedColumnFormat> {
        self.resolved_formats
            .iter()
            .enumerate()
            .map(|(i, base)| {
                let mut fmt = base.clone();
                if let Some(over) = self.config.field_formats.get(&i) {
                    fmt.number = *over;
                    fmt.string.alignment = over.alignment;
                    fmt.date.alignment = over.alignment;
                    fmt.boolean.alignment = over.alignment;
                }
                fmt
            })
            .collect()
    }

    /// The effective display format for one field's group labels and filter
    /// values (resolved column format plus any
    /// [`PivotConfig::field_formats`] override).
    #[must_use]
    pub fn label_format(&self, field: usize) -> Option<&ResolvedColumnFormat> {
        self.label_formats.get(field)
    }

    /// Source row indices that pass every active Filters-zone filter.
    fn filtered_source_rows(&self) -> Vec<usize> {
        let active: Vec<(usize, &HashSet<String>)> = self
            .config
            .filter_fields
            .iter()
            .filter_map(|&f| self.filter_values.get(&f).map(|set| (f, set)))
            .collect();
        if active.is_empty() {
            return (0..self.source_rows.len()).collect();
        }
        let mut filter = FilterTest::new(&active, &self.label_formats);
        (0..self.source_rows.len())
            .filter(|&r| filter.passes(&self.source_rows[r]))
            .collect()
    }

    /// Resolved display format for value cells: the value column's format
    /// with its kind adjusted to what the aggregation actually produces
    /// (`Count` → Integer, `Avg` → Decimal), plus the optional
    /// [`PivotConfig::value_format`] number override. Value cells are always
    /// right-aligned and paint negative numbers red regardless of the source
    /// column's format (an explicit `value_format` override may still choose
    /// otherwise).
    fn build_value_format(&self) -> ResolvedColumnFormat {
        let mut fmt = self
            .config
            .value_field
            .and_then(|f| self.resolved_formats.get(f).cloned())
            .unwrap_or_else(default_value_format);
        match self.config.aggregation {
            AggregationFn::Count => {
                fmt.kind = ColumnKind::Integer;
                fmt.number = NumberFormat {
                    decimals: 0,
                    ..fmt.number
                };
            }
            AggregationFn::Avg => fmt.kind = ColumnKind::Decimal,
            AggregationFn::Sum | AggregationFn::Min | AggregationFn::Max | AggregationFn::First => {
            }
        }
        fmt.number.alignment = TextAlignment::Right;
        fmt.string.alignment = TextAlignment::Right;
        fmt.date.alignment = TextAlignment::Right;
        fmt.boolean.alignment = TextAlignment::Right;
        fmt.number.show_negative_red = true;
        if let Some(over) = self.config.value_format {
            fmt.number = over;
            fmt.string.alignment = over.alignment;
            fmt.date.alignment = over.alignment;
            fmt.boolean.alignment = over.alignment;
        }
        fmt
    }

    /// The format used for value cells (public for export code).
    #[must_use]
    pub fn value_format(&self) -> &ResolvedColumnFormat {
        &self.value_fmt
    }

    // ------------------------------------------------------------------
    // Presentation options (no engine work)
    // ------------------------------------------------------------------

    /// Set [`PivotConfig::flat_rows`]. Presentation only: re-flattens the
    /// current result instead of re-running the engine.
    pub fn set_flat_rows(&mut self, flat: bool) {
        self.config.flat_rows = flat;
        self.rebuild_visible();
    }

    /// Set [`PivotConfig::show_row_subtotals`]. Paint-only; the result and
    /// layout are untouched.
    pub fn set_show_row_subtotals(&mut self, show: bool) {
        self.config.show_row_subtotals = show;
    }

    /// Set [`PivotConfig::show_column_subtotals`]. Re-flattens the columns
    /// without re-running the engine (every subtotal is already computed).
    pub fn set_show_column_subtotals(&mut self, show: bool) {
        self.config.show_column_subtotals = show;
        self.rebuild_visible();
    }

    /// Set [`PivotConfig::show_row_grand_total`]. Re-flattens only.
    pub fn set_show_row_grand_total(&mut self, show: bool) {
        self.config.show_row_grand_total = show;
        self.rebuild_visible();
    }

    /// Set [`PivotConfig::show_column_grand_total`]. Re-flattens only.
    pub fn set_show_column_grand_total(&mut self, show: bool) {
        self.config.show_column_grand_total = show;
        self.rebuild_visible();
    }

    // ------------------------------------------------------------------
    // Flattening / expand-collapse
    // ------------------------------------------------------------------

    /// Rebuild [`Self::visible_rows`] / [`Self::visible_cols`] from the
    /// result and the collapse sets. Cheap: no engine work.
    pub(crate) fn rebuild_visible(&mut self) {
        self.visible_rows = Arc::new(flatten_rows(
            &self.result,
            &self.collapsed_row_paths,
            &self.config,
        ));
        let visible_cols = flatten_cols(&self.result, &self.collapsed_col_paths, &self.config);
        self.col_runs = Arc::new(col_runs(&self.result, &visible_cols));
        self.visible_cols = Arc::new(visible_cols);
        self.clamp_selection();
        self.clamp_scroll_to_bounds();
    }

    /// The flattened display rows.
    #[must_use]
    pub fn visible_rows(&self) -> &[VisibleRow] {
        &self.visible_rows
    }

    /// The flattened display columns.
    #[must_use]
    pub fn visible_cols(&self) -> &[VisibleCol] {
        &self.visible_cols
    }

    /// Toggle a row group open/closed. `node` is a row node id. Instant —
    /// only re-flattens, no engine recompute.
    pub fn toggle_row_group(&mut self, node: usize) {
        if node >= self.result.row_nodes.len() {
            return;
        }
        let path = node_path(&self.result.row_nodes, node);
        if !self.collapsed_row_paths.remove(&path) {
            self.collapsed_row_paths.insert(path);
        }
        self.rebuild_visible();
    }

    /// Toggle a column group open/closed. `node` is a column node id.
    pub fn toggle_col_group(&mut self, node: usize) {
        if node >= self.result.col_nodes.len() {
            return;
        }
        let path = node_path(&self.result.col_nodes, node);
        if !self.collapsed_col_paths.remove(&path) {
            self.collapsed_col_paths.insert(path);
        }
        self.rebuild_visible();
    }

    /// Collapse every row group at every level.
    pub fn collapse_all_rows(&mut self) {
        self.collapsed_row_paths = all_group_paths(&self.result.row_nodes);
        self.rebuild_visible();
    }

    /// Expand every row group.
    pub fn expand_all_rows(&mut self) {
        self.collapsed_row_paths.clear();
        self.rebuild_visible();
    }

    /// Collapse every column group at every level.
    pub fn collapse_all_cols(&mut self) {
        self.collapsed_col_paths = all_group_paths(&self.result.col_nodes);
        self.rebuild_visible();
    }

    /// Expand every column group.
    pub fn expand_all_cols(&mut self) {
        self.collapsed_col_paths.clear();
        self.rebuild_visible();
    }

    // ------------------------------------------------------------------
    // Sorting
    // ------------------------------------------------------------------

    /// Cycle row ordering by a visible column key (asc → desc → canonical).
    /// Pass [`TOTAL_KEY`] to sort by the row subtotals.
    pub fn cycle_sort_by_column(&mut self, col_key: usize) {
        self.sort = match self.sort {
            Some((PivotSortKey::RowsByColumn(k), SortDirection::Ascending)) if k == col_key => {
                Some((
                    PivotSortKey::RowsByColumn(col_key),
                    SortDirection::Descending,
                ))
            }
            Some((PivotSortKey::RowsByColumn(k), SortDirection::Descending)) if k == col_key => {
                None
            }
            _ => Some((
                PivotSortKey::RowsByColumn(col_key),
                SortDirection::Ascending,
            )),
        };
        self.resort();
    }

    /// Cycle row ordering by the row labels. The canonical order is itself
    /// ascending, so this cycles asc → desc → canonical.
    pub fn cycle_label_sort(&mut self) {
        self.sort = match self.sort {
            Some((PivotSortKey::RowLabel, SortDirection::Ascending)) => {
                Some((PivotSortKey::RowLabel, SortDirection::Descending))
            }
            Some((PivotSortKey::RowLabel, SortDirection::Descending)) => None,
            _ => Some((PivotSortKey::RowLabel, SortDirection::Ascending)),
        };
        self.resort();
    }

    /// Cycle column ordering by the column labels.
    pub fn cycle_col_label_sort(&mut self) {
        self.sort = match self.sort {
            Some((PivotSortKey::ColLabel, SortDirection::Ascending)) => {
                Some((PivotSortKey::ColLabel, SortDirection::Descending))
            }
            Some((PivotSortKey::ColLabel, SortDirection::Descending)) => None,
            _ => Some((PivotSortKey::ColLabel, SortDirection::Ascending)),
        };
        self.resort();
    }

    /// Re-apply the active sort to the result trees, then re-flatten.
    /// Collapse only hides children — sorting is computed over all groups,
    /// so re-expanding shows children in sorted order.
    ///
    /// Every sort applies over the canonical (ascending grouping value)
    /// order so ties resolve deterministically; an axis already in that
    /// order is not re-sorted, and the result is only copied-on-write when
    /// a tree actually has to change.
    pub(crate) fn resort(&mut self) {
        let (row_sort, col_sort) = match self.sort {
            None => (None, None),
            Some((PivotSortKey::ColLabel, dir)) => (None, Some(dir)),
            Some((key, dir)) => (Some((key, dir)), None),
        };
        // Ascending label order *is* the canonical order.
        let row_sort =
            row_sort.filter(|&s| s != (PivotSortKey::RowLabel, SortDirection::Ascending));
        let col_sort = col_sort.filter(|&dir| dir != SortDirection::Ascending);

        if !self.rows_canonical || row_sort.is_some() {
            let result = Arc::make_mut(&mut self.result);
            if !self.rows_canonical {
                sort_canonical(&mut result.row_nodes, &mut result.row_roots);
                self.rows_canonical = true;
            }
            match row_sort {
                Some((PivotSortKey::RowLabel, _)) => {
                    sort_tree(&mut result.row_nodes, &mut result.row_roots, |n, a, b| {
                        compare_cells(&n[a].sort_key, &n[b].sort_key).reverse()
                    });
                    self.rows_canonical = false;
                }
                Some((PivotSortKey::RowsByColumn(col_key), dir)) => {
                    let PivotResult {
                        row_nodes,
                        row_roots,
                        values,
                        ..
                    } = result;
                    let keys: Vec<&CellValue> = (0..row_nodes.len())
                        .map(|id| values.get(&(id, col_key)).unwrap_or(&NONE_CELL))
                        .collect();
                    let descending = dir == SortDirection::Descending;
                    sort_tree(row_nodes, row_roots, |_, a, b| {
                        let ord = compare_cells(keys[a], keys[b]);
                        if descending {
                            ord.reverse()
                        } else {
                            ord
                        }
                    });
                    self.rows_canonical = false;
                }
                Some((PivotSortKey::ColLabel, _)) | None => {}
            }
        }
        if !self.cols_canonical || col_sort.is_some() {
            let result = Arc::make_mut(&mut self.result);
            if !self.cols_canonical {
                sort_canonical(&mut result.col_nodes, &mut result.col_roots);
                self.cols_canonical = true;
            }
            if col_sort.is_some() {
                sort_tree(&mut result.col_nodes, &mut result.col_roots, |n, a, b| {
                    compare_cells(&n[a].sort_key, &n[b].sort_key).reverse()
                });
                self.cols_canonical = false;
            }
        }
        self.rebuild_visible();
    }

    // ------------------------------------------------------------------
    // Filters-zone popover
    // ------------------------------------------------------------------

    /// Open (or re-open) the value checklist for a Filters-zone field.
    /// `anchor` is the window-absolute position the popover opens at.
    pub fn open_filter_popover(&mut self, field: usize, anchor: Point<Pixels>) {
        if field >= self.source_columns.len() {
            return;
        }
        let allowed = self.filter_values.get(&field);
        let mut pairs: Vec<(String, CellValue)> = if self.row_source.is_some() {
            // Collected by the last background pivot; empty until the scan
            // that follows adding the field lands (it re-opens the list).
            self.scanned_filter_values
                .get(&field)
                .cloned()
                .unwrap_or_default()
        } else {
            let fields = [field];
            let mut collector = FilterValueCollector::new(&fields, usize::MAX);
            for row in self.source_rows.iter() {
                collector.visit(row, &self.label_formats);
            }
            collector.finish().remove(&field).unwrap_or_default()
        };
        pairs.sort_by(|(_, a), (_, b)| compare_cells(a, b));
        let rows = pairs
            .into_iter()
            .map(|(label, _)| {
                let checked = allowed.is_none_or(|set| set.contains(&label));
                FilterValueRow { label, checked }
            })
            .collect();
        self.filter_popover = Some(PivotFilterPopover {
            field,
            rows,
            anchor,
        });
    }

    /// The open Filters-zone popover, if any.
    #[must_use]
    pub fn filter_popover(&self) -> Option<&PivotFilterPopover> {
        self.filter_popover.as_ref()
    }

    /// Toggle one checklist row and re-apply immediately.
    pub fn toggle_filter_popover_value(&mut self, index: usize) {
        if let Some(p) = &mut self.filter_popover {
            if let Some(row) = p.rows.get_mut(index) {
                row.checked = !row.checked;
            }
        }
        self.apply_filter_popover();
    }

    /// Toggle all checklist rows at once and re-apply.
    pub fn toggle_filter_popover_select_all(&mut self) {
        if let Some(p) = &mut self.filter_popover {
            let target = !p.all_checked();
            for row in &mut p.rows {
                row.checked = target;
            }
        }
        self.apply_filter_popover();
    }

    /// Commit the popover's checked set to the active filters and recompute.
    /// All-checked stores no entry (inert filter).
    pub fn apply_filter_popover(&mut self) {
        let Some(p) = &self.filter_popover else {
            return;
        };
        // An empty checklist (values still being read) has nothing to
        // apply; storing its empty allow-list would hide every row.
        if p.rows.is_empty() {
            return;
        }
        let field = p.field;
        if p.all_checked() {
            self.filter_values.remove(&field);
        } else {
            self.filter_values.insert(
                field,
                p.rows
                    .iter()
                    .filter(|r| r.checked)
                    .map(|r| r.label.clone())
                    .collect(),
            );
        }
        self.recompute_in_background();
    }

    /// Close the popover (its edits are already applied — auto-apply).
    pub fn close_filter_popover(&mut self) {
        self.filter_popover = None;
    }

    /// Clear the filter on one Filters-zone field.
    pub fn clear_filter(&mut self, field: usize) {
        if self.filter_values.remove(&field).is_some() {
            self.recompute_in_background();
        }
        if let Some(p) = &mut self.filter_popover {
            if p.field == field {
                for row in &mut p.rows {
                    row.checked = true;
                }
            }
        }
    }

    /// `true` when the given Filters-zone field has an active (non-inert)
    /// filter.
    #[must_use]
    pub fn filter_active(&self, field: usize) -> bool {
        self.filter_values.contains_key(&field)
    }

    // ------------------------------------------------------------------
    // Per-field format dialog
    // ------------------------------------------------------------------

    /// The open format dialog, if any.
    #[must_use]
    pub fn format_dialog(&self) -> Option<&PivotFormatDialog> {
        self.format_dialog.as_ref()
    }

    /// Open the format dialog for `field` as it appears in `zone`. `anchor`
    /// is the window-absolute position the dialog opens at.
    pub fn open_format_dialog(&mut self, field: usize, zone: PivotZone, anchor: Point<Pixels>) {
        if field >= self.source_columns.len() {
            return;
        }
        self.format_dialog = Some(PivotFormatDialog {
            field,
            zone,
            anchor,
        });
    }

    /// Close the format dialog (its edits are already applied — auto-apply).
    pub fn close_format_dialog(&mut self) {
        self.format_dialog = None;
    }

    /// The number format the open dialog is editing: the effective value-cell
    /// format for a Values chip, or the field's effective label format
    /// otherwise.
    #[must_use]
    pub fn format_dialog_format(&self) -> Option<NumberFormat> {
        let dialog = self.format_dialog.as_ref()?;
        let fmt = match dialog.zone {
            PivotZone::Values => &self.value_fmt,
            _ => self.label_formats.get(dialog.field)?,
        };
        // Report the kind-effective alignment (a Text field's labels follow
        // its string alignment, not the number format's).
        let mut number = fmt.number;
        number.alignment = fmt.alignment();
        Some(number)
    }

    /// Apply `mutate` to the open dialog's target format (stored as a config
    /// override) and recompute.
    pub fn update_format_dialog(&mut self, mutate: impl FnOnce(&mut NumberFormat)) {
        let Some(dialog) = self.format_dialog else {
            return;
        };
        let Some(mut fmt) = self.format_dialog_format() else {
            return;
        };
        mutate(&mut fmt);
        let before = self.label_formats.get(dialog.field).cloned();
        match dialog.zone {
            PivotZone::Values => self.config.value_format = Some(fmt),
            _ => {
                self.config.field_formats.insert(dialog.field, fmt);
            }
        }
        self.apply_format_change(dialog, before);
    }

    /// Bring derived state up to date after the dialog edited a format,
    /// doing only the work the change needs: value-cell formats only
    /// affect display; a label format whose text is unchanged (alignment,
    /// red negatives) only affects paint; anything that can change group
    /// labels — and so the grouping itself and the filter allow-lists —
    /// re-runs the engine.
    fn apply_format_change(
        &mut self,
        dialog: PivotFormatDialog,
        before: Option<ResolvedColumnFormat>,
    ) {
        if dialog.zone == PivotZone::Values {
            self.value_fmt = self.build_value_format();
            self.result_generation += 1;
            return;
        }
        self.label_formats = self.build_label_formats();
        let after = self.label_formats.get(dialog.field);
        let same_text = match (before.as_ref(), after) {
            (Some(b), Some(a)) => label_text_unchanged(b, a),
            _ => false,
        };
        if same_text {
            self.result_generation += 1;
        } else {
            self.recompute_in_background();
        }
    }

    /// Drop the open dialog's override, reverting the field to its resolved
    /// default format.
    pub fn reset_format_dialog(&mut self) {
        let Some(dialog) = self.format_dialog else {
            return;
        };
        let before = self.label_formats.get(dialog.field).cloned();
        match dialog.zone {
            PivotZone::Values => self.config.value_format = None,
            _ => {
                self.config.field_formats.remove(&dialog.field);
            }
        }
        self.apply_format_change(dialog, before);
    }

    // ------------------------------------------------------------------
    // Right-click menu / drill-through
    // ------------------------------------------------------------------

    /// Register (or replace) the right-click menu provider. When set, the
    /// provider fully controls the pivot's context menu; built-in `pivot.*`
    /// action ids remain handled by the pivot itself.
    pub fn set_context_menu_provider(
        &mut self,
        provider: impl crate::pivot::context_menu::PivotContextMenuProvider + 'static,
    ) {
        self.context_menu_provider = Some(PivotContextMenuProviderHandle::new(provider));
    }

    /// Register (or replace) the save-configuration action. While registered,
    /// the sidebar renders a save button next to the Layout section that
    /// invokes the handler with the live [`PivotConfig`].
    pub fn on_save_config(&mut self, handler: impl Fn(&PivotConfig, &mut App) + 'static) {
        self.save_config_handler = Some(Rc::new(handler));
    }

    /// Remove the save-configuration action; the sidebar's save button
    /// disappears.
    pub fn clear_save_config_handler(&mut self) {
        self.save_config_handler = None;
    }

    /// Whether a save-configuration action is currently registered.
    #[must_use]
    pub fn has_save_config_handler(&self) -> bool {
        self.save_config_handler.is_some()
    }

    /// The registered save-configuration action, if any.
    #[must_use]
    pub fn save_config_handler(&self) -> Option<PivotSaveConfigHandler> {
        self.save_config_handler.clone()
    }

    /// The grouping path for a row-axis key ([`TOTAL_KEY`] → empty).
    #[must_use]
    pub fn row_path_components(&self, row_key: usize) -> Vec<PivotPathComponent> {
        path_components(
            &self.result.row_nodes,
            &self.config.row_fields,
            &self.source_columns,
            &self.config.blank_label,
            row_key,
        )
    }

    /// The grouping path for a column-axis key ([`TOTAL_KEY`] → empty).
    #[must_use]
    pub fn col_path_components(&self, col_key: usize) -> Vec<PivotPathComponent> {
        path_components(
            &self.result.col_nodes,
            &self.config.column_fields,
            &self.source_columns,
            &self.config.blank_label,
            col_key,
        )
    }

    /// Indices into the source rows that drive the `(row_key, col_key)`
    /// intersection: rows passing the pivot's source filters whose grouping
    /// labels match both paths. [`TOTAL_KEY`] on either axis means "no
    /// constraint on that axis", so totals and subtotals resolve naturally.
    ///
    /// Empty while a [`RowSource`] is installed: finding the rows would
    /// mean reading the whole source on the UI thread.
    #[must_use]
    pub fn source_rows_for(&self, row_key: usize, col_key: usize) -> Vec<usize> {
        if self.row_source.is_some() {
            return Vec::new();
        }
        let constraints: Vec<(usize, String)> = self
            .row_path_components(row_key)
            .into_iter()
            .chain(self.col_path_components(col_key))
            .map(|c| (c.field_index, c.label))
            .collect();
        rows_matching_path(
            &self.source_rows,
            &self.label_formats,
            &self.config.blank_label,
            &self.filtered_source_rows(),
            &constraints,
        )
    }

    /// Per-source-column allowed formatted values that reproduce the
    /// `(row_key, col_key)` cell's driving rows as flat-grid value filters:
    /// the pivot's active source filters plus one allow-set per grouping
    /// path component. Blank groups map to the empty formatted value the
    /// grid's filter pipeline produces for null cells.
    #[must_use]
    pub fn drill_down_filters(
        &self,
        row_key: usize,
        col_key: usize,
    ) -> Vec<(usize, HashSet<String>)> {
        let mut out: Vec<(usize, HashSet<String>)> = self
            .config
            .filter_fields
            .iter()
            .filter_map(|&f| self.filter_values.get(&f).map(|set| (f, set.clone())))
            .collect();
        for comp in self
            .row_path_components(row_key)
            .into_iter()
            .chain(self.col_path_components(col_key))
        {
            let set = drill_filter_set(&comp.label, &self.config.blank_label);
            if let Some(entry) = out.iter_mut().find(|(f, _)| *f == comp.field_index) {
                entry.1 = set;
            } else {
                out.push((comp.field_index, set));
            }
        }
        out
    }

    /// Queue a drill-through for the visible cell at `(row, col)`: the host
    /// widget applies the resulting filters to the flat grid and switches
    /// to the Grid tab. Triggered by double-click and by the built-in
    /// "Show source rows in Grid" menu action.
    ///
    /// While a [`RowSource`] is installed the grid holds only a window of
    /// the rows and cannot filter itself, so the drill goes to the host as a
    /// [`RowSourceDrill`] instead — or does nothing when no host handles it.
    pub fn request_drill_down(&mut self, row: usize, col: usize) {
        let (Some(vr), Some(vc)) = (
            self.visible_rows.get(row).copied(),
            self.visible_cols.get(col).copied(),
        ) else {
            return;
        };
        self.queue_drill(vr.key, vc.key);
    }

    /// Queue the drill for `(row_key, col_key)`: grid filters over in-memory
    /// rows, a [`RowSourceDrill`] for the host over a row source.
    fn queue_drill(&mut self, row_key: usize, col_key: usize) {
        if self.drills_go_to_host() {
            if self.source_drill_enabled {
                self.pending_source_drill = Some(self.source_drill(row_key, col_key));
            }
            return;
        }
        self.pending_drill_down = Some(self.drill_down_filters(row_key, col_key));
    }

    /// Whether drills become a [`RowSourceDrill`] for the host instead of
    /// grid filters: over a row source, or while the user cannot be taken
    /// to the Grid tab.
    fn drills_go_to_host(&self) -> bool {
        self.row_source.is_some() || self.drill_to_host
    }

    /// The rows behind `(row_key, col_key)` as a test over full rows: the
    /// same grouping labels (blank groups included) and Filters-zone
    /// choices the pivot applied when it counted them.
    #[must_use]
    pub fn source_drill(&self, row_key: usize, col_key: usize) -> RowSourceDrill {
        let constraints: Vec<(usize, String)> = self
            .row_path_components(row_key)
            .into_iter()
            .chain(self.col_path_components(col_key))
            .map(|c| (c.field_index, c.label))
            .collect();
        let filters: Vec<(usize, HashSet<String>)> = self
            .config
            .filter_fields
            .iter()
            .filter_map(|&f| self.filter_values.get(&f).map(|set| (f, set.clone())))
            .collect();
        let formats = self.label_formats.clone();
        let blank_label = self.config.blank_label.clone();
        let label = crate::grid::widget::drill_filter_label(
            &self.source_columns,
            &self.drill_down_filters(row_key, col_key),
        );
        RowSourceDrill::new(label, move |row| {
            let grouped = constraints.iter().all(|(field, label)| {
                let cell = row.get(*field).unwrap_or(&CellValue::None);
                if matches!(cell, CellValue::None) {
                    return blank_label == *label;
                }
                formats
                    .get(*field)
                    .is_some_and(|fmt| format_cell(cell, fmt).0 == *label)
            });
            // Same test as `passes_filters`, without a per-row allocation.
            grouped
                && filters.iter().all(|(field, allowed)| {
                    let cell = row.get(*field).unwrap_or(&CellValue::None);
                    formats
                        .get(*field)
                        .is_some_and(|fmt| allowed.contains(&format_cell(cell, fmt).0))
                })
        })
    }

    /// Take the queued drill over the row source, if any.
    pub(crate) fn take_pending_source_drill(&mut self) -> Option<RowSourceDrill> {
        self.pending_source_drill.take()
    }

    /// Take the queued drill-through, if any. Called by the host widget.
    pub(crate) fn take_pending_drill_down(&mut self) -> Option<Vec<(usize, HashSet<String>)>> {
        self.pending_drill_down.take()
    }

    /// Build the [`PivotCellContext`] for a visible cell.
    fn cell_context(&self, vr: &VisibleRow, vc: &VisibleCol) -> PivotCellContext {
        let value = self.result.value(vr.key, vc.key).clone();
        let formatted_value = if matches!(value, CellValue::None) {
            String::new()
        } else {
            format_cell(&value, &self.value_fmt).0
        };
        PivotCellContext {
            row_path: self.row_path_components(vr.key),
            col_path: self.col_path_components(vc.key),
            value,
            formatted_value,
            is_row_grand_total: vr.kind == VisibleRowKind::GrandTotal,
            is_col_grand_total: vc.kind == VisibleColKind::GrandTotal,
            is_row_subtotal: matches!(vr.kind, VisibleRowKind::GroupHeader { .. }),
            is_col_subtotal: matches!(
                vc.kind,
                VisibleColKind::Subtotal | VisibleColKind::Collapsed
            ),
        }
    }

    /// Open the right-click menu for a hit-test result at the given
    /// grid-relative anchor. Builds the [`PivotContextMenuRequest`] and asks
    /// the provider (or the built-in default) for items. Non-interactive
    /// hits close any open menu.
    pub fn open_context_menu(&mut self, hit: PivotHitResult, anchor: Point<Pixels>) {
        self.filter_popover = None;
        let resolved: Option<(PivotMenuTarget, usize, usize)> = match hit {
            PivotHitResult::Cell { row, col } => {
                match (self.visible_rows.get(row), self.visible_cols.get(col)) {
                    (Some(vr), Some(vc)) => {
                        let ctx = self.cell_context(vr, vc);
                        Some((PivotMenuTarget::Cell(ctx), vr.key, vc.key))
                    }
                    _ => None,
                }
            }
            PivotHitResult::RowHeader { row } | PivotHitResult::RowChevron { row } => {
                self.visible_rows.get(row).map(|vr| {
                    (
                        PivotMenuTarget::RowHeader {
                            path: self.row_path_components(vr.key),
                            is_grand_total: vr.kind == VisibleRowKind::GrandTotal,
                        },
                        vr.key,
                        TOTAL_KEY,
                    )
                })
            }
            PivotHitResult::ColHeader { level: 0, .. } | PivotHitResult::Corner => {
                Some((PivotMenuTarget::Corner, TOTAL_KEY, TOTAL_KEY))
            }
            PivotHitResult::ColHeader { level, col } => {
                let depth = level - 1;
                let key = self
                    .col_ancestor_at(col, depth)
                    .or_else(|| self.visible_cols.get(col).map(|vc| vc.key));
                key.map(|key| {
                    let is_grand = key == TOTAL_KEY
                        && self
                            .visible_cols
                            .get(col)
                            .is_some_and(|vc| vc.kind == VisibleColKind::GrandTotal);
                    (
                        PivotMenuTarget::ColHeader {
                            path: self.col_path_components(key),
                            is_grand_total: is_grand,
                        },
                        TOTAL_KEY,
                        key,
                    )
                })
            }
            PivotHitResult::ColChevron { col, depth } => {
                self.col_group_run_at(col, depth).map(|(node, _)| {
                    (
                        PivotMenuTarget::ColHeader {
                            path: self.col_path_components(node),
                            is_grand_total: false,
                        },
                        TOTAL_KEY,
                        node,
                    )
                })
            }
            PivotHitResult::None
            | PivotHitResult::RowBorder { .. }
            | PivotHitResult::ColBorder { .. }
            | PivotHitResult::RowHeaderBorder
            | PivotHitResult::VScrollbar
            | PivotHitResult::HScrollbar => None,
        };
        let Some((target, row_key, col_key)) = resolved else {
            self.menu = None;
            return;
        };

        // Finding the driving rows scans the whole source, and only a
        // registered provider can read them (the built-in actions drill by
        // filters instead), so skip the scan for the built-in menu.
        let source_row_indices = if self.context_menu_provider.is_some() {
            self.source_rows_for(row_key, col_key)
        } else {
            Vec::new()
        };
        let request = PivotContextMenuRequest {
            source_row_indices,
            target,
            aggregation: self.config.aggregation,
            value_field_index: self.config.value_field,
            value_caption: self.result.value_caption.clone(),
            config: self.config.clone(),
        };
        let mut items = match &self.context_menu_provider {
            Some(provider) => provider.menu_items(&request),
            None => PivotMenuItem::standard_items(&request.target),
        };
        if self.drills_go_to_host() && !self.source_drill_enabled {
            drop_show_source_rows(&mut items);
        }
        if items.is_empty() {
            self.menu = None;
            return;
        }
        let drill = self.drill_down_filters(row_key, col_key);
        self.menu = Some(PivotMenu {
            anchor,
            items,
            hovered: None,
            request,
            drill,
            keys: (row_key, col_key),
        });
    }

    /// Execute a clicked menu item. Built-in `pivot.*` ids are handled here;
    /// everything else is dispatched to the registered provider.
    pub(crate) fn execute_menu_action(&mut self, id: &str, menu: PivotMenu, cx: &mut App) {
        match id {
            PIVOT_ACTION_SHOW_SOURCE_ROWS => {
                if self.drills_go_to_host() {
                    let (row_key, col_key) = menu.keys;
                    self.queue_drill(row_key, col_key);
                } else {
                    self.pending_drill_down = Some(menu.drill);
                }
            }
            PIVOT_ACTION_COPY_VALUE => {
                if let Some(cell) = menu.request.clicked_cell() {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                        cell.formatted_value.clone(),
                    ));
                }
            }
            PIVOT_ACTION_COPY_CSV => {
                let csv = self.to_csv();
                if !csv.is_empty() {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(csv));
                }
            }
            _ => {
                if let Some(provider) = self.context_menu_provider.clone() {
                    provider.on_action(id, &menu.request, self, cx);
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Labels
    // ------------------------------------------------------------------

    /// Display label for a visible row.
    #[must_use]
    pub fn row_label(&self, row: &VisibleRow) -> String {
        visible_row_label(&self.result, row, &self.config.blank_label)
    }

    /// Display label for a visible column (as shown at the innermost header
    /// level).
    #[must_use]
    pub fn col_label(&self, col: &VisibleCol) -> String {
        match col.kind {
            VisibleColKind::GrandTotal => {
                crate::localization::text("datatable.pivot.totals.grand_total")
            }
            VisibleColKind::Subtotal | VisibleColKind::Collapsed => self
                .result
                .col_nodes
                .get(col.key)
                .map(|n| {
                    crate::localization::format(
                        "datatable.pivot.totals.group_total",
                        &[("group_label", &self.display_group_label(&n.label))],
                    )
                })
                .unwrap_or_else(|| crate::localization::text("datatable.pivot.totals.total")),
            _ if col.key == TOTAL_KEY => self.result.value_caption.clone(),
            _ => self
                .result
                .col_nodes
                .get(col.key)
                .map(|n| self.display_group_label(&n.label))
                .unwrap_or_default(),
        }
    }

    fn display_group_label(&self, label: &str) -> String {
        display_group_label(label, &self.config.blank_label)
    }

    /// The value cell for a visible (row, col) pair.
    #[must_use]
    pub fn cell_value(&self, row: &VisibleRow, col: &VisibleCol) -> &CellValue {
        self.result.value(row.key, col.key)
    }

    // ------------------------------------------------------------------
    // Geometry / hit testing
    // ------------------------------------------------------------------

    /// Current height of every pivot data row, in logical pixels.
    #[must_use]
    pub fn row_height(&self) -> f32 {
        self.row_height
    }

    /// Set the height of every pivot data row.
    ///
    /// Non-finite values are ignored and finite values are clamped to the
    /// minimum supported height.
    pub fn set_row_height(&mut self, height: f32) {
        if height.is_finite() {
            self.row_height = height.max(MIN_PIVOT_ROW_HEIGHT);
            self.clamp_scroll_to_bounds();
        }
    }

    /// Current width of every pivot value column, in logical pixels.
    #[must_use]
    pub fn column_width(&self) -> f32 {
        self.value_col_width
    }

    /// Set the width of every pivot value column.
    ///
    /// Non-finite values are ignored and finite values are clamped to the
    /// minimum supported width.
    pub fn set_column_width(&mut self, width: f32) {
        if width.is_finite() {
            self.value_col_width = width.max(MIN_PIVOT_COLUMN_WIDTH);
            self.clamp_scroll_to_bounds();
        }
    }

    /// Current width of the row-label area, in logical pixels. In the flat
    /// (tabular) row layout this area is divided evenly among the row-field
    /// sub-columns.
    #[must_use]
    pub fn row_header_area_width(&self) -> f32 {
        self.row_header_width
    }

    /// Set the width of the row-label area (drag its right edge in the UI).
    ///
    /// Non-finite values are ignored and finite values are clamped to the
    /// minimum supported width.
    pub fn set_row_header_width(&mut self, width: f32) {
        if width.is_finite() {
            self.row_header_width = width.max(MIN_PIVOT_ROW_HEADER_WIDTH);
            self.clamp_scroll_to_bounds();
        }
    }

    /// Number of stacked header rows: one caption row plus one row per
    /// column-field level (minimum one).
    #[must_use]
    pub fn header_levels(&self) -> usize {
        1 + self.result.col_depth.max(1)
    }

    /// Total header block height in pixels.
    #[must_use]
    pub fn header_height(&self) -> f32 {
        header_height(self.header_levels(), self.header_row_height)
    }

    /// Content size of the data region (all rows × all columns), in pixels.
    #[must_use]
    pub fn content_size(&self) -> (f32, f32) {
        (
            self.visible_cols.len() as f32 * self.value_col_width,
            self.visible_rows.len() as f32 * self.row_height,
        )
    }

    pub(crate) fn scrollbar_reserved(&self) -> (f32, f32) {
        scrollbar_reservation(
            self.content_size(),
            (
                f32::from(self.bounds.size.width) - self.row_header_width,
                f32::from(self.bounds.size.height) - self.header_height(),
            ),
        )
    }

    pub(crate) fn max_scroll(&self) -> (f32, f32) {
        let (cw, ch) = self.content_size();
        let (rw, rh) = self.scrollbar_reserved();
        let vw = f32::from(self.bounds.size.width) - self.row_header_width - rw;
        let vh = f32::from(self.bounds.size.height) - self.header_height() - rh;
        ((cw - vw).max(0.0), (ch - vh).max(0.0))
    }

    /// Clamp the scroll offset into the valid range after layout changes.
    pub(crate) fn clamp_scroll_to_bounds(&mut self) {
        let (mx, my) = self.max_scroll();
        let s = self.scroll_handle.offset();
        let nx = f32::from(s.x).clamp(0.0, mx);
        let ny = f32::from(s.y).clamp(0.0, my);
        if nx != f32::from(s.x) || ny != f32::from(s.y) {
            self.scroll_handle.set_offset(Point {
                x: px(nx),
                y: px(ny),
            });
        }
    }

    fn clamp_selection(&mut self) {
        let (nr, nc) = (self.visible_rows.len(), self.visible_cols.len());
        if let Some((r1, c1, r2, c2)) = self.selection {
            if nr == 0 || nc == 0 || r1 >= nr || c1 >= nc {
                self.selection = None;
                self.select_anchor = None;
            } else {
                self.selection = Some((r1, c1, r2.min(nr - 1), c2.min(nc - 1)));
            }
        }
    }

    /// Resolve a grid-relative pointer position.
    #[must_use]
    pub fn hit_test(&self, pos: Point<Pixels>) -> PivotHitResult {
        let x = f32::from(pos.x);
        let y = f32::from(pos.y);
        let bw = f32::from(self.bounds.size.width);
        let bh = f32::from(self.bounds.size.height);
        if x < 0.0 || y < 0.0 || x > bw || y > bh {
            return PivotHitResult::None;
        }
        let hdr_h = self.header_height();
        let (mx, my) = self.max_scroll();
        if my > 0.0 && x >= bw - SCROLLBAR_SIZE && y >= hdr_h {
            return PivotHitResult::VScrollbar;
        }
        if mx > 0.0 && y >= bh - SCROLLBAR_SIZE && x >= self.row_header_width {
            return PivotHitResult::HScrollbar;
        }
        let sx = f32::from(self.scroll_handle.offset().x);
        let sy = f32::from(self.scroll_handle.offset().y);

        // The row-label area's right edge, draggable along its full height
        // (header and body). Checked before the header/body branches so it
        // wins over Corner / ColHeader / RowHeader at the boundary.
        if (x - self.row_header_width).abs() <= RESIZE_HIT_SLOP {
            return PivotHitResult::RowHeaderBorder;
        }

        if y < hdr_h {
            if x < self.row_header_width {
                return PivotHitResult::Corner;
            }
            let level = ((y / self.header_row_height) as usize).min(self.header_levels() - 1);
            let cx = x - self.row_header_width + sx;
            if cx < 0.0 {
                return PivotHitResult::None;
            }
            let boundary = (cx / self.value_col_width).round() as usize;
            if boundary > 0
                && boundary <= self.visible_cols.len()
                && (cx - boundary as f32 * self.value_col_width).abs() <= RESIZE_HIT_SLOP
            {
                return PivotHitResult::ColBorder { col: boundary - 1 };
            }
            let col = (cx / self.value_col_width) as usize;
            if col >= self.visible_cols.len() {
                return PivotHitResult::None;
            }
            // Chevron: painted at the start of a group's run, at header
            // level `depth + 1`.
            if level >= 1 {
                let depth = level - 1;
                if let Some((_, run_start)) = self.col_group_run_at(col, depth) {
                    let run_x0 = run_start as f32 * self.value_col_width;
                    let within = cx - run_x0;
                    let is_group = self
                        .col_ancestor_at(col, depth)
                        .map(|n| !self.result.col_nodes[n].is_leaf())
                        .unwrap_or(false);
                    if is_group && (2.0..=2.0 + CHEVRON_SIZE).contains(&within) {
                        return PivotHitResult::ColChevron {
                            col: run_start,
                            depth,
                        };
                    }
                }
            }
            return PivotHitResult::ColHeader { level, col };
        }

        if x < self.row_header_width {
            let ry = y - hdr_h + sy;
            if ry < 0.0 {
                return PivotHitResult::None;
            }
            let boundary = (ry / self.row_height).round() as usize;
            if boundary > 0
                && boundary <= self.visible_rows.len()
                && (ry - boundary as f32 * self.row_height).abs() <= RESIZE_HIT_SLOP
            {
                return PivotHitResult::RowBorder { row: boundary - 1 };
            }
            let row = (ry / self.row_height) as usize;
            if row >= self.visible_rows.len() {
                return PivotHitResult::None;
            }
            let vr = self.visible_rows[row];
            if matches!(vr.kind, VisibleRowKind::GroupHeader { .. }) {
                let indent = vr.depth as f32 * ROW_INDENT + 4.0;
                if x >= indent && x <= indent + CHEVRON_SIZE {
                    return PivotHitResult::RowChevron { row };
                }
            }
            return PivotHitResult::RowHeader { row };
        }

        let cx = x - self.row_header_width + sx;
        let ry = y - hdr_h + sy;
        if cx < 0.0 || ry < 0.0 {
            return PivotHitResult::None;
        }
        let col = (cx / self.value_col_width) as usize;
        let row = (ry / self.row_height) as usize;
        if row < self.visible_rows.len() && col < self.visible_cols.len() {
            PivotHitResult::Cell { row, col }
        } else {
            PivotHitResult::None
        }
    }

    /// For a visible column and a header depth: the group node shown there
    /// plus the first visible column of its contiguous run. `None` when the
    /// column has no ancestor at that depth (e.g. the grand-total column).
    pub(crate) fn col_group_run_at(&self, col: usize, depth: usize) -> Option<(usize, usize)> {
        let run = self.col_runs.get(depth)?.get(col)?;
        run.node.map(|node| (node, run.start))
    }

    /// The column-axis node displayed at `depth` for visible column `col`.
    pub(crate) fn col_ancestor_at(&self, col: usize, depth: usize) -> Option<usize> {
        col_ancestor(&self.result, &self.visible_cols, col, depth)
    }

    // ------------------------------------------------------------------
    // Mouse / keyboard behavior (called by the widget)
    // ------------------------------------------------------------------

    /// Handle a left mouse-down at a grid-relative position.
    pub fn handle_mouse_down(&mut self, pos: Point<Pixels>, shift: bool) {
        let hit = self.hit_test(pos);
        match hit {
            PivotHitResult::VScrollbar => {
                self.scrollbar_drag = Some(ScrollbarAxis::Vertical);
                self.scroll_to_vbar(f32::from(pos.y));
            }
            PivotHitResult::HScrollbar => {
                self.scrollbar_drag = Some(ScrollbarAxis::Horizontal);
                self.scroll_to_hbar(f32::from(pos.x));
            }
            PivotHitResult::RowBorder { row } => {
                self.resize_drag = Some(PivotResizeDrag::Row {
                    boundary: row + 1,
                    start_y: f32::from(pos.y),
                    start_height: self.row_height,
                });
            }
            PivotHitResult::ColBorder { col } => {
                self.resize_drag = Some(PivotResizeDrag::Column {
                    boundary: col + 1,
                    start_x: f32::from(pos.x),
                    start_width: self.value_col_width,
                });
            }
            PivotHitResult::RowHeaderBorder => {
                self.resize_drag = Some(PivotResizeDrag::RowHeader {
                    start_x: f32::from(pos.x),
                    start_width: self.row_header_width,
                });
            }
            PivotHitResult::RowChevron { row } => {
                if let Some(vr) = self.visible_rows.get(row).copied() {
                    self.toggle_row_group(vr.key);
                }
            }
            PivotHitResult::ColChevron { col, depth } => {
                if let Some((node, _)) = self.col_group_run_at(col, depth) {
                    self.toggle_col_group(node);
                } else if let Some(vc) = self.visible_cols.get(col) {
                    if vc.key != TOTAL_KEY {
                        self.toggle_col_group(vc.key);
                    }
                }
            }
            PivotHitResult::Corner => self.cycle_label_sort(),
            PivotHitResult::ColHeader { level, col } => {
                // Innermost header level sorts rows by that column; higher
                // group levels toggle the group under the pointer; the
                // caption row is inert.
                if level == 0 {
                    return;
                }
                if level == self.header_levels() - 1 {
                    if let Some(vc) = self.visible_cols.get(col).copied() {
                        self.cycle_sort_by_column(vc.key);
                    }
                } else {
                    let depth = level - 1;
                    if let Some((node, _)) = self.col_group_run_at(col, depth) {
                        if !self.result.col_nodes[node].is_leaf() {
                            self.toggle_col_group(node);
                        }
                    }
                }
            }
            PivotHitResult::RowHeader { row } => {
                if self.visible_cols.is_empty() {
                    return;
                }
                let last = self.visible_cols.len() - 1;
                self.selection = Some((row, 0, row, last));
                self.select_anchor = Some((row, 0));
            }
            PivotHitResult::Cell { row, col } => {
                if shift {
                    let (ar, ac) = self.select_anchor.unwrap_or((row, col));
                    self.selection = Some(norm_rect(ar, ac, row, col));
                } else {
                    self.selection = Some((row, col, row, col));
                    self.select_anchor = Some((row, col));
                    self.is_selecting = true;
                }
            }
            PivotHitResult::None => {
                self.selection = None;
                self.select_anchor = None;
            }
        }
    }

    /// Handle pointer movement (hover, drag-selection, scrollbar drags).
    pub fn handle_mouse_move(&mut self, pos: Point<Pixels>, left_down: bool) {
        if let Some(drag) = self.resize_drag {
            if !left_down {
                self.resize_drag = None;
            } else {
                match drag {
                    PivotResizeDrag::Row {
                        boundary,
                        start_y,
                        start_height,
                    } => {
                        let delta = (f32::from(pos.y) - start_y) / boundary as f32;
                        self.set_row_height(start_height + delta);
                        self.hover_hit = Some(PivotHitResult::RowBorder { row: boundary - 1 });
                    }
                    PivotResizeDrag::Column {
                        boundary,
                        start_x,
                        start_width,
                    } => {
                        let delta = (f32::from(pos.x) - start_x) / boundary as f32;
                        self.set_column_width(start_width + delta);
                        self.hover_hit = Some(PivotHitResult::ColBorder { col: boundary - 1 });
                    }
                    PivotResizeDrag::RowHeader {
                        start_x,
                        start_width,
                    } => {
                        let delta = f32::from(pos.x) - start_x;
                        self.set_row_header_width(start_width + delta);
                        self.hover_hit = Some(PivotHitResult::RowHeaderBorder);
                    }
                }
                return;
            }
        }
        if let Some(axis) = self.scrollbar_drag {
            if left_down {
                match axis {
                    ScrollbarAxis::Vertical => self.scroll_to_vbar(f32::from(pos.y)),
                    ScrollbarAxis::Horizontal => self.scroll_to_hbar(f32::from(pos.x)),
                }
                return;
            }
            self.scrollbar_drag = None;
        }
        let hit = self.hit_test(pos);
        self.hover_hit = Some(hit);
        if self.is_selecting && left_down {
            if let PivotHitResult::Cell { row, col } = hit {
                if let Some((ar, ac)) = self.select_anchor {
                    self.selection = Some(norm_rect(ar, ac, row, col));
                }
            }
        } else if self.is_selecting {
            self.is_selecting = false;
        }
    }

    /// What the painter shows that pointer, wheel, and key handling can
    /// change. Compared before/after an event so the widget re-renders only
    /// when something visible moved.
    fn interaction_snapshot(&self) -> InteractionSnapshot {
        let offset = self.scroll_handle.offset();
        InteractionSnapshot {
            hover: hover_paint_key(self.hover_hit),
            selection: self.selection,
            scroll: (f32::from(offset.x), f32::from(offset.y)),
            overscroll: self.scroll_overscroll_shift(),
            sizes: (self.row_height, self.value_col_width, self.row_header_width),
            overlays: (self.filter_popover.is_some(), self.menu.is_some()),
        }
    }

    /// [`Self::handle_mouse_move`], returning whether the pivot needs a
    /// repaint (hover affordance, selection, scroll, or a resize changed).
    pub(crate) fn handle_mouse_move_repaints(
        &mut self,
        pos: Point<Pixels>,
        left_down: bool,
    ) -> bool {
        let before = self.interaction_snapshot();
        self.handle_mouse_move(pos, left_down);
        self.interaction_snapshot() != before
    }

    /// [`Self::handle_mouse_up`], returning whether a drag was in progress.
    pub(crate) fn handle_mouse_up_repaints(&mut self) -> bool {
        let dragging =
            self.is_selecting || self.scrollbar_drag.is_some() || self.resize_drag.is_some();
        self.handle_mouse_up();
        dragging
    }

    /// the wheel handler, returning whether the pivot needs a render:
    /// the content moved, or the scroll physics needs its frame loop
    /// started (the widget spawns it from render).
    pub(crate) fn handle_wheel_repaints(
        &mut self,
        delta: (f32, f32),
        precise: bool,
        phase: TouchPhase,
    ) -> bool {
        let before = self.interaction_snapshot();
        self.handle_wheel(delta, precise, phase);
        self.interaction_snapshot() != before
            || (self.scroll_physics.needs_step() && !self.scroll_anim_active)
    }

    /// [`Self::handle_key`], returning whether anything visible changed.
    pub(crate) fn handle_key_repaints(&mut self, ks: &gpui::Keystroke, cx: &mut App) -> bool {
        let before = self.interaction_snapshot();
        self.handle_key(ks, cx);
        self.interaction_snapshot() != before
    }

    /// Handle mouse-up: end any drag.
    pub fn handle_mouse_up(&mut self) {
        self.is_selecting = false;
        self.scrollbar_drag = None;
        self.resize_drag = None;
    }

    /// Route a wheel event through the scroll physics: normal scrolling plus
    /// macOS-style rubber-band overscroll (trackpad) and smooth glide
    /// (discrete wheel). Mirrors `GridState::handle_wheel`; the plain
    /// hard-clamped path stays available as [`Self::apply_scroll_delta`].
    pub(crate) fn handle_wheel(&mut self, delta: (f32, f32), precise: bool, phase: TouchPhase) {
        let (mx, my) = self.max_scroll();
        let s = self.scroll_handle.offset();
        let (nx, ny) = self.scroll_physics.on_wheel(
            delta,
            precise,
            phase,
            (f32::from(s.x), f32::from(s.y)),
            (mx, my),
            self.animations,
            scroll_now(),
        );
        self.scroll_handle.set_offset(Point {
            x: px(nx),
            y: px(ny),
        });
    }

    /// Advance the scroll physics one frame (bounce-back springs and wheel
    /// glide). Returns `(changed, active)`: `changed` says something visible
    /// moved (repaint), `active` says more frames are needed. A held rubber
    /// pull is active-but-unchanged — the widget's timer loop keeps ticking
    /// for the release watchdog without repainting a static frame.
    pub(crate) fn step_scroll_physics(&mut self) -> (bool, bool) {
        let (mx, my) = self.max_scroll();
        let s = self.scroll_handle.offset();
        let before = (f32::from(s.x), f32::from(s.y));
        let before_shift = self.scroll_overscroll_shift();
        let ((nx, ny), active) = self.scroll_physics.step(before, (mx, my), scroll_now());
        self.scroll_handle.set_offset(Point {
            x: px(nx),
            y: px(ny),
        });
        let changed = (nx, ny) != before || self.scroll_overscroll_shift() != before_shift;
        (changed, active)
    }

    /// Displayed overscroll translation for paint, in px added to the
    /// pivot's paint origin.
    pub(crate) fn scroll_overscroll_shift(&self) -> (f32, f32) {
        self.scroll_physics.display_shift((
            f32::from(self.bounds.size.width),
            f32::from(self.bounds.size.height),
        ))
    }

    /// Apply a direct scroll delta, clamped to the content. This is the
    /// instant, physics-free path (keyboard paging, hosts, tests); the wheel
    /// handler goes through the wheel handler instead. Cancels any
    /// in-flight glide or bounce, since a direct write is position control.
    pub fn apply_scroll_delta(&mut self, dx: f32, dy: f32) {
        self.scroll_physics.reset();
        let (mx, my) = self.max_scroll();
        let s = self.scroll_handle.offset();
        let nx = (f32::from(s.x) - dx).clamp(0.0, mx);
        let ny = (f32::from(s.y) - dy).clamp(0.0, my);
        self.scroll_handle.set_offset(Point {
            x: px(nx),
            y: px(ny),
        });
    }

    pub(crate) fn scroll_to_vbar(&mut self, mouse_y: f32) {
        // A thumb drag is direct position control: cancel any wheel glide or
        // bounce so stale physics can't fight the pointer.
        self.scroll_physics.reset();
        let (_, my) = self.max_scroll();
        let hdr = self.header_height();
        let (_, rh) = self.scrollbar_reserved();
        let track_h = f32::from(self.bounds.size.height) - hdr - rh;
        let (_, ch) = self.content_size();
        if track_h <= 0.0 || ch <= 0.0 {
            return;
        }
        let thumb_h = ((track_h * (track_h / ch)).max(20.0)).min(track_h);
        let range = (track_h - thumb_h).max(0.0);
        let rel = (mouse_y - hdr - thumb_h * 0.5).clamp(0.0, range);
        let frac = if range > 0.0 { rel / range } else { 0.0 };
        let x = self.scroll_handle.offset().x;
        self.scroll_handle.set_offset(Point {
            x,
            y: px(frac * my),
        });
    }

    pub(crate) fn scroll_to_hbar(&mut self, mouse_x: f32) {
        self.scroll_physics.reset();
        let (mx, _) = self.max_scroll();
        let (rw, _) = self.scrollbar_reserved();
        let track_x = self.row_header_width;
        let track_w = f32::from(self.bounds.size.width) - self.row_header_width - rw;
        let (cw, _) = self.content_size();
        if track_w <= 0.0 || cw <= 0.0 {
            return;
        }
        let thumb_w = ((track_w * (track_w / cw)).max(20.0)).min(track_w);
        let range = (track_w - thumb_w).max(0.0);
        let rel = (mouse_x - track_x - thumb_w * 0.5).clamp(0.0, range);
        let frac = if range > 0.0 { rel / range } else { 0.0 };
        let y = self.scroll_handle.offset().y;
        self.scroll_handle.set_offset(Point {
            x: px(frac * mx),
            y,
        });
    }

    /// Handle a keystroke: copy bindings, escape, arrow-key selection moves.
    pub fn handle_key(&mut self, ks: &gpui::Keystroke, cx: &mut App) {
        if self.key_bindings.copy.matches(ks) {
            self.copy_selection(false, cx);
            return;
        }
        if self.key_bindings.copy_with_headers.matches(ks) {
            self.copy_selection(true, cx);
            return;
        }
        match ks.key.as_str() {
            "escape" => {
                self.selection = None;
                self.select_anchor = None;
                self.filter_popover = None;
                self.menu = None;
            }
            "up" => self.move_selection(0, -1),
            "down" => self.move_selection(0, 1),
            "left" => self.move_selection(-1, 0),
            "right" => self.move_selection(1, 0),
            _ => {}
        }
    }

    fn move_selection(&mut self, dx: i32, dy: i32) {
        let nr = self.visible_rows.len() as i32;
        let nc = self.visible_cols.len() as i32;
        if nr == 0 || nc == 0 {
            return;
        }
        let (r, c) = match self.selection {
            Some((r1, c1, ..)) => (r1 as i32, c1 as i32),
            None => (0, 0),
        };
        let r = (r + dy).clamp(0, nr - 1) as usize;
        let c = (c + dx).clamp(0, nc - 1) as usize;
        self.selection = Some((r, c, r, c));
        self.select_anchor = Some((r, c));
    }

    // ------------------------------------------------------------------
    // Copy / export
    // ------------------------------------------------------------------

    /// Copy the selected rectangle (or the whole visible pivot when nothing
    /// is selected) to the clipboard as TSV.
    pub fn copy_selection(&self, with_headers: bool, cx: &mut App) {
        let text = self.selection_text(with_headers, '\t');
        if !text.is_empty() {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        }
    }

    /// Build the copy text for the current selection (whole pivot if none),
    /// using `sep` between fields.
    #[must_use]
    pub fn selection_text(&self, with_headers: bool, sep: char) -> String {
        use std::fmt::Write as _;
        if self.visible_rows.is_empty() || self.visible_cols.is_empty() {
            return String::new();
        }
        let (r1, c1, r2, c2) = self.selection.unwrap_or((
            0,
            0,
            self.visible_rows.len() - 1,
            self.visible_cols.len() - 1,
        ));
        let mut out = String::new();
        if with_headers {
            for c in c1..=c2 {
                out.push(sep);
                out.push_str(&self.col_label(&self.visible_cols[c]));
            }
            out.push('\n');
        }
        for r in r1..=r2 {
            let vr = &self.visible_rows[r];
            if with_headers {
                let _ = write!(out, "{}{}", "  ".repeat(vr.depth), self.row_label(vr));
                out.push(sep);
            }
            for c in c1..=c2 {
                if c > c1 {
                    out.push(sep);
                }
                let cell = self.cell_value(vr, &self.visible_cols[c]);
                if !matches!(cell, CellValue::None) {
                    out.push_str(&format_cell(cell, &self.value_fmt).0);
                }
            }
            out.push('\n');
        }
        out
    }

    /// Export the **fully expanded** pivot as CSV: one column per row field
    /// (hierarchical labels), one column per leaf column, plus totals as
    /// configured. Ignores the current collapse state.
    #[must_use]
    pub fn to_csv(&self) -> String {
        let res = &self.result;
        let mut out = String::new();
        let col_leaves = res.col_leaves();
        let want_grand_col = self.config.show_column_grand_total && !col_leaves.is_empty();

        let mut header: Vec<String> = if res.row_depth == 0 {
            vec![String::new()]
        } else {
            res.row_field_names.clone()
        };
        if col_leaves.is_empty() {
            header.push(res.value_caption.clone());
        } else {
            for &leaf in &col_leaves {
                header.push(
                    node_path(&res.col_nodes, leaf)
                        .iter()
                        .map(|label| self.display_group_label(label))
                        .collect::<Vec<_>>()
                        .join(" / "),
                );
            }
        }
        if want_grand_col {
            header.push(crate::localization::text(
                "datatable.pivot.totals.grand_total",
            ));
        }
        push_csv_line(&mut out, &header);

        let value_cols: Vec<usize> = if col_leaves.is_empty() {
            vec![TOTAL_KEY]
        } else {
            col_leaves
        };
        let fmt_value = |cell: &CellValue| {
            if matches!(cell, CellValue::None) {
                String::new()
            } else {
                format_cell(cell, &self.value_fmt).0
            }
        };
        let emit_line = |out: &mut String, labels: Vec<String>, row_key: usize| {
            let mut fields = labels;
            for &ck in &value_cols {
                fields.push(fmt_value(res.value(row_key, ck)));
            }
            if want_grand_col {
                fields.push(fmt_value(res.value(row_key, TOTAL_KEY)));
            }
            push_csv_line(out, &fields);
        };

        let row_leaves = res.row_leaves();
        if row_leaves.is_empty() && res.row_depth == 0 && !res.values.is_empty() {
            emit_line(
                &mut out,
                vec![crate::localization::text("datatable.pivot.totals.total")],
                TOTAL_KEY,
            );
        }
        for &leaf in &row_leaves {
            let mut labels: Vec<String> = node_path(&res.row_nodes, leaf)
                .iter()
                .map(|label| self.display_group_label(label))
                .collect();
            while labels.len() < res.row_depth {
                labels.push(String::new());
            }
            emit_line(&mut out, labels, leaf);
        }
        if self.config.show_row_grand_total && !row_leaves.is_empty() {
            let mut labels = vec![crate::localization::text(
                "datatable.pivot.totals.grand_total",
            )];
            while labels.len() < res.row_depth.max(1) {
                labels.push(String::new());
            }
            emit_line(&mut out, labels, TOTAL_KEY);
        }
        out
    }
}

fn default_value_format() -> ResolvedColumnFormat {
    crate::config::GridConfig::default().resolve(usize::MAX, ColumnKind::Decimal)
}

/// Whether two label formats produce the same label text, differing at
/// most in presentation (alignment, red negatives), which paint reads
/// straight from the formats.
fn label_text_unchanged(a: &ResolvedColumnFormat, b: &ResolvedColumnFormat) -> bool {
    let strip = |f: &ResolvedColumnFormat| {
        let mut f = f.clone();
        f.number.alignment = TextAlignment::Left;
        f.number.show_negative_red = false;
        f.string.alignment = TextAlignment::Left;
        f.date.alignment = TextAlignment::Left;
        f.boolean.alignment = TextAlignment::Left;
        f
    };
    strip(a) == strip(b)
}

/// Total height of `levels` stacked header rows.
pub(crate) fn header_height(levels: usize, header_row_height: f32) -> f32 {
    levels as f32 * header_row_height
}

/// Space reserved for the `(vertical, horizontal)` scrollbars: a bar is
/// shown when the `(width, height)` content overflows the data viewport
/// (the bounds minus the row-label area and the header block).
pub(crate) fn scrollbar_reservation(content: (f32, f32), viewport: (f32, f32)) -> (f32, f32) {
    let reserved_w = if content.1 > viewport.1 {
        SCROLLBAR_SIZE
    } else {
        0.0
    };
    let reserved_h = if content.0 > viewport.0 {
        SCROLLBAR_SIZE
    } else {
        0.0
    };
    (reserved_w, reserved_h)
}

/// A group label as displayed: the default blank label is localized,
/// everything else shows as grouped.
pub(crate) fn display_group_label(label: &str, blank_label: &str) -> String {
    if label == blank_label && blank_label == "(blank)" {
        crate::localization::text("datatable.pivot.group.blank")
    } else {
        label.to_owned()
    }
}

/// Display label for a visible row (shared by the state and the painter).
pub(crate) fn visible_row_label(
    result: &PivotResult,
    row: &VisibleRow,
    blank_label: &str,
) -> String {
    match row.kind {
        VisibleRowKind::GrandTotal => {
            crate::localization::text("datatable.pivot.totals.grand_total")
        }
        _ if row.key == TOTAL_KEY => crate::localization::text("datatable.pivot.totals.total"),
        _ => result
            .row_nodes
            .get(row.key)
            .map(|n| display_group_label(&n.label, blank_label))
            .unwrap_or_default(),
    }
}

/// See [`PivotState::interaction_snapshot`].
#[derive(Clone, Copy, PartialEq)]
struct InteractionSnapshot {
    hover: Option<PivotHitResult>,
    selection: Option<(usize, usize, usize, usize)>,
    scroll: (f32, f32),
    overscroll: (f32, f32),
    sizes: (f32, f32, f32),
    overlays: (bool, bool),
}

/// The part of a hover hit the painter reads: header glyphs and cursors
/// react to header, chevron, corner, and border hits; moving between data
/// cells, row labels, or empty space paints nothing new.
fn hover_paint_key(hit: Option<PivotHitResult>) -> Option<PivotHitResult> {
    match hit {
        Some(
            PivotHitResult::Cell { .. }
            | PivotHitResult::RowHeader { .. }
            | PivotHitResult::None
            | PivotHitResult::VScrollbar
            | PivotHitResult::HScrollbar,
        )
        | None => None,
        other => other,
    }
}

fn norm_rect(r1: usize, c1: usize, r2: usize, c2: usize) -> (usize, usize, usize, usize) {
    (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2))
}

fn push_csv_line(out: &mut String, fields: &[String]) {
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        if f.contains(',') || f.contains('"') || f.contains('\n') {
            out.push('"');
            out.push_str(&f.replace('"', "\"\""));
            out.push('"');
        } else {
            out.push_str(f);
        }
    }
    out.push('\n');
}

/// The label path from the root down to `node`, e.g. `["Europe", "Widget"]`.
pub(crate) fn node_path(nodes: &[PivotNode], node: usize) -> Vec<String> {
    let mut path = Vec::new();
    let mut current = Some(node);
    while let Some(id) = current {
        path.push(nodes[id].label.clone());
        current = nodes[id].parent;
    }
    path.reverse();
    path
}

/// The node whose grouping path (root → node labels) is `path`, if any.
fn find_node_by_path(nodes: &[PivotNode], roots: &[usize], path: &[String]) -> Option<usize> {
    let mut level = roots;
    let mut found = None;
    for label in path {
        let id = level
            .iter()
            .copied()
            .find(|&id| nodes.get(id).is_some_and(|n| &n.label == label))?;
        level = &nodes[id].children;
        found = Some(id);
    }
    found
}

/// The full grouping path (root → `key`) as public path components.
/// [`TOTAL_KEY`] and out-of-range keys yield an empty path.
pub(crate) fn path_components(
    nodes: &[PivotNode],
    fields: &[usize],
    columns: &[Column],
    blank_label: &str,
    key: usize,
) -> Vec<PivotPathComponent> {
    if key == TOTAL_KEY || key >= nodes.len() {
        return Vec::new();
    }
    let mut chain = Vec::new();
    let mut current = Some(key);
    while let Some(id) = current {
        chain.push(id);
        current = nodes[id].parent;
    }
    chain.reverse();
    chain
        .into_iter()
        .map(|id| {
            let node = &nodes[id];
            let field_index = fields.get(node.depth).copied().unwrap_or(usize::MAX);
            PivotPathComponent {
                field_index,
                field_name: columns
                    .get(field_index)
                    .map(|c| c.name.clone())
                    .unwrap_or_default(),
                label: node.label.clone(),
                group_value: node.sort_key.clone(),
                is_blank: node.label == blank_label,
            }
        })
        .collect()
}

/// Filter `base` down to the rows whose grouping labels satisfy every
/// `(field, label)` constraint, using the same labeling rule as the engine
/// (null cells take `blank_label`, everything else its formatted value).
pub(crate) fn rows_matching_path(
    rows: &[Vec<CellValue>],
    formats: &[ResolvedColumnFormat],
    blank_label: &str,
    base: &[usize],
    constraints: &[(usize, String)],
) -> Vec<usize> {
    if constraints.is_empty() {
        return base.to_vec();
    }
    let mut test = PathTest::new(constraints, formats, blank_label);
    base.iter()
        .copied()
        .filter(|&r| rows.get(r).is_some_and(|row| test.matches(row)))
        .collect()
}

/// The flat-grid filter allow-set that selects a pivot group's rows. Blank
/// groups match the empty formatted value the grid produces for null cells
/// (plus the literal blank label, since the engine merges both into one
/// group).
pub(crate) fn drill_filter_set(label: &str, blank_label: &str) -> HashSet<String> {
    if label == blank_label {
        HashSet::from([String::new(), label.to_owned()])
    } else {
        HashSet::from([label.to_owned()])
    }
}

/// Paths of every non-leaf node (used by collapse-all).
fn all_group_paths(nodes: &[PivotNode]) -> HashSet<Vec<String>> {
    nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| !n.is_leaf())
        .map(|(id, _)| node_path(nodes, id))
        .collect()
}

/// Which nodes the collapse set names, by node id. Collapse state is kept
/// as label paths (they survive recomputes; node ids do not); resolving
/// each path once against a `(parent, label)` index keeps flattening free
/// of per-node label clones and path lookups.
fn collapsed_node_mask(nodes: &[PivotNode], collapsed: &HashSet<Vec<String>>) -> Option<Vec<bool>> {
    if collapsed.is_empty() {
        return None;
    }
    let index: FxHashMap<(usize, &str), usize> = nodes
        .iter()
        .enumerate()
        .map(|(id, n)| ((n.parent.unwrap_or(TOTAL_KEY), n.label.as_str()), id))
        .collect();
    let mut mask = vec![false; nodes.len()];
    for path in collapsed {
        let mut parent = TOTAL_KEY;
        let mut found = None;
        for label in path {
            match index.get(&(parent, label.as_str())) {
                Some(&id) => {
                    parent = id;
                    found = Some(id);
                }
                None => {
                    found = None;
                    break;
                }
            }
        }
        if let Some(id) = found {
            mask[id] = true;
        }
    }
    Some(mask)
}

/// Flatten the row tree into display rows, honoring the collapse set.
pub(crate) fn flatten_rows(
    result: &PivotResult,
    collapsed: &HashSet<Vec<String>>,
    config: &PivotConfig,
) -> Vec<VisibleRow> {
    let mut out = Vec::new();
    if result.row_depth == 0 {
        // No row fields: a single total row (when there is anything to show).
        if !result.values.is_empty() {
            out.push(VisibleRow {
                key: TOTAL_KEY,
                depth: 0,
                kind: VisibleRowKind::Leaf,
                zebra: false,
            });
        }
        return out;
    }
    if config.flat_rows {
        // Flat/tabular layout: one row per innermost leaf combination, in the
        // current sort order (`row_leaves` walks the already-resorted tree),
        // with no group-header rows, indentation, or subtotals. Each field's
        // value is painted in its own row-header column (see `paint.rs`).
        // Zebra alternates across the whole flat list rather than resetting
        // per group.
        let mut zebra = false;
        for leaf in result.row_leaves() {
            out.push(VisibleRow {
                key: leaf,
                depth: result.row_nodes[leaf].depth,
                kind: VisibleRowKind::Leaf,
                zebra,
            });
            zebra = !zebra;
        }
        if config.show_row_grand_total && !out.is_empty() {
            out.push(VisibleRow {
                key: TOTAL_KEY,
                depth: 0,
                kind: VisibleRowKind::GrandTotal,
                zebra: false,
            });
        }
        return out;
    }
    fn walk(
        result: &PivotResult,
        collapsed: Option<&[bool]>,
        id: usize,
        zebra: &mut bool,
        out: &mut Vec<VisibleRow>,
    ) {
        let node = &result.row_nodes[id];
        if node.is_leaf() {
            out.push(VisibleRow {
                key: id,
                depth: node.depth,
                kind: VisibleRowKind::Leaf,
                zebra: *zebra,
            });
            *zebra = !*zebra;
        } else if collapsed.is_some_and(|mask| mask[id]) {
            *zebra = false;
            out.push(VisibleRow {
                key: id,
                depth: node.depth,
                kind: VisibleRowKind::GroupHeader { expanded: false },
                zebra: false,
            });
        } else {
            // Striping restarts inside every group.
            *zebra = false;
            out.push(VisibleRow {
                key: id,
                depth: node.depth,
                kind: VisibleRowKind::GroupHeader { expanded: true },
                zebra: false,
            });
            for &child in &node.children {
                walk(result, collapsed, child, zebra, out);
            }
            *zebra = false;
        }
    }
    let mask = collapsed_node_mask(&result.row_nodes, collapsed);
    let mut zebra = false;
    for &root in &result.row_roots {
        walk(result, mask.as_deref(), root, &mut zebra, &mut out);
    }
    if config.show_row_grand_total && !out.is_empty() {
        out.push(VisibleRow {
            key: TOTAL_KEY,
            depth: 0,
            kind: VisibleRowKind::GrandTotal,
            zebra: false,
        });
    }
    out
}

/// Flatten the column tree into display columns, honoring the collapse set.
pub(crate) fn flatten_cols(
    result: &PivotResult,
    collapsed: &HashSet<Vec<String>>,
    config: &PivotConfig,
) -> Vec<VisibleCol> {
    let mut out = Vec::new();
    if result.col_depth == 0 {
        if !result.values.is_empty() {
            out.push(VisibleCol {
                key: TOTAL_KEY,
                depth: 0,
                kind: VisibleColKind::Leaf,
            });
        }
        return out;
    }
    fn walk(
        result: &PivotResult,
        collapsed: Option<&[bool]>,
        config: &PivotConfig,
        id: usize,
        out: &mut Vec<VisibleCol>,
    ) {
        let node = &result.col_nodes[id];
        if node.is_leaf() {
            out.push(VisibleCol {
                key: id,
                depth: node.depth,
                kind: VisibleColKind::Leaf,
            });
        } else if collapsed.is_some_and(|mask| mask[id]) {
            out.push(VisibleCol {
                key: id,
                depth: node.depth,
                kind: VisibleColKind::Collapsed,
            });
        } else {
            for &child in &node.children {
                walk(result, collapsed, config, child, out);
            }
            if config.show_column_subtotals {
                out.push(VisibleCol {
                    key: id,
                    depth: node.depth,
                    kind: VisibleColKind::Subtotal,
                });
            }
        }
    }
    let mask = collapsed_node_mask(&result.col_nodes, collapsed);
    for &root in &result.col_roots {
        walk(result, mask.as_deref(), config, root, &mut out);
    }
    if config.show_column_grand_total && !out.is_empty() {
        out.push(VisibleCol {
            key: TOTAL_KEY,
            depth: 0,
            kind: VisibleColKind::GrandTotal,
        });
    }
    out
}

/// One visible column's merged header group at one depth: the group node
/// shown there (`None` below a collapsed group, on subtotal or grand-total
/// columns) and the visible-column span `[start, end)` of its contiguous
/// run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ColRun {
    pub(crate) node: Option<usize>,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

/// The column-axis node displayed at `depth` for visible column `col`.
pub(crate) fn col_ancestor(
    result: &PivotResult,
    visible_cols: &[VisibleCol],
    col: usize,
    depth: usize,
) -> Option<usize> {
    let vc = visible_cols.get(col)?;
    if vc.key == TOTAL_KEY {
        return None;
    }
    let mut id = vc.key;
    let mut d = result.col_nodes.get(id)?.depth;
    if depth > d {
        return None;
    }
    while d > depth {
        id = result.col_nodes.get(id)?.parent?;
        d -= 1;
    }
    Some(id)
}

/// [`ColRun`]s for every column-header depth and visible column, in one
/// linear pass per depth.
pub(crate) fn col_runs(result: &PivotResult, visible_cols: &[VisibleCol]) -> Vec<Vec<ColRun>> {
    (0..result.col_depth)
        .map(|depth| {
            let nodes: Vec<Option<usize>> = (0..visible_cols.len())
                .map(|col| col_ancestor(result, visible_cols, col, depth))
                .collect();
            let mut runs = Vec::with_capacity(nodes.len());
            let mut start = 0;
            while start < nodes.len() {
                let node = nodes[start];
                let mut end = start + 1;
                if node.is_some() {
                    while end < nodes.len() && nodes[end] == node {
                        end += 1;
                    }
                }
                for _ in start..end {
                    runs.push(ColRun { node, start, end });
                }
                start = end;
            }
            runs
        })
        .collect()
}

/// Sort both roots and every sibling list by the nodes' grouping value.
#[cfg(test)]
fn sort_axis_by_key(nodes: &mut [PivotNode], roots: &mut [usize], descending: bool) {
    sort_tree(nodes, roots, |n, a, b| {
        let ord = compare_cells(&n[a].sort_key, &n[b].sort_key);
        if descending {
            ord.reverse()
        } else {
            ord
        }
    });
}

/// Sort both roots and every sibling list by a per-node key vector.
#[cfg(test)]
fn sort_axis_by(
    nodes: &mut [PivotNode],
    roots: &mut [usize],
    keys: &[CellValue],
    descending: bool,
) {
    sort_tree(nodes, roots, |_, a, b| {
        let ord = compare_cells(&keys[a], &keys[b]);
        if descending {
            ord.reverse()
        } else {
            ord
        }
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::config::{GridConfig, KeyBindings};
    use crate::data::ColumnKind;
    use CellValue::{Decimal, Integer, Text};

    fn fixture_result(config: &PivotConfig) -> PivotResult {
        let columns = vec![
            Column::new("region", ColumnKind::Text, 100.0),
            Column::new("product", ColumnKind::Text, 100.0),
            Column::new("year", ColumnKind::Integer, 80.0),
            Column::new("amount", ColumnKind::Decimal, 100.0),
        ];
        let r = |region: &str, product: &str, year: i64, amount: f64| {
            vec![
                Text(region.into()),
                Text(product.into()),
                Integer(year),
                Decimal(amount),
            ]
        };
        let rows = vec![
            r("Europe", "Widget", 2023, 10.0),
            r("Europe", "Widget", 2024, 20.0),
            r("Europe", "Gadget", 2023, 5.0),
            r("Asia", "Widget", 2023, 7.0),
            r("Asia", "Gadget", 2024, 3.0),
        ];
        let formats = GridConfig::default().resolve_all(&columns);
        let all: Vec<usize> = (0..rows.len()).collect();
        compute_pivot(&columns, &rows, &all, config, &formats)
    }

    fn two_level_config() -> PivotConfig {
        PivotConfig {
            row_fields: vec![0, 1],
            column_fields: vec![2],
            value_field: Some(3),
            ..PivotConfig::default()
        }
    }

    #[test]
    fn flatten_rows_expanded_lists_headers_and_leaves() {
        let cfg = two_level_config();
        let result = fixture_result(&cfg);
        let rows = flatten_rows(&result, &HashSet::new(), &cfg);
        // Asia(hdr) Gadget Widget Europe(hdr) Gadget Widget GrandTotal
        assert_eq!(rows.len(), 7);
        assert_eq!(rows[0].kind, VisibleRowKind::GroupHeader { expanded: true });
        assert_eq!(rows[0].depth, 0);
        assert_eq!(rows[1].kind, VisibleRowKind::Leaf);
        assert_eq!(rows[1].depth, 1);
        assert_eq!(rows[6].kind, VisibleRowKind::GrandTotal);
    }

    #[test]
    fn flatten_rows_collapse_hides_children() {
        let cfg = two_level_config();
        let result = fixture_result(&cfg);
        let mut collapsed = HashSet::new();
        collapsed.insert(vec!["Asia".to_owned()]);
        let rows = flatten_rows(&result, &collapsed, &cfg);
        // Asia(collapsed) Europe(hdr) Gadget Widget GrandTotal
        assert_eq!(rows.len(), 5);
        assert_eq!(
            rows[0].kind,
            VisibleRowKind::GroupHeader { expanded: false }
        );
        assert_eq!(rows[1].kind, VisibleRowKind::GroupHeader { expanded: true });
    }

    #[test]
    fn flatten_rows_without_grand_total() {
        let mut cfg = two_level_config();
        cfg.show_row_grand_total = false;
        let result = fixture_result(&cfg);
        let rows = flatten_rows(&result, &HashSet::new(), &cfg);
        assert!(rows.iter().all(|r| r.kind != VisibleRowKind::GrandTotal));
    }

    #[test]
    fn flatten_rows_flat_lists_leaf_combinations_without_hierarchy() {
        let mut cfg = two_level_config();
        cfg.flat_rows = true;
        let result = fixture_result(&cfg);
        let rows = flatten_rows(&result, &HashSet::new(), &cfg);
        // 4 distinct (region, product) leaves + grand total; no group headers.
        assert_eq!(rows.len(), 5);
        assert!(rows[..4].iter().all(|r| r.kind == VisibleRowKind::Leaf));
        assert!(rows
            .iter()
            .all(|r| !matches!(r.kind, VisibleRowKind::GroupHeader { .. })));
        assert_eq!(rows[4].kind, VisibleRowKind::GrandTotal);
        // Each leaf carries the full path (both row fields) for its tabular
        // row-header columns, in depth-first (sorted) order.
        let paths: Vec<Vec<String>> = rows[..4]
            .iter()
            .map(|r| node_path(&result.row_nodes, r.key))
            .collect();
        assert!(paths.iter().all(|p| p.len() == 2));
        assert_eq!(paths[0], vec!["Asia".to_owned(), "Gadget".to_owned()]);
        assert_eq!(paths[3], vec!["Europe".to_owned(), "Widget".to_owned()]);
    }

    #[test]
    fn flatten_rows_flat_respects_grand_total_toggle() {
        let mut cfg = two_level_config();
        cfg.flat_rows = true;
        cfg.show_row_grand_total = false;
        let result = fixture_result(&cfg);
        let rows = flatten_rows(&result, &HashSet::new(), &cfg);
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().all(|r| r.kind == VisibleRowKind::Leaf));
    }

    #[test]
    fn flatten_cols_leaves_plus_grand_total() {
        let cfg = two_level_config();
        let result = fixture_result(&cfg);
        let cols = flatten_cols(&result, &HashSet::new(), &cfg);
        // 2023, 2024, Grand Total
        assert_eq!(cols.len(), 3);
        assert_eq!(cols[0].kind, VisibleColKind::Leaf);
        assert_eq!(cols[2].kind, VisibleColKind::GrandTotal);
    }

    #[test]
    fn flatten_cols_collapsed_group_is_single_column() {
        let mut cfg = two_level_config();
        // Two column levels: year then product.
        cfg.row_fields = vec![0];
        cfg.column_fields = vec![2, 1];
        let result = fixture_result(&cfg);
        // Group labels follow the resolved column format, so derive the
        // collapse path from the first year group rather than hardcoding it.
        let first_year = result.col_roots[0];
        let mut collapsed = HashSet::new();
        collapsed.insert(vec![result.col_nodes[first_year].label.clone()]);
        let cols = flatten_cols(&result, &collapsed, &cfg);
        // 2023 collapsed → 1 col; 2024 expanded → its product leaves; + grand.
        assert_eq!(cols[0].kind, VisibleColKind::Collapsed);
        assert!(cols.len() >= 3);
    }

    #[test]
    fn flatten_cols_subtotal_columns_follow_expanded_groups() {
        let mut cfg = two_level_config();
        cfg.row_fields = vec![0];
        cfg.column_fields = vec![2, 1];
        cfg.show_column_subtotals = true;
        let result = fixture_result(&cfg);
        let cols = flatten_cols(&result, &HashSet::new(), &cfg);
        let subtotal_count = cols
            .iter()
            .filter(|c| c.kind == VisibleColKind::Subtotal)
            .count();
        assert_eq!(subtotal_count, 2); // one per year group
                                       // Each subtotal column directly follows its group's leaves.
        let first_sub = cols
            .iter()
            .position(|c| c.kind == VisibleColKind::Subtotal)
            .unwrap();
        assert!(first_sub > 0);
        assert_eq!(cols[first_sub - 1].kind, VisibleColKind::Leaf);
    }

    #[test]
    fn flatten_cols_no_column_fields_yields_single_value_column() {
        let mut cfg = two_level_config();
        cfg.column_fields = vec![];
        let result = fixture_result(&cfg);
        let cols = flatten_cols(&result, &HashSet::new(), &cfg);
        assert_eq!(cols.len(), 1);
        assert_eq!(cols[0].key, TOTAL_KEY);
    }

    #[test]
    fn flatten_empty_result_is_empty() {
        let cfg = PivotConfig::default();
        let result = PivotResult::default();
        assert!(flatten_rows(&result, &HashSet::new(), &cfg).is_empty());
        assert!(flatten_cols(&result, &HashSet::new(), &cfg).is_empty());
    }

    #[test]
    fn sort_axis_descending_reverses_roots_and_children() {
        let cfg = two_level_config();
        let mut result = fixture_result(&cfg);
        let labels = |result: &PivotResult| -> Vec<String> {
            result
                .row_roots
                .iter()
                .map(|&r| result.row_nodes[r].label.clone())
                .collect()
        };
        assert_eq!(labels(&result), vec!["Asia", "Europe"]);
        let mut roots = result.row_roots.clone();
        sort_axis_by_key(&mut result.row_nodes, &mut roots, true);
        result.row_roots = roots;
        assert_eq!(labels(&result), vec!["Europe", "Asia"]);
        let asia = result.row_roots[1];
        let child_labels: Vec<&str> = result.row_nodes[asia]
            .children
            .iter()
            .map(|&c| result.row_nodes[c].label.as_str())
            .collect();
        assert_eq!(child_labels, vec!["Widget", "Gadget"]);
    }

    #[test]
    fn sort_axis_by_values_orders_missing_first_ascending() {
        let cfg = two_level_config();
        let mut result = fixture_result(&cfg);
        // Sort roots by their 2024 column: Europe=20, Asia=3.
        let y2024 = result
            .col_roots
            .iter()
            .copied()
            .find(|&c| result.col_nodes[c].sort_key == Integer(2024))
            .unwrap();
        let keys: Vec<CellValue> = (0..result.row_nodes.len())
            .map(|id| {
                result
                    .values
                    .get(&(id, y2024))
                    .cloned()
                    .unwrap_or(CellValue::None)
            })
            .collect();
        let mut roots = result.row_roots.clone();
        sort_axis_by(&mut result.row_nodes, &mut roots, &keys, false);
        let labels: Vec<&str> = roots
            .iter()
            .map(|&r| result.row_nodes[r].label.as_str())
            .collect();
        assert_eq!(labels, vec!["Asia", "Europe"]);
        sort_axis_by(&mut result.row_nodes, &mut roots, &keys, true);
        let labels: Vec<&str> = roots
            .iter()
            .map(|&r| result.row_nodes[r].label.as_str())
            .collect();
        assert_eq!(labels, vec!["Europe", "Asia"]);
    }

    #[test]
    fn node_path_walks_to_root() {
        let cfg = two_level_config();
        let result = fixture_result(&cfg);
        let europe = result
            .row_nodes
            .iter()
            .position(|n| n.label == "Europe")
            .unwrap();
        let widget = result.row_nodes[europe]
            .children
            .iter()
            .copied()
            .find(|&c| result.row_nodes[c].label == "Widget")
            .unwrap();
        assert_eq!(
            node_path(&result.row_nodes, widget),
            vec!["Europe".to_owned(), "Widget".to_owned()]
        );
    }

    #[test]
    fn all_group_paths_lists_only_non_leaves() {
        let cfg = two_level_config();
        let result = fixture_result(&cfg);
        let paths = all_group_paths(&result.row_nodes);
        assert_eq!(paths.len(), 2); // Asia, Europe
        assert!(paths.contains(&vec!["Asia".to_owned()]));
    }

    #[test]
    fn csv_line_quotes_fields_with_commas_and_quotes() {
        let mut out = String::new();
        push_csv_line(
            &mut out,
            &["a,b".to_owned(), "plain".to_owned(), "q\"q".to_owned()],
        );
        assert_eq!(out, "\"a,b\",plain,\"q\"\"q\"\n");
    }

    fn fixture_columns() -> Vec<Column> {
        vec![
            Column::new("region", ColumnKind::Text, 100.0),
            Column::new("product", ColumnKind::Text, 100.0),
            Column::new("year", ColumnKind::Integer, 80.0),
            Column::new("amount", ColumnKind::Decimal, 100.0),
        ]
    }

    fn fixture_rows() -> Vec<Vec<CellValue>> {
        let r = |region: &str, product: &str, year: i64, amount: f64| {
            vec![
                Text(region.into()),
                Text(product.into()),
                Integer(year),
                Decimal(amount),
            ]
        };
        vec![
            r("Europe", "Widget", 2023, 10.0),
            r("Europe", "Widget", 2024, 20.0),
            r("Europe", "Gadget", 2023, 5.0),
            r("Asia", "Widget", 2023, 7.0),
            r("Asia", "Gadget", 2024, 3.0),
        ]
    }

    #[test]
    fn path_components_walk_root_to_leaf_with_field_metadata() {
        let cfg = two_level_config();
        let result = fixture_result(&cfg);
        let columns = fixture_columns();
        let europe = result
            .row_nodes
            .iter()
            .position(|n| n.label == "Europe")
            .unwrap();
        let widget = result.row_nodes[europe]
            .children
            .iter()
            .copied()
            .find(|&c| result.row_nodes[c].label == "Widget")
            .unwrap();
        let path = path_components(
            &result.row_nodes,
            &cfg.row_fields,
            &columns,
            "(blank)",
            widget,
        );
        assert_eq!(path.len(), 2);
        assert_eq!(path[0].field_name, "region");
        assert_eq!(path[0].label, "Europe");
        assert_eq!(path[0].field_index, 0);
        assert_eq!(path[1].field_name, "product");
        assert_eq!(path[1].label, "Widget");
        assert!(!path[1].is_blank);
        // Totals have no path.
        assert!(path_components(
            &result.row_nodes,
            &cfg.row_fields,
            &columns,
            "(blank)",
            TOTAL_KEY
        )
        .is_empty());
    }

    #[test]
    fn rows_matching_path_selects_only_driving_rows() {
        let rows = fixture_rows();
        let columns = fixture_columns();
        let formats = GridConfig::default().resolve_all(&columns);
        let base: Vec<usize> = (0..rows.len()).collect();
        // Europe × Widget → source rows 0 and 1.
        let constraints = vec![(0, "Europe".to_owned()), (1, "Widget".to_owned())];
        assert_eq!(
            rows_matching_path(&rows, &formats, "(blank)", &base, &constraints),
            vec![0, 1]
        );
        // No constraints → everything in the base set.
        assert_eq!(
            rows_matching_path(&rows, &formats, "(blank)", &base, &[]),
            base
        );
        // Constraints respect a pre-filtered base.
        assert_eq!(
            rows_matching_path(&rows, &formats, "(blank)", &[1, 2, 3], &constraints),
            vec![1]
        );
    }

    #[test]
    fn rows_matching_path_buckets_nulls_under_blank_label() {
        let mut rows = fixture_rows();
        rows.push(vec![
            CellValue::None,
            Text("Widget".into()),
            Integer(2023),
            Decimal(2.0),
        ]);
        let columns = fixture_columns();
        let formats = GridConfig::default().resolve_all(&columns);
        let base: Vec<usize> = (0..rows.len()).collect();
        let constraints = vec![(0, "(blank)".to_owned())];
        assert_eq!(
            rows_matching_path(&rows, &formats, "(blank)", &base, &constraints),
            vec![5]
        );
    }

    #[test]
    fn drill_filter_set_maps_blank_to_empty_formatted_value() {
        let set = drill_filter_set("(blank)", "(blank)");
        assert!(set.contains(""));
        assert!(set.contains("(blank)"));
        let set = drill_filter_set("Europe", "(blank)");
        assert_eq!(set, HashSet::from(["Europe".to_owned()]));
    }

    #[test]
    fn collapse_paths_that_no_longer_exist_are_ignored() {
        let cfg = two_level_config();
        let result = fixture_result(&cfg);
        let mut collapsed = HashSet::new();
        collapsed.insert(vec!["Atlantis".to_owned()]);
        collapsed.insert(vec!["Europe".to_owned(), "Gizmo".to_owned()]);
        // A path naming a leaf collapses nothing either.
        collapsed.insert(vec!["Asia".to_owned(), "Widget".to_owned()]);
        let rows = flatten_rows(&result, &collapsed, &cfg);
        assert_eq!(rows, flatten_rows(&result, &HashSet::new(), &cfg));
    }

    #[test]
    fn nested_collapse_path_targets_only_that_group() {
        let mut cfg = two_level_config();
        cfg.row_fields = vec![2, 0, 1];
        let result = fixture_result(&cfg);
        // Collapse 2023 › Europe only; 2024 › Europe stays open.
        let y2023 = result.row_roots[0];
        let label = result.row_nodes[y2023].label.clone();
        let mut collapsed = HashSet::new();
        collapsed.insert(vec![label, "Europe".to_owned()]);
        let rows = flatten_rows(&result, &collapsed, &cfg);
        let collapsed_rows: Vec<String> = rows
            .iter()
            .filter(|r| r.kind == VisibleRowKind::GroupHeader { expanded: false })
            .map(|r| node_path(&result.row_nodes, r.key).join("/"))
            .collect();
        assert_eq!(collapsed_rows.len(), 1);
        assert!(collapsed_rows[0].ends_with("/Europe"));
        let full = flatten_rows(&result, &HashSet::new(), &cfg);
        // Europe 2023 has two products (Gadget, Widget) hidden now.
        assert_eq!(rows.len(), full.len() - 2);
    }

    #[test]
    fn col_runs_merge_contiguous_groups() {
        let mut cfg = two_level_config();
        cfg.row_fields = vec![0];
        cfg.column_fields = vec![2, 1];
        cfg.show_column_subtotals = true;
        let result = fixture_result(&cfg);
        let cols = flatten_cols(&result, &HashSet::new(), &cfg);
        let runs = col_runs(&result, &cols);
        assert_eq!(runs.len(), 2);
        for (depth, level) in runs.iter().enumerate() {
            assert_eq!(level.len(), cols.len());
            for (c, run) in level.iter().enumerate() {
                assert_eq!(run.node, col_ancestor(&result, &cols, c, depth));
                assert!(run.start <= c && c < run.end);
                if run.node.is_some() {
                    for other in run.start..run.end {
                        assert_eq!(col_ancestor(&result, &cols, other, depth), run.node);
                    }
                    let before = run.start.checked_sub(1);
                    assert!(
                        before.is_none_or(|b| col_ancestor(&result, &cols, b, depth) != run.node)
                    );
                    assert!(
                        run.end == cols.len()
                            || col_ancestor(&result, &cols, run.end, depth) != run.node
                    );
                } else {
                    assert_eq!(run.end, run.start + 1);
                }
            }
        }
        // 2023 [Gadget, Widget, Total], 2024 [Gadget, Widget, Total], Grand:
        // a group's subtotal column belongs to its run at the group's depth.
        assert_eq!(
            runs[0][0],
            ColRun {
                node: runs[0][0].node,
                start: 0,
                end: 3
            }
        );
        assert_eq!(runs[1][2].node, None, "subtotal has no product-level group");
    }

    #[test]
    fn filter_test_matches_naive_formatting() {
        let rows = fixture_rows();
        let columns = fixture_columns();
        let formats = GridConfig::default().resolve_all(&columns);
        let allowed: HashSet<String> = HashSet::from(["Europe".to_owned(), "2024".to_owned()]);
        let years: HashSet<String> = HashSet::from(["2023".to_owned()]);
        let active = vec![(0, &allowed), (2, &years)];
        let mut test = FilterTest::new(&active, &formats);
        for row in &rows {
            let naive = active.iter().all(|(field, allowed)| {
                allowed.contains(&format_cell(&row[*field], &formats[*field]).0)
            });
            assert_eq!(test.passes(row), naive);
        }
        // Repeated values hit the memo and keep answering the same.
        assert_eq!(
            rows.iter().filter(|r| test.passes(r)).count(),
            rows.iter().filter(|r| test.passes(r)).count()
        );
    }

    #[test]
    fn label_text_unchanged_ignores_presentation_only() {
        let columns = fixture_columns();
        let formats = GridConfig::default().resolve_all(&columns);
        let base = formats[2].clone();
        let mut aligned = base.clone();
        aligned.number.alignment = TextAlignment::Center;
        aligned.string.alignment = TextAlignment::Center;
        aligned.number.show_negative_red = !aligned.number.show_negative_red;
        assert!(label_text_unchanged(&base, &aligned));
        let mut separated = base.clone();
        separated.number.thousands_separator = !separated.number.thousands_separator;
        assert!(!label_text_unchanged(&base, &separated));
    }

    #[test]
    fn hover_paint_key_ignores_moves_that_paint_nothing() {
        let cell = |row, col| Some(PivotHitResult::Cell { row, col });
        assert_eq!(hover_paint_key(cell(0, 0)), hover_paint_key(cell(5, 3)));
        assert_eq!(hover_paint_key(cell(0, 0)), hover_paint_key(None));
        assert_eq!(
            hover_paint_key(Some(PivotHitResult::RowHeader { row: 2 })),
            hover_paint_key(Some(PivotHitResult::None))
        );
        assert_ne!(
            hover_paint_key(Some(PivotHitResult::ColHeader { level: 1, col: 0 })),
            hover_paint_key(Some(PivotHitResult::ColHeader { level: 1, col: 1 }))
        );
        assert_ne!(
            hover_paint_key(cell(0, 0)),
            hover_paint_key(Some(PivotHitResult::Corner))
        );
    }

    fn pivot_state(cx: &gpui::TestAppContext, config: PivotConfig) -> PivotState {
        let focus = cx.update(|cx| cx.focus_handle());
        let columns = fixture_columns();
        let formats = GridConfig::default().resolve_all(&columns);
        let mut s = PivotState::new(
            columns,
            Arc::new(fixture_rows()),
            formats,
            config,
            KeyBindings::default(),
            focus,
        );
        s.bounds = Bounds {
            origin: gpui::point(px(0.0), px(0.0)),
            size: gpui::size(px(800.0), px(400.0)),
        };
        s
    }

    #[gpui::test]
    fn mouse_moves_repaint_only_when_something_visible_changes(cx: &mut gpui::TestAppContext) {
        let mut s = pivot_state(cx, two_level_config());
        let hdr = s.header_height();
        let at = |x: f32, y: f32| gpui::point(px(x), px(y));
        let cell_y = hdr + s.row_height * 1.5;
        let cell_x = s.row_header_width + 20.0;
        // Entering the data area from nowhere: nothing painted changes.
        assert!(!s.handle_mouse_move_repaints(at(cell_x, cell_y), false));
        // Cell to cell: still nothing.
        assert!(!s.handle_mouse_move_repaints(
            at(cell_x + s.value_col_width, cell_y + s.row_height),
            false
        ));
        // Onto a sortable header: the hover hint appears.
        assert!(s.handle_mouse_move_repaints(at(cell_x, hdr - 4.0), false));
        assert!(!s.handle_mouse_move_repaints(at(cell_x + 2.0, hdr - 4.0), false));
        // Back to a cell: the hint goes away.
        assert!(s.handle_mouse_move_repaints(at(cell_x, cell_y), false));
        // A drag-selection repaints as the rectangle grows.
        s.handle_mouse_down(at(cell_x, cell_y), false);
        assert!(s.handle_mouse_move_repaints(at(cell_x, cell_y + s.row_height), true));
        assert!(s.handle_mouse_up_repaints());
        assert!(!s.handle_mouse_up_repaints());
    }

    #[gpui::test]
    fn built_in_menu_skips_the_source_row_scan(cx: &mut gpui::TestAppContext) {
        struct Provider;
        impl crate::pivot::context_menu::PivotContextMenuProvider for Provider {
            fn menu_items(&self, request: &PivotContextMenuRequest) -> Vec<PivotMenuItem> {
                vec![PivotMenuItem::action(
                    "count",
                    request.source_row_count().to_string(),
                )]
            }
        }
        let mut s = pivot_state(cx, two_level_config());
        let hit = PivotHitResult::Cell { row: 0, col: 0 };
        let anchor = gpui::point(px(0.0), px(0.0));
        s.open_context_menu(hit, anchor);
        let menu = s.menu.as_ref().unwrap();
        assert!(menu.request.source_row_indices.is_empty());
        assert!(
            !menu.drill.is_empty(),
            "drill-through still works by filters"
        );

        s.set_context_menu_provider(Provider);
        s.open_context_menu(hit, anchor);
        let menu = s.menu.as_ref().unwrap();
        // Row 0 is the Asia group header (all columns): Asia's 2023 rows.
        let expected = s.source_rows_for(menu.keys.0, menu.keys.1);
        assert!(!expected.is_empty());
        assert_eq!(menu.request.source_row_indices, expected);
    }
}
