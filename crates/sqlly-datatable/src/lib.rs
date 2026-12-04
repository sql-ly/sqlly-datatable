//! Configurable virtualized data grid for the [GPUI] toolkit.
//!
//! `sqlly-datatable` provides a self-contained `Entity<GridState>` widget that
//! you can drop into a GPUI application. It supports:
//!
//! * Virtualized rendering for large datasets.
//! * Cell, row, column and rectangular drag selection.
//! * Sorting on column headers, with a cycle through ascending, descending,
//!   and unsorted.
//! * Per-column filtering via a rich filter panel (operator predicates,
//!   value checklist, search) opened from the built-in context menu.
//! * Expandable row sections created by grouping on any column from its
//!   built-in context menu or through [`GridState::set_grouped_column`].
//! * Configurable column resizing, mouse-driven scrollbars, and edge-scroll
//!   during drag selection.
//! * Clipboard copy of any selection (with or without headers).
//! * Frozen leading columns, hide/reorder of display columns, and optional
//!   per-source-row background fills ([`GridState::set_frozen_columns`],
//!   [`GridState::set_column_order`], [`GridState::set_row_backgrounds`]).
//! * Grid-wide value search ([`grid::search`]): a case-insensitive find across
//!   every column of the visible rows, with amber match highlighting, a focused
//!   match, and next/previous navigation. The host supplies the find-bar UI and
//!   drives it via [`GridState::set_search_query`], [`GridState::search_next`],
//!   and [`GridState::search_prev`].
//! * Conditional formatting ([`config::GridConfig::conditional_rules`]):
//!   per-cell rule styling (colors, bold), color scales, and data bars,
//!   declared per column by name — see the [`mod@conditional`] module.
//! * A restrained native motion layer: transient surfaces (context menus,
//!   filter panels, popovers, dialogs, the busy scrim, the pivot drag ghost)
//!   fade in on appear, while the data surface stays instant. On by default;
//!   set [`config::GridConfig::animations`] to `false` to honor a system
//!   reduce-motion preference.
//! * An optional **pivot tab** ([`SqllyDataTableBuilder::pivot`]): a
//!   cross-tabulation view with a drag-and-drop field sidebar (rows /
//!   columns / values / filters), count/sum/avg/min/max/first aggregation,
//!   expandable row and column groups, subtotals and grand totals, sorting
//!   on labels or values, source-value filters, and CSV export. The pivot
//!   reads a shared snapshot of the grid's rows and never mutates them;
//!   switching tabs preserves both views' state. Configure it
//!   programmatically via [`pivot::PivotConfig`] and read the live layout
//!   back from [`pivot::PivotState::config`]. Pivot row height and column
//!   width can be initialized on the builder, resized in the view, and read
//!   or updated through [`pivot::PivotState`]. Right-clicks surface to a
//!   [`pivot::PivotContextMenuProvider`] with full context (grouping paths,
//!   aggregated value, driving source rows), and double-clicking any value
//!   cell drills through: the flat grid is filtered to exactly the rows
//!   behind that cell and brought to the front.
//! * Embedding a single view with no chrome: [`SidebarMode::Hidden`] drops
//!   the pivot or chart control panel,
//!   [`SqllyDataTableBuilder::available_tabs`],
//!   [`SqllyDataTableBuilder::tab_bar`], and
//!   [`SqllyDataTableBuilder::tab_switching`] choose the views, hide the tab
//!   bar, and lock the user to one view, and [`GridChrome`] turns off the
//!   decorative extras. Notes that say the data is partial, capped,
//!   summarized, filtered, or stale always draw (see [`grid::chrome`]).
//!
//! The crate is intentionally GPUI-only on the UI side; the pure formatter in
//! [`mod@format`] is usable in any context (export pipelines, server-side preview,
//! etc.). All formatting is configurable per column by composing the
//! [`config::GridConfig`] defaults with [`config::ColumnOverride`] entries.
//!
//! # Quick start
//!
//! ```no_run
//! use gpui::App;
//! use sqlly_datatable::{
//!     CellValue, Column, ColumnKind, GridConfig, GridData, SqllyDataTable,
//! };
//!
//! // Inside your `gpui::Application::new().run(...)` closure (see the
//! // sample app for a full bootstrap):
//! fn setup(cx: &mut App) {
//!     sqlly_datatable::init(cx);
//!
//!     let data = GridData::new(
//!         vec![Column { name: "id".into(), kind: ColumnKind::Integer, width: 80.0 }],
//!         vec![vec![CellValue::Integer(1)], vec![CellValue::Integer(2)]],
//!     ).expect("rectangular data");
//!     let _view = SqllyDataTable::builder(data)
//!         .config(GridConfig::default())
//!         .build(cx);
//! }
//! ```
//!
//! See `crates/sqlly-datatable-sample` for a runnable demo.
//!
//! [GPUI]: https://www.gpui.rs

// `missing_docs` is intentionally not enabled at the crate level. The public
// surfaces documented here are stable; private internals will get docs as the
// `grid::` modules mature. Run clippy with
// `#![warn(missing_docs)]` in scope when cleaning up a module.

pub mod chart;
pub mod conditional;
pub mod config;
pub mod data;
pub mod decimal;
pub mod filter;
pub mod font;
pub mod format;
mod fxhash;
pub mod grid;
pub mod localization;
mod par;
pub mod pivot;
pub mod source;
pub mod text_style;
pub mod tooltip;

// Re-exported so hosts can call `gpui_component` APIs (theme switching,
// `Root`, other widgets) against the exact version this crate links,
// guaranteeing type identity for globals like `gpui_component::Theme`.
pub use gpui_component;
// Re-exported so hosts can install the lucide icon SVGs this crate's chrome
// renders (chevrons, close buttons, panel toggles, checkmarks):
//
// ```no_run
// gpui::Application::new().with_assets(sqlly_datatable::gpui_kit_assets::Assets)
// # ;
// ```
//
// Without an asset source providing `icons/*.svg`, those icons render empty
// (with an error logged per icon).
pub use gpui_kit_assets;

pub use chart::{
    chart_svg, ChartAggregate, ChartCanvas, ChartConfig, ChartError, ChartKind, ChartOrder,
    ChartSaveConfigHandler, ChartSidebar, ChartState, DEFAULT_CHART_SIDEBAR_WIDTH, MAX_CATEGORIES,
    MAX_SERIES, MAX_SOURCE_ROWS, SVG_EXPORT_HEIGHT, SVG_EXPORT_WIDTH,
};
pub use conditional::{
    CellEffect, ColumnConditionals, ConditionalCondition, ConditionalKind, ConditionalRule,
    ConditionalStyle, ResolvedConditionals, RgbaColor,
};
pub use config::{
    BooleanFormat, ColumnOverride, DateFormat, GridConfig, KeyBinding, KeyBindings, LabelMode,
    MetricLabel, MetricReduction, NullFormat, NumberFormat, RelativeDateFormat, RelativeUnit,
    ReplacementRule, ReplacementTiming, ResolvedColumnFormat, StringFormat, TextAlignment,
    TextCase, TruncationBehavior,
};
pub use data::{
    compare_cells, sample_data, CellValue, Column, ColumnKind, GridData, GridDataError,
};
pub use decimal::ExactDecimal;
pub use filter::{ColumnFilter, CompiledFilter, FilterPredicate, FilterScratch, NumberOp, TextOp};
pub use font::{grid_font_family, set_grid_font_family};
pub use grid::{
    BusyState, ColumnContext, ContextMenu, ContextMenuItem, ContextMenuProvider,
    ContextMenuRequest, ContextMenuSelection, ContextMenuTarget, FilterPanel, GridChrome,
    GridState, GridTab, GridTheme, GridThemePair, HitResult, MenuAction, MenuItem,
    PivotSidebarPosition, ReferenceHighlights, RowAction, RowGroup, RowWindow, ScrollbarAxis,
    SelectedCellContext, SelectedRowContext, Selection, SidebarMode, SortDirection, SqllyDataTable,
    SqllyDataTableBuilder,
};
pub use source::{
    RowSource, RowSourceDrill, RowSourceDrillClearHandler, RowSourceDrillHandler, RowSourceError,
    RowSourceReady,
};
pub use text_style::{CellStyler, CellTextStyler, TextSpan};
pub use tooltip::{set_tooltip_show_delay, tooltip_show_delay};

pub use pivot::{
    AggregationFn, PivotCellContext, PivotConfig, PivotContextMenuProvider,
    PivotContextMenuRequest, PivotFormatDialog, PivotGrid, PivotMenuItem, PivotMenuTarget,
    PivotPathComponent, PivotResult, PivotSaveConfigHandler, PivotSidebar, PivotSortKey,
    PivotState, PivotZone, DEFAULT_PIVOT_COLUMN_WIDTH, DEFAULT_PIVOT_ROW_HEIGHT,
    DEFAULT_PIVOT_SIDEBAR_WIDTH, MIN_PIVOT_COLUMN_WIDTH, MIN_PIVOT_ROW_HEADER_WIDTH,
    MIN_PIVOT_ROW_HEIGHT,
};

/// Initialize the toolkit state this crate's widgets depend on. Call once at
/// application startup, before opening any window that hosts a
/// [`SqllyDataTable`]:
///
/// ```no_run
/// fn setup(cx: &mut gpui::App) {
///     sqlly_datatable::init(cx);
///     // ... open windows ...
/// }
/// ```
///
/// This currently forwards to [`gpui_component::init`], which installs the
/// global [`gpui_component::Theme`] used by the embedded `gpui-component`
/// widgets (for example the pivot sidebar's resizable divider). Skipping it
/// panics on first render of those widgets. Hosts that already call
/// `gpui_component::init` themselves do not need to call this again.
pub fn init(cx: &mut gpui::App) {
    gpui_component::init(cx);
}
