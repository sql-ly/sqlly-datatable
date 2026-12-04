//! The `SqllyDataTable` GPUI widget and its builder. Owns one
//! `Entity<GridState>` and wires GPUI's mouse / keyboard / scroll events to
//! its methods. A bunch of `state.clone()` clones exist because each closure
//! needs its own owned reference to the GPUI entity handle.

use crate::chart::config::ChartConfig;
use crate::chart::sidebar::ChartSidebar;
use crate::chart::state::{ChartSaveConfigHandler, ChartState};
use crate::chart::widget::{ChartCanvas, DEFAULT_CHART_SIDEBAR_WIDTH};
use crate::config::GridConfig;
use crate::data::{CellValue, Column, GridData};
use crate::filter::{ColumnFilter, FilterPredicate};
use crate::grid::chrome::{GridChrome, SidebarMode};
use crate::grid::context_menu::{ContextMenuProvider, ContextMenuProviderHandle};
use crate::grid::paint::{build_grid_frame, paint_status_bar, GridFrame, StatusBarData};
use crate::grid::selection::Selection;
use crate::grid::state::state_inner;
use crate::grid::state::{FilterInput, GridState, EDGE_SCROLL_TICK_MS};
use crate::grid::theme::{GridTheme, GridThemePair};
use crate::grid::{menu, HitResult, MenuItem, SortDirection};
use crate::pivot::config::PivotConfig;
use crate::pivot::context_menu::{PivotContextMenuProvider, PivotContextMenuProviderHandle};
use crate::pivot::sidebar::PivotSidebar;
use crate::pivot::state::{
    PivotSaveConfigHandler, PivotState, DEFAULT_PIVOT_COLUMN_WIDTH, DEFAULT_PIVOT_ROW_HEIGHT,
    DEFAULT_PIVOT_SIDEBAR_WIDTH,
};
use crate::pivot::widget::PivotGrid;
use crate::source::{RowSource, RowSourceDrillClearHandler, RowSourceDrillHandler};

use gpui::prelude::FluentBuilder;
use gpui::{
    anchored, canvas, deferred, div, point, pulsating_between, px, relative, Anchor, Animation,
    AnimationExt, App, AppContext, Context, Div, Entity, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Render, ScrollEvent, StatefulInteractiveElement, Styled, Window,
};
use gpui_component::resizable::{h_resizable, resizable_panel, ResizableState};
use gpui_component::{Icon, IconName};
use std::rc::Rc;
use std::sync::Arc;

/// The grid's rows as shared with the pivot and chart tabs.
type SharedRows = Arc<Vec<Vec<CellValue>>>;

mod builder;
mod overlays;

pub use builder::SqllyDataTableBuilder;
use builder::{build_chart_parts, build_pivot_parts};
use overlays::{
    render_busy_overlay, render_context_menu_overlay, render_filter_panel_overlay,
    render_header_tooltip_overlay,
};

/// Draw order for the context-menu overlay. Deliberately far above any
/// ordinary application UI so the menu — and, crucially, its event hitbox —
/// sits on top of everything, even content painted outside the grid widget's
/// own layout bounds (e.g. a host header above the grid). Deferred draws
/// register their hitbox in a later pass, so this also fixes hover/click
/// routing for menu items that visually overflow the grid area.
const CONTEXT_MENU_PRIORITY: usize = 1_000_000;
const MIN_PIVOT_SIDEBAR_WIDTH: f32 = 180.0;
const MAX_PIVOT_SIDEBAR_WIDTH: f32 = 480.0;

/// Which view of the data is active when the pivot and/or chart tabs are
/// enabled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GridTab {
    /// The flat data grid.
    #[default]
    Grid,
    /// The pivot view (accordion controls + pivot grid).
    Pivot,
    /// The chart view (configuration sidebar + canvas plot).
    Chart,
}

/// A per-row action surfaced as an always-visible icon button in the
/// row-number gutter. Registered on
/// [`SqllyDataTableBuilder::row_actions`]; the grid paints the matching
/// vector icon (an eye for `View`, a pencil for `Edit`) and reports a
/// left-click on it to the host handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowAction {
    /// The "view this row" affordance (eye icon). Always painted when row
    /// actions are enabled.
    View,
    /// The "edit this row" affordance (pencil icon). Painted only when the
    /// grid was told it is editable (`edit_enabled = true`).
    Edit,
}

/// Stored row-actions registration: the editable flag plus the host callback.
/// Kept as an `Rc<dyn Fn>` (mirroring the pivot save-config handler) so the
/// widget's left-mouse closure can cheaply clone the handler out of state and
/// invoke it with a live `Window` / `App` after the state borrow is released.
#[derive(Clone)]
pub(crate) struct RowActionsHandle {
    /// Whether the grid is editable. When `false`, the Edit icon is neither
    /// painted nor hit-tested — only View is offered.
    pub(crate) edit_enabled: bool,
    #[allow(clippy::type_complexity)]
    pub(crate) handler: Rc<dyn Fn(RowAction, usize, &mut Window, &mut App)>,
}

/// Stored context-menu visibility registration: a host callback invoked with
/// `true` when the grid's right-click menu appears and `false` when it goes
/// away. Kept as an `Rc<dyn Fn>` so the widget's render can clone it out of
/// state and call it once the state borrow is released.
///
/// The grid clears `context_menu` from a dozen places (escape, a menu action,
/// a click elsewhere, opening the filter panel), so rather than notify from
/// each one the widget watches the field and reports edges. That also means a
/// host can never miss a close.
#[derive(Clone)]
pub(crate) struct ContextMenuVisibilityHandler(
    #[allow(clippy::type_complexity)] Rc<dyn Fn(bool, &mut App)>,
);

impl ContextMenuVisibilityHandler {
    fn call(&self, visible: bool, cx: &mut App) {
        (self.0)(visible, cx);
    }
}

impl std::fmt::Debug for ContextMenuVisibilityHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContextMenuVisibilityHandler")
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for RowActionsHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RowActionsHandle")
            .field("edit_enabled", &self.edit_enabled)
            .finish_non_exhaustive()
    }
}

/// Side of the pivot grid where the control panel is rendered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PivotSidebarPosition {
    /// Render the controls before the pivot grid.
    #[default]
    Left,
    /// Render the controls after the pivot grid.
    Right,
}

/// The entities backing the pivot tab. Created when pivoting is enabled.
pub(crate) struct PivotParts {
    pub(crate) state: Entity<PivotState>,
    grid: Entity<PivotGrid>,
    sidebar: Entity<PivotSidebar>,
}

/// The entities backing the chart tab. Created when charting is enabled.
pub(crate) struct ChartParts {
    pub(crate) state: Entity<ChartState>,
    canvas: Entity<ChartCanvas>,
    sidebar: Entity<ChartSidebar>,
}

/// Top-level GPUI widget.
pub struct SqllyDataTable {
    pub state: Entity<GridState>,
    /// Present when the pivot tab is enabled (via
    /// [`SqllyDataTableBuilder::pivot`] or [`SqllyDataTable::enable_pivot`]).
    pub(crate) pivot: Option<PivotParts>,
    /// The active tab. Only meaningful while the pivot tab is enabled.
    active_tab: GridTab,
    /// Prevents opening the pivot while a host is still loading its source
    /// rows. The tab remains visible and may display `pivot_status`.
    pivot_locked: bool,
    pivot_status: Option<String>,
    pivot_sidebar_position: PivotSidebarPosition,
    pivot_sidebar_mode: SidebarMode,
    pivot_sidebar_width: f32,
    /// Split state owned by `gpui-component`'s resizable panel group. Created
    /// lazily on the first pivot render; dropped (and thus re-seeded from
    /// `pivot_sidebar_width`) when the sidebar switches sides, because panel
    /// sizes in the group state are positional.
    pivot_sidebar_resize: Option<Entity<ResizableState>>,
    /// Set when `set_pivot_sidebar_width` is called so the next render pushes
    /// the programmatic width into the resizable group state (which is
    /// otherwise authoritative once the user has dragged the divider).
    pivot_sidebar_width_dirty: bool,
    /// Human-readable description of the column filters applied by the most
    /// recent pivot drill-through (e.g. `region = East, txn_type = Sale`).
    /// While set, the Grid tab shows a banner naming the filter with a
    /// one-click clear; cleared by [`SqllyDataTable::clear_drill_filter`] or
    /// replaced by the next drill.
    drill_filter: Option<String>,
    /// Present when the chart tab is enabled (via
    /// [`SqllyDataTableBuilder::chart`] or [`SqllyDataTable::enable_chart`]).
    pub(crate) chart: Option<ChartParts>,
    /// Prevents opening the chart while a host is still loading its source
    /// rows. The tab remains visible and may display `chart_status`.
    chart_locked: bool,
    chart_status: Option<String>,
    chart_sidebar_position: PivotSidebarPosition,
    chart_sidebar_mode: SidebarMode,
    chart_sidebar_width: f32,
    /// Split state for the chart sidebar's resizable panel group; created
    /// lazily on the first chart render and re-seeded on a side switch (see
    /// [`Self::pivot_sidebar_resize`] for why).
    chart_sidebar_resize: Option<Entity<ResizableState>>,
    /// Set when `set_chart_sidebar_width` is called so the next render pushes
    /// the programmatic width into the resizable group state.
    chart_sidebar_width_dirty: bool,
    /// When `true`, the grid swaps between the built-in light/dark
    /// [`GridTheme`] palettes to follow the OS window appearance. Disabled
    /// automatically when the caller supplies an explicit theme override.
    follow_system_appearance: bool,
    /// Retained appearance-observer subscription. Registered lazily on the
    /// first render (that is where a `Window` is available); dropping it would
    /// unregister the observer, so it is stored for the widget's lifetime.
    appearance_subscription: Option<gpui::Subscription>,
    /// The complete result behind a windowed grid, read by the pivot and
    /// chart instead of the resident rows (see [`Self::set_row_source`]).
    row_source: Option<Arc<dyn RowSource>>,
    /// Host that turns pivot/chart drills over the row source into a
    /// filtered view (see [`Self::set_row_source_drill_handler`]).
    row_source_drill_handler: Option<RowSourceDrillHandler>,
    /// Set while the drill banner belongs to the host: Clear calls this
    /// instead of resetting the grid's own filters.
    drill_clear_handler: Option<RowSourceDrillClearHandler>,
    /// The views the host offers (see [`Self::set_available_tabs`]);
    /// `None` offers every configured view.
    available_tabs: Option<Vec<GridTab>>,
    /// Whether the tab bar is drawn (see [`Self::set_tab_bar_visible`]).
    tab_bar_visible: bool,
    /// Whether the user may change the active view (see
    /// [`Self::set_tab_switching`]).
    tab_switching: bool,
    /// Decorative chrome toggles (see [`Self::set_chrome`]).
    chrome: GridChrome,
}

impl SqllyDataTable {
    /// Wrap an existing `Entity<GridState>`.
    #[must_use]
    pub fn new(state: Entity<GridState>) -> Self {
        Self {
            state,
            pivot: None,
            active_tab: GridTab::Grid,
            pivot_locked: false,
            pivot_status: None,
            pivot_sidebar_position: PivotSidebarPosition::Left,
            pivot_sidebar_mode: SidebarMode::Expanded,
            pivot_sidebar_width: DEFAULT_PIVOT_SIDEBAR_WIDTH,
            pivot_sidebar_resize: None,
            pivot_sidebar_width_dirty: false,
            drill_filter: None,
            chart: None,
            chart_locked: false,
            chart_status: None,
            chart_sidebar_position: PivotSidebarPosition::Left,
            chart_sidebar_mode: SidebarMode::Expanded,
            chart_sidebar_width: DEFAULT_CHART_SIDEBAR_WIDTH,
            chart_sidebar_resize: None,
            chart_sidebar_width_dirty: false,
            follow_system_appearance: true,
            appearance_subscription: None,
            row_source: None,
            row_source_drill_handler: None,
            drill_clear_handler: None,
            available_tabs: None,
            tab_bar_visible: true,
            tab_switching: true,
            chrome: GridChrome::full(),
        }
    }

    /// Construct from `GridData` using the default [`GridConfig`].
    #[must_use]
    pub fn builder(data: GridData) -> SqllyDataTableBuilder {
        SqllyDataTableBuilder {
            data,
            config: GridConfig::default(),
            context_menu_provider: None,
            row_actions: None,
            context_menu_visibility: None,
            theme: None,
            theme_family: None,
            debug_bar: false,
            grouped_column: None,
            pivot: None,
            pivot_context_menu_provider: None,
            pivot_save_config_handler: None,
            chart: None,
            chart_save_config_handler: None,
            chart_sidebar_position: PivotSidebarPosition::Left,
            chart_sidebar_mode: SidebarMode::Expanded,
            chart_sidebar_width: DEFAULT_CHART_SIDEBAR_WIDTH,
            pivot_sidebar_position: PivotSidebarPosition::Left,
            pivot_sidebar_mode: SidebarMode::Expanded,
            pivot_sidebar_width: DEFAULT_PIVOT_SIDEBAR_WIDTH,
            pivot_row_height: DEFAULT_PIVOT_ROW_HEIGHT,
            pivot_column_width: DEFAULT_PIVOT_COLUMN_WIDTH,
            frozen_columns: 0,
            available_tabs: None,
            tab_bar_visible: true,
            tab_switching: true,
            chrome: GridChrome::full(),
        }
    }

    /// The pivot state entity, when the pivot tab is enabled. Read it for the
    /// current [`PivotConfig`], row height, or column width; update it to
    /// reconfigure the pivot programmatically.
    #[must_use]
    pub fn pivot_state(&self) -> Option<&Entity<PivotState>> {
        self.pivot.as_ref().map(|p| &p.state)
    }

    /// The chart state entity, when the chart tab is enabled. Read it for the
    /// current [`ChartConfig`]; update it (via [`ChartState::set_config`]) to
    /// reconfigure the chart programmatically.
    #[must_use]
    pub fn chart_state(&self) -> Option<&Entity<ChartState>> {
        self.chart.as_ref().map(|p| &p.state)
    }

    /// The currently active tab.
    #[must_use]
    pub fn active_tab(&self) -> GridTab {
        self.active_tab
    }

    /// Swap the light/dark theme family at runtime while keeping automatic
    /// OS light/dark following. The pair's variant matching the current
    /// window appearance is applied immediately; subsequent appearance
    /// changes resolve against the new family. Re-enables appearance
    /// following if it was disabled by an explicit
    /// [`SqllyDataTableBuilder::theme`] override.
    pub fn set_theme_family(
        &mut self,
        family: GridThemePair,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.follow_system_appearance = true;
        let appearance = window.appearance();
        self.state.update(cx, |s, cx| {
            s.theme = family.for_appearance(appearance);
            s.theme_family = family;
            cx.notify();
        });
        cx.notify();
    }

    /// Whether the visible pivot tab currently rejects activation.
    #[must_use]
    pub fn pivot_locked(&self) -> bool {
        self.pivot_locked
    }

    /// Whether the visible chart tab currently rejects activation.
    #[must_use]
    pub fn chart_locked(&self) -> bool {
        self.chart_locked
    }

    /// Side of the pivot grid where the control panel is rendered.
    #[must_use]
    pub fn pivot_sidebar_position(&self) -> PivotSidebarPosition {
        self.pivot_sidebar_position
    }

    /// Move the pivot control panel to the left or right of the pivot grid.
    pub fn set_pivot_sidebar_position(&mut self, position: PivotSidebarPosition) {
        if self.pivot_sidebar_position != position {
            // Panel sizes in the resizable group state are positional, so a
            // side switch must re-seed the group from `pivot_sidebar_width`.
            self.pivot_sidebar_resize = None;
        }
        self.pivot_sidebar_position = position;
    }

    /// Whether the pivot control panel is not fully showing: `true` while
    /// it is collapsed into its rail and also while it is
    /// [`SidebarMode::Hidden`]. Read [`Self::pivot_sidebar_mode`] to tell
    /// the two apart.
    #[must_use]
    pub fn pivot_sidebar_collapsed(&self) -> bool {
        self.pivot_sidebar_mode.is_collapsed()
    }

    /// Collapse (`true`) or expand (`false`) the pivot control panel. This
    /// sets [`SidebarMode::Collapsed`] or [`SidebarMode::Expanded`], so it
    /// also brings back a hidden panel.
    pub fn set_pivot_sidebar_collapsed(&mut self, collapsed: bool) {
        self.pivot_sidebar_mode = SidebarMode::from_collapsed(collapsed);
    }

    /// How the pivot control panel is shown.
    #[must_use]
    pub fn pivot_sidebar_mode(&self) -> SidebarMode {
        self.pivot_sidebar_mode
    }

    /// Expand, collapse or hide the pivot control panel. While
    /// [`SidebarMode::Hidden`] the pivot grid takes the full width and no
    /// rail or toggle is drawn, so the user cannot bring the panel back.
    pub fn set_pivot_sidebar_mode(&mut self, mode: SidebarMode) {
        self.pivot_sidebar_mode = mode;
    }

    /// The collapse strip and rail's click: a no-op while the host has the
    /// panel hidden, so a stray click can never resurrect it.
    fn ui_set_pivot_sidebar_collapsed(&mut self, collapsed: bool) {
        if self.pivot_sidebar_mode != SidebarMode::Hidden {
            self.pivot_sidebar_mode = SidebarMode::from_collapsed(collapsed);
        }
    }

    /// Current width of the expanded pivot control panel, in pixels.
    #[must_use]
    pub fn pivot_sidebar_width(&self) -> f32 {
        self.pivot_sidebar_width
    }

    /// Resize the pivot control panel, clamped to its supported range.
    pub fn set_pivot_sidebar_width(&mut self, width: f32) {
        self.pivot_sidebar_width = width.clamp(MIN_PIVOT_SIDEBAR_WIDTH, MAX_PIVOT_SIDEBAR_WIDTH);
        self.pivot_sidebar_width_dirty = true;
    }

    /// Human-readable description of the column filters applied by the most
    /// recent pivot drill-through, while they are still marked as such. The
    /// Grid tab shows this in a banner with a one-click clear.
    #[must_use]
    pub fn drill_filter(&self) -> Option<&str> {
        self.drill_filter.as_deref()
    }

    /// Clear the filters applied by a pivot drill-through: every column
    /// filter is reset and the Grid tab's drill banner is dismissed.
    pub fn clear_drill_filter(&mut self, cx: &mut Context<Self>) {
        if self.drill_filter.take().is_none() {
            return;
        }
        // A host-shown banner: the host owns the filtered view and puts the
        // full result back. Deferred so it may update this grid.
        if let Some(handler) = self.drill_clear_handler.take() {
            cx.defer(move |cx| handler(cx));
            cx.notify();
            return;
        }
        self.state.update(cx, |g, cx| {
            for filter in &mut g.filters {
                *filter = ColumnFilter::default();
            }
            g.recompute();
            cx.notify();
        });
        cx.notify();
    }

    /// Lock or unlock the pivot tab while keeping it visible. `status` is
    /// rendered beside the Pivot title while locked, for example `Loading`.
    /// Locking an active pivot returns immediately to the flat grid so a host
    /// can continue streaming rows without recomputing the pivot snapshot.
    ///
    /// When the Rows view is not offered (see [`Self::set_available_tabs`])
    /// there is no grid to return to: a locked active pivot stays on screen
    /// with `status` floated over it and stops following the grid's rows
    /// until it is unlocked.
    pub fn set_pivot_locked(&mut self, locked: bool, status: Option<String>) {
        self.pivot_locked = locked;
        self.pivot_status = locked.then_some(status).flatten();
        if locked && self.tab_allowed(GridTab::Grid) {
            self.active_tab = GridTab::Grid;
        }
    }

    /// Lock or unlock the chart tab while keeping it visible. `status` is
    /// rendered beside the Chart title while locked, for example `Loading`.
    /// Locking an active chart returns immediately to the flat grid so a host
    /// can continue streaming rows.
    ///
    /// Without the Rows view a locked active chart stays on screen, as
    /// [`Self::set_pivot_locked`] describes.
    pub fn set_chart_locked(&mut self, locked: bool, status: Option<String>) {
        self.chart_locked = locked;
        self.chart_status = locked.then_some(status).flatten();
        if locked && self.tab_allowed(GridTab::Grid) {
            self.active_tab = GridTab::Grid;
        }
    }

    /// Switch between the flat grid and the pivot view. Switching to the
    /// pivot re-syncs its source snapshot if the grid's data changed (e.g.
    /// rows were appended). No-op when the pivot tab is not enabled and
    /// `Pivot` is requested, when the requested tab is locked, and when it
    /// is not among [`Self::available_tabs`].
    ///
    /// This is the host's switch and works with
    /// [`Self::set_tab_switching`] off; only the user is held to the
    /// current view.
    pub fn set_active_tab(&mut self, tab: GridTab, cx: &mut App) {
        if !self.tab_allowed(tab) {
            return;
        }
        if tab == GridTab::Pivot {
            if self.pivot.is_none() || self.pivot_locked {
                return;
            }
            self.sync_pivot_source_with(true, cx);
        }
        if tab == GridTab::Chart {
            if self.chart.is_none() || self.chart_locked {
                return;
            }
            self.sync_chart_source_with(true, cx);
        }
        self.active_tab = tab;
    }

    /// Enable the pivot tab at runtime with the given configuration. If
    /// already enabled, the existing pivot state is reconfigured instead
    /// (collapse/sort/filter state is preserved).
    pub fn enable_pivot(&mut self, config: PivotConfig, cx: &mut App) {
        if self.pivot.is_some() {
            // The pivot may not hold the rows yet (see `build_pivot_parts`).
            self.sync_pivot_source(cx);
        }
        if let Some(parts) = &self.pivot {
            parts.state.update(cx, |s, cx| {
                s.config = config;
                s.recompute();
                cx.notify();
            });
            return;
        }
        self.pivot = Some(build_pivot_parts(
            &self.state,
            config,
            None,
            None,
            DEFAULT_PIVOT_ROW_HEIGHT,
            DEFAULT_PIVOT_COLUMN_WIDTH,
            cx,
        ));
        self.push_row_source_into_tabs(cx);
        self.ensure_active_tab_offered();
    }

    /// Remove the pivot tab and return to the flat grid (or, when the Rows
    /// view is not offered, to the chart if it is).
    pub fn disable_pivot(&mut self) {
        self.pivot = None;
        self.active_tab = GridTab::Grid;
        self.ensure_active_tab_offered();
    }

    /// Register (or replace) the pivot's right-click menu provider at
    /// runtime. No-op when the pivot tab is not enabled — enable it first
    /// (or register via
    /// [`SqllyDataTableBuilder::pivot_context_menu_provider`]).
    pub fn set_pivot_context_menu_provider(
        &mut self,
        provider: impl PivotContextMenuProvider + 'static,
        cx: &mut App,
    ) {
        if let Some(parts) = &self.pivot {
            parts.state.update(cx, |s, _cx| {
                s.set_context_menu_provider(provider);
            });
        }
    }

    /// Register (or replace) the pivot's save-configuration action at
    /// runtime. While registered, the pivot controls sidebar shows a save
    /// button next to the Layout section that invokes `handler` with the
    /// live [`PivotConfig`]. No-op when the pivot tab is not enabled — enable
    /// it first (or register via
    /// [`SqllyDataTableBuilder::pivot_save_config`]).
    pub fn set_pivot_save_config(
        &mut self,
        handler: impl Fn(&PivotConfig, &mut App) + 'static,
        cx: &mut App,
    ) {
        if let Some(parts) = &self.pivot {
            parts.state.update(cx, |s, cx| {
                s.on_save_config(handler);
                cx.notify();
            });
        }
    }

    /// Remove the pivot's save-configuration action; the sidebar's save
    /// button disappears. No-op when the pivot tab is not enabled.
    pub fn clear_pivot_save_config(&mut self, cx: &mut App) {
        if let Some(parts) = &self.pivot {
            parts.state.update(cx, |s, cx| {
                s.clear_save_config_handler();
                cx.notify();
            });
        }
    }

    /// Push the grid's current data snapshot into the pivot state when it
    /// changed (O(1) compare via Arc identity). Runs on render; call it
    /// before reading the pivot of a grid whose Pivot tab may never have
    /// been shown (an export, for one).
    pub fn sync_pivot_source(&self, cx: &mut App) {
        self.sync_pivot_source_with(false, cx);
    }

    /// [`Self::sync_pivot_source`]; `background` lets a large source pivot
    /// off the UI thread (used while the Pivot tab is on screen).
    fn sync_pivot_source_with(&self, background: bool, cx: &mut App) {
        let Some(parts) = &self.pivot else {
            return;
        };
        // A row source is the whole result; the resident rows are a window.
        if self.row_source.is_some() {
            return;
        }
        let current = Arc::clone(&parts.state.read(cx).source_rows);
        let Some((columns, rows)) = self.current_rows_snapshot(&current, cx) else {
            return;
        };
        parts.state.update(cx, |ps, cx| {
            if ps.source_differs(&rows) {
                if background {
                    ps.set_source_in_background(columns, rows);
                } else {
                    ps.set_source(columns, rows);
                }
                cx.notify();
            }
        });
    }

    /// The grid's columns and shared row snapshot, or `None` when `current`
    /// (what a tab already holds) is still up to date — the common case,
    /// answered without touching the rows.
    fn current_rows_snapshot(
        &self,
        current: &SharedRows,
        cx: &mut App,
    ) -> Option<(Vec<Column>, SharedRows)> {
        if !self.state.read(cx).rows_snapshot_differs(current) {
            return None;
        }
        Some(
            self.state
                .update(cx, |s, _| (s.data.columns.clone(), s.rows_snapshot())),
        )
    }

    /// Give the pivot and chart tabs the complete result behind a windowed
    /// grid. While a source is set, both read it on the background executor
    /// (with a progress label) every time their layout changes, keeping only
    /// running totals in memory, instead of using the grid's resident rows
    /// — which, in windowed-row mode, are just the rows near the viewport.
    /// `None` returns both to the grid's own rows. Setting the source that
    /// is already installed does nothing, so hosts may call this freely.
    ///
    /// The source's rows must match the grid's columns. Drill-through and
    /// click-to-navigate are unavailable while a source is set.
    pub fn set_row_source(&mut self, source: Option<Arc<dyn RowSource>>, cx: &mut App) {
        let unchanged = match (&self.row_source, &source) {
            (Some(current), Some(next)) => Arc::ptr_eq(current, next),
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            return;
        }
        let returning = source.is_none();
        self.row_source = source;
        self.push_row_source_into_tabs(cx);
        if returning {
            let (columns, rows) = self
                .state
                .update(cx, |s, _| (s.data.columns.clone(), s.rows_snapshot()));
            if let Some(parts) = &self.pivot {
                let (columns, rows) = (columns.clone(), Arc::clone(&rows));
                parts.state.update(cx, |ps, cx| {
                    ps.set_source(columns, rows);
                    cx.notify();
                });
            }
            if let Some(parts) = &self.chart {
                parts.state.update(cx, |cs, cx| {
                    cs.set_source(columns, rows);
                    cx.notify();
                });
            }
        }
    }

    /// Let the host handle drill-through over the row source. With a
    /// handler, double-clicking a pivot cell (or "Show source rows"), and
    /// clicking an aggregated chart mark or histogram bin, call `handler`
    /// with a [`crate::RowSourceDrill`] describing the rows; the host
    /// filters its own copy of the result and shows it with
    /// [`Self::show_row_source_drill`]. Per-row chart marks need no host:
    /// they select and reveal their row in the windowed grid. Without a
    /// handler (`None`), pivot drills over a row source do nothing.
    pub fn set_row_source_drill_handler(
        &mut self,
        handler: Option<RowSourceDrillHandler>,
        cx: &mut App,
    ) {
        self.row_source_drill_handler = handler;
        self.push_row_source_into_tabs(cx);
    }

    /// Show the Grid tab's drill banner for a host-filtered view: `label`
    /// names the filter, and the banner's Clear calls `on_clear` (deferred)
    /// for the host to restore the full result. Switches to the Grid tab.
    ///
    /// When the Rows view is not offered (see [`Self::set_available_tabs`])
    /// the banner is recorded but the active view does not change; the
    /// banner shows whenever the Grid tab is.
    pub fn show_row_source_drill(&mut self, label: String, on_clear: RowSourceDrillClearHandler) {
        self.drill_filter = Some(label);
        self.drill_clear_handler = Some(on_clear);
        if self.tab_allowed(GridTab::Grid) {
            self.active_tab = GridTab::Grid;
        }
    }

    /// Dismiss a host-shown drill banner without calling its clear handler
    /// (the host already restored the full result).
    pub fn dismiss_row_source_drill(&mut self) {
        if self.drill_clear_handler.take().is_some() {
            self.drill_filter = None;
        }
    }

    /// Whether the drill banner currently belongs to the host.
    #[must_use]
    pub fn has_row_source_drill(&self) -> bool {
        self.drill_clear_handler.is_some()
    }

    /// The row source the pivot and chart read, if one is set.
    #[must_use]
    pub fn row_source(&self) -> Option<&Arc<dyn RowSource>> {
        self.row_source.as_ref()
    }

    /// Hand the current row source to whichever of the pivot and chart
    /// states do not have it yet.
    fn push_row_source_into_tabs(&self, cx: &mut App) {
        self.push_drill_routing(cx);
        let columns = self.state.read(cx).data.columns.clone();
        let source = self.row_source.clone();
        let installed = |current: bool, is_same: bool| match &source {
            Some(_) => is_same,
            None => !current,
        };
        if let Some(parts) = &self.pivot {
            let (has, same) = {
                let ps = parts.state.read(cx);
                (
                    ps.has_row_source(),
                    source.as_ref().is_some_and(|s| ps.row_source_is(s)),
                )
            };
            if !installed(has, same) {
                let (columns, source) = (columns.clone(), source.clone());
                parts.state.update(cx, |ps, cx| {
                    ps.set_row_source(columns, source);
                    cx.notify();
                });
            }
        }
        if let Some(parts) = &self.chart {
            let (has, same) = {
                let cs = parts.state.read(cx);
                (
                    cs.has_row_source(),
                    source.as_ref().is_some_and(|s| cs.row_source_is(s)),
                )
            };
            if !installed(has, same) {
                parts.state.update(cx, |cs, cx| {
                    cs.set_row_source(columns, source);
                    cx.notify();
                });
            }
        }
    }

    // ------------------------------------------------------------------
    // Chart tab
    // ------------------------------------------------------------------

    /// Side of the chart canvas where the control panel is rendered.
    #[must_use]
    pub fn chart_sidebar_position(&self) -> PivotSidebarPosition {
        self.chart_sidebar_position
    }

    /// Move the chart control panel to the left or right of the chart.
    pub fn set_chart_sidebar_position(&mut self, position: PivotSidebarPosition) {
        if self.chart_sidebar_position != position {
            // Panel sizes in the resizable group state are positional, so a
            // side switch must re-seed the group from
            // `chart_sidebar_width`.
            self.chart_sidebar_resize = None;
        }
        self.chart_sidebar_position = position;
    }

    /// Whether the chart control panel is not fully showing: `true` while
    /// it is collapsed into its rail and also while it is
    /// [`SidebarMode::Hidden`]. Read [`Self::chart_sidebar_mode`] to tell
    /// the two apart.
    #[must_use]
    pub fn chart_sidebar_collapsed(&self) -> bool {
        self.chart_sidebar_mode.is_collapsed()
    }

    /// Collapse (`true`) or expand (`false`) the chart control panel. This
    /// sets [`SidebarMode::Collapsed`] or [`SidebarMode::Expanded`], so it
    /// also brings back a hidden panel.
    pub fn set_chart_sidebar_collapsed(&mut self, collapsed: bool) {
        self.chart_sidebar_mode = SidebarMode::from_collapsed(collapsed);
    }

    /// How the chart control panel is shown.
    #[must_use]
    pub fn chart_sidebar_mode(&self) -> SidebarMode {
        self.chart_sidebar_mode
    }

    /// Expand, collapse or hide the chart control panel. While
    /// [`SidebarMode::Hidden`] the chart takes the full width and no rail
    /// or toggle is drawn, so the user cannot bring the panel back.
    pub fn set_chart_sidebar_mode(&mut self, mode: SidebarMode) {
        self.chart_sidebar_mode = mode;
    }

    /// The collapse strip and rail's click; see
    /// [`Self::ui_set_pivot_sidebar_collapsed`].
    fn ui_set_chart_sidebar_collapsed(&mut self, collapsed: bool) {
        if self.chart_sidebar_mode != SidebarMode::Hidden {
            self.chart_sidebar_mode = SidebarMode::from_collapsed(collapsed);
        }
    }

    /// Current width of the expanded chart control panel, in pixels.
    #[must_use]
    pub fn chart_sidebar_width(&self) -> f32 {
        self.chart_sidebar_width
    }

    /// Resize the chart control panel, clamped to its supported range.
    pub fn set_chart_sidebar_width(&mut self, width: f32) {
        self.chart_sidebar_width = width.clamp(MIN_PIVOT_SIDEBAR_WIDTH, MAX_PIVOT_SIDEBAR_WIDTH);
        self.chart_sidebar_width_dirty = true;
    }

    /// Enable the chart tab at runtime with the given configuration. If
    /// already enabled, the existing chart state is reconfigured instead
    /// (legend visibility is preserved).
    pub fn enable_chart(&mut self, config: ChartConfig, cx: &mut App) {
        if self.chart.is_some() {
            // The chart may not hold the rows yet (see `build_chart_parts`).
            self.sync_chart_source(cx);
        }
        if let Some(parts) = &self.chart {
            parts.state.update(cx, |s, cx| {
                s.set_config(config);
                cx.notify();
            });
            return;
        }
        self.chart = Some(build_chart_parts(&self.state, config, None, cx));
        self.push_row_source_into_tabs(cx);
        self.ensure_active_tab_offered();
    }

    /// Remove the chart tab and return to the flat grid (or, when the Rows
    /// view is not offered, to the pivot if it is).
    pub fn disable_chart(&mut self) {
        self.chart = None;
        if self.active_tab == GridTab::Chart {
            self.active_tab = GridTab::Grid;
        }
        self.ensure_active_tab_offered();
    }

    /// Register (or replace) the chart's save-configuration action at
    /// runtime. While registered, the chart controls sidebar shows a save
    /// button next to the Type section that invokes `handler` with the live
    /// [`ChartConfig`]. No-op when the chart tab is not enabled — enable it
    /// first (or register via [`SqllyDataTableBuilder::chart_save_config`]).
    pub fn set_chart_save_config(
        &mut self,
        handler: impl Fn(&ChartConfig, &mut App) + 'static,
        cx: &mut App,
    ) {
        if let Some(parts) = &self.chart {
            parts.state.update(cx, |s, cx| {
                s.on_save_config(handler);
                cx.notify();
            });
        }
    }

    /// Remove the chart's save-configuration action; the sidebar's save
    /// button disappears. No-op when the chart tab is not enabled.
    pub fn clear_chart_save_config(&mut self, cx: &mut App) {
        if let Some(parts) = &self.chart {
            parts.state.update(cx, |s, cx| {
                s.clear_save_config_handler();
                cx.notify();
            });
        }
    }

    /// Push the grid's current rows into the chart when they changed (an
    /// O(1) identity check when nothing did). The chart tab does this when it
    /// is shown; a chart that has never been shown holds no rows, so call
    /// this before reading [`ChartState::data`] of a chart the user hasn't
    /// opened (an export, for one). Extraction runs inline.
    pub fn sync_chart_source(&self, cx: &mut App) {
        self.sync_chart_source_with(false, cx);
    }

    /// [`Self::sync_chart_source`]; `background` lets a large source extract
    /// off the UI thread (used while the Chart tab is on screen).
    fn sync_chart_source_with(&self, background: bool, cx: &mut App) {
        let Some(parts) = &self.chart else {
            return;
        };
        if self.row_source.is_some() {
            return;
        }
        let current = Arc::clone(&parts.state.read(cx).source_rows);
        let Some((columns, rows)) = self.current_rows_snapshot(&current, cx) else {
            return;
        };
        parts.state.update(cx, |cs, cx| {
            if cs.source_differs(&rows) {
                if background {
                    cs.set_source_in_background(columns, rows);
                } else {
                    cs.set_source(columns, rows);
                }
                cx.notify();
            }
        });
    }

    // ------------------------------------------------------------------
    // Embedding: which views exist, the tab bar, view locking, chrome
    // ------------------------------------------------------------------

    /// The views offered to the user, in tab order: the flat grid, then the
    /// pivot and the chart when enabled, minus any the host left out with
    /// [`Self::set_available_tabs`].
    #[must_use]
    pub fn available_tabs(&self) -> Vec<GridTab> {
        ALL_TABS
            .into_iter()
            .filter(|&tab| self.tab_offered(tab))
            .collect()
    }

    /// Choose which views exist for the user. `Some(tabs)` offers only the
    /// listed views; a listed Pivot or Chart still needs that tab enabled,
    /// and order and duplicates are ignored. `None` restores the default:
    /// the flat grid plus whichever of Pivot and Chart are enabled.
    ///
    /// Views left out get no tab and cannot be activated by the user or by
    /// [`Self::set_active_tab`]. When the active view is left out, the
    /// widget moves to the first offered view in Grid, Pivot, Chart order
    /// (the flat grid when none is). Without the Grid view, pivot and chart
    /// drills cannot land on filtered rows; see [`Self::set_tab_switching`]
    /// for where they go instead.
    pub fn set_available_tabs(&mut self, tabs: Option<&[GridTab]>, cx: &mut App) {
        self.available_tabs = tabs.map(normalize_tabs);
        let before = self.active_tab;
        self.ensure_active_tab_offered();
        if self.active_tab != before {
            match self.active_tab {
                GridTab::Pivot => self.sync_pivot_source_with(true, cx),
                GridTab::Chart => self.sync_chart_source_with(true, cx),
                GridTab::Grid => {}
            }
        }
        self.push_drill_routing(cx);
    }

    /// Whether the given view is offered: enabled, and allowed by
    /// [`Self::set_available_tabs`].
    #[must_use]
    pub fn is_tab_available(&self, tab: GridTab) -> bool {
        self.tab_offered(tab)
    }

    /// Whether the Grid / Pivot / Chart tab bar is drawn.
    #[must_use]
    pub fn tab_bar_visible(&self) -> bool {
        self.tab_bar_visible
    }

    /// Show or hide the tab bar. Hidden, the active view fills the widget;
    /// combine with [`Self::set_tab_switching`] (or a single available
    /// view) for an embedded grid, pivot or chart.
    pub fn set_tab_bar_visible(&mut self, visible: bool) {
        self.tab_bar_visible = visible;
    }

    /// Whether the user may change the active view.
    #[must_use]
    pub fn tab_switching(&self) -> bool {
        self.tab_switching
    }

    /// Let the user change the active view (`true`, the default) or hold
    /// them to the current one (`false`). Off, tab clicks do nothing, and
    /// the two routes that jump to the Grid tab are redirected: a pivot
    /// drill (double-click or "Show source rows") and a chart mark click
    /// go to the host's [`Self::set_row_source_drill_handler`] as a
    /// [`crate::RowSourceDrill`] even over in-memory rows, and do nothing
    /// (the menu item is removed, marks stop looking clickable) when no
    /// handler is registered. The host still switches views with
    /// [`Self::set_active_tab`].
    pub fn set_tab_switching(&mut self, enabled: bool, cx: &mut App) {
        self.tab_switching = enabled;
        self.push_drill_routing(cx);
    }

    /// The decorative chrome currently drawn.
    #[must_use]
    pub fn chrome(&self) -> GridChrome {
        self.chrome
    }

    /// Turn decorative chrome on or off (see [`GridChrome`]). Notes that
    /// say the data is partial, capped, summarized, filtered or stale are
    /// drawn regardless.
    pub fn set_chrome(&mut self, chrome: GridChrome, cx: &mut App) {
        self.chrome = chrome;
        self.push_chrome_into_states(cx);
    }

    /// Whether `tab` passes the host's [`Self::set_available_tabs`] list.
    fn tab_allowed(&self, tab: GridTab) -> bool {
        self.available_tabs
            .as_ref()
            .is_none_or(|tabs| tabs.contains(&tab))
    }

    /// Whether `tab` is enabled and allowed.
    fn tab_offered(&self, tab: GridTab) -> bool {
        let enabled = match tab {
            GridTab::Grid => true,
            GridTab::Pivot => self.pivot.is_some(),
            GridTab::Chart => self.chart.is_some(),
        };
        enabled && self.tab_allowed(tab)
    }

    /// Whether the user (not the host) may move to `tab`.
    fn user_can_switch_to(&self, tab: GridTab) -> bool {
        self.tab_switching && self.tab_offered(tab)
    }

    fn tab_is_locked(&self, tab: GridTab) -> bool {
        match tab {
            GridTab::Grid => false,
            GridTab::Pivot => self.pivot_locked,
            GridTab::Chart => self.chart_locked,
        }
    }

    /// Move off a view that is no longer offered. Never changes anything in
    /// the default layout, where the flat grid is always offered and the
    /// enable/disable paths already land on it.
    fn ensure_active_tab_offered(&mut self) {
        if self.tab_offered(self.active_tab) {
            return;
        }
        self.active_tab = ALL_TABS
            .into_iter()
            .find(|&tab| self.tab_offered(tab) && !self.tab_is_locked(tab))
            .unwrap_or(GridTab::Grid);
    }

    /// The stock layout: every configured view, a tab bar, and switching
    /// on. Outside it the user may have no tab click that would re-sync a
    /// pivot or chart, so the render path keeps the active one current.
    fn is_default_tab_layout(&self) -> bool {
        self.available_tabs.is_none() && self.tab_bar_visible && self.tab_switching
    }

    /// Tell the pivot and chart whether drills have a host to go to and
    /// whether they may land on the Grid tab.
    fn push_drill_routing(&self, cx: &mut App) {
        let drill_enabled = self.row_source_drill_handler.is_some();
        let drill_to_host = !self.user_can_switch_to(GridTab::Grid);
        if let Some(parts) = &self.pivot {
            parts.state.update(cx, |ps, _cx| {
                ps.source_drill_enabled = drill_enabled;
                ps.drill_to_host = drill_to_host;
            });
        }
        if let Some(parts) = &self.chart {
            parts.state.update(cx, |cs, _cx| {
                cs.source_drill_enabled = drill_enabled;
                cs.drill_to_host = drill_to_host;
            });
        }
    }

    /// Mirror [`GridChrome`] (and the pivot sidebar mode, which decides
    /// whether the pivot's "drag fields" prompt points at anything) into
    /// the states that paint it. Notifies only on change.
    fn push_chrome_into_states(&self, cx: &mut App) {
        let chrome = self.chrome;
        self.state.update(cx, |s, cx| {
            if s.empty_state_hint != chrome.empty_state {
                s.empty_state_hint = chrome.empty_state;
                cx.notify();
            }
        });
        let setup_hint = chrome.empty_state && self.pivot_sidebar_mode != SidebarMode::Hidden;
        if let Some(parts) = &self.pivot {
            parts.state.update(cx, |ps, cx| {
                if ps.empty_state_hint != chrome.empty_state || ps.setup_hint != setup_hint {
                    ps.empty_state_hint = chrome.empty_state;
                    ps.setup_hint = setup_hint;
                    cx.notify();
                }
            });
        }
        if let Some(parts) = &self.chart {
            parts.state.update(cx, |cs, cx| {
                if cs.show_legend != chrome.chart_legend
                    || cs.empty_state_hint != chrome.empty_state
                {
                    cs.show_legend = chrome.chart_legend;
                    cs.empty_state_hint = chrome.empty_state;
                    cx.notify();
                }
            });
        }
    }
}

/// The test-build debug selector of a tab in the tab bar.
fn tab_selector(tab: GridTab) -> &'static str {
    match tab {
        GridTab::Grid => "datatable-tab-grid",
        GridTab::Pivot => "datatable-tab-pivot",
        GridTab::Chart => "datatable-tab-chart",
    }
}

/// Every view, in tab order.
const ALL_TABS: [GridTab; 3] = [GridTab::Grid, GridTab::Pivot, GridTab::Chart];

/// A host's tab list in tab order, without duplicates.
fn normalize_tabs(tabs: &[GridTab]) -> Vec<GridTab> {
    ALL_TABS
        .into_iter()
        .filter(|tab| tabs.contains(tab))
        .collect()
}

impl Focusable for SqllyDataTable {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.state.read(cx).focus_handle.clone()
    }
}

impl SqllyDataTable {
    /// Tell the host when the right-click menu appears or goes away.
    ///
    /// Watched here, once per frame, rather than announced from the dozen
    /// places that clear `context_menu` — escape, a chosen action, a click
    /// elsewhere, opening the filter panel — so no dismissal path can forget to
    /// report, and a host's suppression can never be left stuck on.
    fn report_context_menu_visibility(&mut self, cx: &mut Context<Self>) {
        let (visible, reported, handler) = {
            let state = self.state.read(cx);
            (
                state.context_menu.is_some(),
                state.context_menu_reported_visible,
                state.context_menu_visibility.clone(),
            )
        };
        if visible == reported {
            return;
        }
        self.state.update(cx, |s, _cx| {
            s.context_menu_reported_visible = visible;
        });
        if let Some(handler) = handler {
            handler.call(visible, cx);
        }
    }
}

impl Render for SqllyDataTable {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        // Follow the OS light/dark appearance. An observer swaps the theme
        // whenever the system appearance changes, but we also reconcile the
        // resolved theme against `window.appearance()` on every render: the
        // appearance read on the very first frame can be stale (reported
        // before the window has settled onto the OS appearance), which would
        // otherwise strand the grid in the light variant on a dark-mode OS
        // until the next appearance *change* event. Re-resolving each render
        // self-heals that — it clones + compares one theme and only writes
        // (and notifies) when the variant actually differs, so a steady state
        // is a cheap no-op. Skipped entirely when the caller supplied an
        // explicit theme override.
        if self.follow_system_appearance {
            let appearance = window.appearance();
            let resolved = self.state.read(cx).theme_family.for_appearance(appearance);
            if self.state.read(cx).theme != resolved {
                self.state.update(cx, |s, cx| {
                    s.theme = resolved;
                    cx.notify();
                });
            }
            if self.appearance_subscription.is_none() {
                let state_appearance = self.state.clone();
                self.appearance_subscription =
                    Some(window.observe_window_appearance(move |window, cx| {
                        let appearance = window.appearance();
                        state_appearance.update(cx, |s, cx| {
                            let resolved = s.theme_family.for_appearance(appearance);
                            if s.theme != resolved {
                                s.theme = resolved;
                                cx.notify();
                            }
                        });
                    }));
            }
        }

        self.report_context_menu_visibility(cx);

        // Keep the pivot's theme in lockstep with the grid theme (which may
        // have just changed via the appearance observer), and its sidebar
        // width in sync with the resizable panel (the sidebar needs it to
        // decide when chip labels are truncated).
        if let Some(parts) = &self.pivot {
            let grid_theme = self.state.read(cx).theme.clone();
            let sidebar_width = self.pivot_sidebar_width;
            parts.state.update(cx, |s, cx| {
                let mut dirty = false;
                if s.theme != grid_theme {
                    s.theme = grid_theme;
                    dirty = true;
                }
                if (s.sidebar_width - sidebar_width).abs() > 0.5 {
                    s.sidebar_width = sidebar_width;
                    dirty = true;
                }
                if dirty {
                    cx.notify();
                }
            });
        }

        // Keep the chart's theme in lockstep with the grid theme, and its
        // sidebar width in sync with the resizable panel.
        if let Some(parts) = &self.chart {
            let grid_theme = self.state.read(cx).theme.clone();
            let sidebar_width = self.chart_sidebar_width;
            parts.state.update(cx, |s, cx| {
                let mut dirty = false;
                if s.theme != grid_theme {
                    s.theme = grid_theme;
                    dirty = true;
                }
                if (s.sidebar_width - sidebar_width).abs() > 0.5 {
                    s.sidebar_width = sidebar_width;
                    dirty = true;
                }
                if dirty {
                    cx.notify();
                }
            });
        }

        self.push_chrome_into_states(cx);

        // Outside the stock tab layout there may be no tab click to re-sync
        // the active pivot or chart, so follow the grid's rows here (an Arc
        // compare when nothing changed). A locked view keeps its snapshot.
        if !self.is_default_tab_layout() {
            match self.active_tab {
                GridTab::Pivot if !self.pivot_locked => self.sync_pivot_source_with(true, cx),
                GridTab::Chart if !self.chart_locked => self.sync_chart_source_with(true, cx),
                _ => {}
            }
        }

        // Whether a drill may take the user to the Grid tab. When it may
        // not, the pivot and chart route drills to the host instead (see
        // `push_drill_routing`), so anything queued here is dropped.
        let can_land_on_grid = self.user_can_switch_to(GridTab::Grid);

        // Drill-through: a double-click on a pivot cell (or the built-in
        // "Show source rows" menu action) queued per-column value filters.
        // Apply them to the flat grid and switch to the Grid tab so the user
        // lands on exactly the rows that drive the clicked cell.
        if let Some(parts) = &self.pivot {
            let drill = parts.state.update(cx, |s, _cx| s.take_pending_drill_down());
            if let Some(filter_sets) = drill.filter(|_| can_land_on_grid) {
                let mut applied = false;
                self.state.update(cx, |g, cx| {
                    // Filters are unsupported in windowed-row mode; the
                    // drill-through is skipped rather than presenting a
                    // filter that silently covers only resident rows.
                    if g.window.is_none() {
                        for filter in &mut g.filters {
                            *filter = ColumnFilter::default();
                        }
                        for (field, values) in &filter_sets {
                            if let Some(slot) = g.filters.get_mut(*field) {
                                *slot = ColumnFilter {
                                    predicate: FilterPredicate::None,
                                    values: Some(values.clone()),
                                };
                            }
                        }
                        g.recompute();
                        applied = true;
                    }
                    cx.notify();
                });
                if applied {
                    self.drill_filter = Some(drill_filter_label(
                        &self.state.read(cx).data.columns,
                        &filter_sets,
                    ));
                }
                self.active_tab = GridTab::Grid;
                let focus = self.state.read(cx).focus_handle.clone();
                window.focus(&focus, cx);
                cx.notify();
            }
        }

        // Drills over a row source go to the host, which filters its own
        // copy of the rows. Deferred: the host updates this grid in reply.
        {
            let pivot_drill = self
                .pivot
                .as_ref()
                .and_then(|parts| parts.state.update(cx, |s, _| s.take_pending_source_drill()));
            let chart_drill = self
                .chart
                .as_ref()
                .and_then(|parts| parts.state.update(cx, |s, _| s.take_pending_source_drill()));
            for drill in [pivot_drill, chart_drill].into_iter().flatten() {
                if let Some(handler) = self.row_source_drill_handler.clone() {
                    cx.defer(move |cx| handler(drill, cx));
                }
            }
        }

        // Chart click-to-navigate: a click on a chart mark queued the source
        // rows behind it. Select and reveal those rows on the flat grid and
        // switch to the Grid tab so the user lands on exactly the rows that
        // drive the clicked mark.
        if let Some(parts) = &self.chart {
            let navigate = parts.state.update(cx, |s, _| s.take_pending_navigate());
            if let Some(source_rows) = navigate.filter(|_| can_land_on_grid) {
                let mut applied = false;
                // While the host shows a filtered view, row positions in the
                // whole result no longer line up with the grid's rows.
                let over_source = self.row_source.is_some() && self.drill_clear_handler.is_none();
                self.state.update(cx, |g, cx| {
                    // Windowed over a row source: rows are positions in the
                    // whole result, which are the grid's virtual rows (no
                    // sort or filter while windowed). Select and reveal
                    // them; the host pages them in as the view scrolls.
                    // Otherwise selection is unsupported while windowed and
                    // the navigation is skipped.
                    if g.window.is_some() && over_source {
                        let total = g.display_row_count();
                        let mut display: Vec<usize> =
                            source_rows.iter().copied().filter(|r| *r < total).collect();
                        display.sort_unstable();
                        display.dedup();
                        if let Some(&first) = display.first() {
                            g.selection = Selection::Rows(display);
                            g.ensure_visible(Some(first), None);
                            applied = true;
                        }
                    } else if g.window.is_none() {
                        let mut display_of = std::collections::HashMap::new();
                        for (display, &source) in g.display_indices.iter().enumerate() {
                            display_of.insert(source, display);
                        }
                        let mut display: Vec<usize> = source_rows
                            .iter()
                            .filter_map(|source| display_of.get(source).copied())
                            .collect();
                        display.sort_unstable();
                        display.dedup();
                        if !display.is_empty() {
                            let first = display[0];
                            g.selection = Selection::Rows(display);
                            g.ensure_visible(Some(first), None);
                            applied = true;
                        }
                    }
                    cx.notify();
                });
                if applied {
                    self.active_tab = GridTab::Grid;
                    let focus = self.state.read(cx).focus_handle.clone();
                    window.focus(&focus, cx);
                    cx.notify();
                }
            }
        }

        let grid_view = self.render_grid_view(cx);

        if self.pivot.is_none() && self.chart.is_none() {
            return div().size_full().child(grid_view);
        }

        let theme = self.state.read(cx).theme.clone();
        let switching = self.tab_switching;
        let tab = |label: String,
                   this_tab: GridTab,
                   active: bool,
                   locked: bool,
                   cx: &mut Context<Self>| {
            div()
                .debug_selector(|| tab_selector(this_tab).into())
                .px(px(14.0))
                .py(px(5.0))
                .text_size(px(13.0))
                .when(!locked && switching, |tab| tab.cursor_pointer())
                .when(locked, |tab| tab.opacity(0.55))
                .bg(if active { theme.bg } else { theme.header_bg })
                .text_color(if active {
                    theme.header_fg
                } else {
                    theme.muted_text
                })
                .border_b_2()
                .border_color(if active {
                    theme.sort_indicator
                } else {
                    theme.header_bg
                })
                .child(label)
                .when(!locked && switching, |tab| {
                    tab.on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _e: &MouseDownEvent, window, cx| {
                            if this.active_tab == this_tab || !this.tab_switching {
                                return;
                            }
                            this.set_active_tab(this_tab, cx);
                            // Route keyboard input to the now-visible view.
                            match this_tab {
                                GridTab::Grid => {
                                    let focus = this.state.read(cx).focus_handle.clone();
                                    window.focus(&focus, cx);
                                }
                                GridTab::Pivot => {
                                    if let Some(p) = &this.pivot {
                                        let focus = p.state.read(cx).focus_handle.clone();
                                        window.focus(&focus, cx);
                                    }
                                }
                                GridTab::Chart => {
                                    if let Some(c) = &this.chart {
                                        let focus = c.state.read(cx).focus_handle.clone();
                                        window.focus(&focus, cx);
                                    }
                                }
                            }
                            cx.notify();
                        }),
                    )
                })
        };

        let pivot_label = self.pivot_status.as_deref().map_or_else(
            || crate::localization::text("datatable.grid.tabs.pivot"),
            |status| {
                crate::localization::format(
                    "datatable.grid.tabs.pivot_with_status",
                    &[("status", status)],
                )
            },
        );
        let chart_label = self.chart_status.as_deref().map_or_else(
            || crate::localization::text("datatable.grid.tabs.chart"),
            |status| {
                crate::localization::format(
                    "datatable.grid.tabs.chart_with_status",
                    &[("status", status)],
                )
            },
        );

        // One tab per offered view; none at all while the bar is hidden.
        let tab_bar = self.tab_bar_visible.then(|| {
            let mut tab_bar = div()
                .debug_selector(|| "datatable-tab-bar".into())
                .flex()
                .flex_row()
                .flex_none()
                .bg(theme.header_bg)
                .border_b_1()
                .border_color(theme.grid_line);
            if self.tab_offered(GridTab::Grid) {
                tab_bar = tab_bar.child(tab(
                    crate::localization::text("datatable.grid.tabs.grid"),
                    GridTab::Grid,
                    self.active_tab == GridTab::Grid,
                    false,
                    cx,
                ));
            }
            if self.tab_offered(GridTab::Pivot) {
                tab_bar = tab_bar.child(tab(
                    pivot_label,
                    GridTab::Pivot,
                    self.active_tab == GridTab::Pivot,
                    self.pivot_locked,
                    cx,
                ));
            }
            if self.tab_offered(GridTab::Chart) {
                tab_bar = tab_bar.child(tab(
                    chart_label,
                    GridTab::Chart,
                    self.active_tab == GridTab::Chart,
                    self.chart_locked,
                    cx,
                ));
            }
            tab_bar
        });

        let content: gpui::AnyElement = match self.active_tab {
            GridTab::Grid => {
                // While a pivot drill-through's filters are active, a banner
                // names them and offers a one-click clear — otherwise the
                // filtered grid is indistinguishable from the full dataset.
                if let Some(label) = self.drill_filter.clone() {
                    let table_clear = cx.entity().clone();
                    let hover_bg = theme.menu_hover_bg;
                    let banner = div()
                        .debug_selector(|| "datatable-drill-banner".into())
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .px(px(10.0))
                        .py(px(4.0))
                        .bg(theme.filter_active_bg)
                        .border_b_1()
                        .border_color(theme.grid_line)
                        .text_size(px(12.0))
                        .text_color(theme.header_fg)
                        .child(div().flex_1().min_w(px(0.0)).truncate().child(
                            crate::localization::format(
                                "datatable.grid.drill_filter.banner",
                                &[("filter_label", &label)],
                            ),
                        ))
                        .child(
                            div()
                                .id("clear-drill-filter")
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap(px(4.0))
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .hover(move |style| style.bg(hover_bg))
                                .child(Icon::new(IconName::CircleX))
                                .child(crate::localization::text(
                                    "datatable.grid.drill_filter.clear_filter",
                                ))
                                .on_mouse_down(MouseButton::Left, move |_event, _window, cx| {
                                    table_clear.update(cx, |table, cx| {
                                        table.clear_drill_filter(cx);
                                    });
                                }),
                        );
                    div()
                        .flex()
                        .flex_col()
                        .size_full()
                        .child(banner)
                        .child(div().flex_1().min_h_0().child(grid_view))
                        .into_any_element()
                } else {
                    grid_view.into_any_element()
                }
            }
            GridTab::Pivot => {
                let Some(parts) = &self.pivot else {
                    return div().size_full().child(grid_view);
                };
                let position = self.pivot_sidebar_position;
                let mode = self.pivot_sidebar_mode;

                if mode == SidebarMode::Hidden {
                    // Hidden: no panel, rail or toggle; the pivot grid gets
                    // the whole width.
                    div()
                        .size_full()
                        .min_w_0()
                        .child(parts.grid.clone())
                        .into_any_element()
                } else if mode == SidebarMode::Collapsed {
                    // Collapsed: a slim labelled rail where the sidebar was;
                    // clicking it expands the sidebar again.
                    let rail = sidebar_collapsed_rail(
                        &theme,
                        position,
                        cx.entity().clone(),
                        "pivot-sidebar-rail",
                        crate::localization::text("datatable.grid.sidebar.collapsed_pivot"),
                        |table| table.ui_set_pivot_sidebar_collapsed(false),
                    );
                    let pivot_grid = div().flex_1().min_w_0().child(parts.grid.clone());
                    let pivot_view = div().flex().flex_row().size_full();
                    let pivot_view = match position {
                        PivotSidebarPosition::Left => pivot_view.child(rail).child(pivot_grid),
                        PivotSidebarPosition::Right => pivot_view.child(pivot_grid).child(rail),
                    };
                    pivot_view.into_any_element()
                } else {
                    // Expanded: a `gpui-component` resizable split. The group
                    // state owns the live panel sizes; drag-to-resize is
                    // handled entirely by the library's resize handle.
                    let sidebar_ix = match position {
                        PivotSidebarPosition::Left => 0,
                        PivotSidebarPosition::Right => 1,
                    };
                    let resize_state = match self.pivot_sidebar_resize.clone() {
                        Some(state) => state,
                        None => {
                            let state = cx.new(|_| ResizableState::default());
                            self.pivot_sidebar_resize = Some(state.clone());
                            state
                        }
                    };
                    // Apply a programmatic `set_pivot_sidebar_width` through
                    // the group state's own resize path, so it redistributes
                    // and clamps exactly like a drag. On a state that has not
                    // laid out yet (empty sizes) this is a no-op; the panel
                    // then seeds from `.size()` below, which reads the same
                    // width.
                    if self.pivot_sidebar_width_dirty {
                        self.pivot_sidebar_width_dirty = false;
                        let width = px(self.pivot_sidebar_width);
                        resize_state.update(cx, |state, cx| {
                            state.resize_panel(sidebar_ix, width, window, cx);
                        });
                    }

                    let toggle_strip = sidebar_toggle_strip(
                        &theme,
                        position,
                        cx.entity().clone(),
                        "pivot-sidebar-toggle",
                        |table| table.ui_set_pivot_sidebar_collapsed(true),
                    );
                    let sidebar_body = div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(parts.sidebar.clone());
                    let sidebar_content = div().flex().flex_row().size_full();
                    let sidebar_content = match position {
                        PivotSidebarPosition::Left => {
                            sidebar_content.child(sidebar_body).child(toggle_strip)
                        }
                        PivotSidebarPosition::Right => {
                            sidebar_content.child(toggle_strip).child(sidebar_body)
                        }
                    };
                    let sidebar_panel = resizable_panel()
                        .size(px(self.pivot_sidebar_width))
                        .size_range(px(MIN_PIVOT_SIDEBAR_WIDTH)..px(MAX_PIVOT_SIDEBAR_WIDTH))
                        .child(sidebar_content);
                    let grid_panel = resizable_panel()
                        .child(div().size_full().min_w_0().child(parts.grid.clone()));

                    let table_resize = cx.entity().clone();
                    let group = h_resizable("pivot-sidebar-split")
                        .with_state(&resize_state)
                        .on_resize(move |state, _window, cx| {
                            let Some(width) = state.read(cx).sizes().get(sidebar_ix).copied()
                            else {
                                return;
                            };
                            table_resize.update(cx, |table, cx| {
                                // Direct field write: `set_pivot_sidebar_width`
                                // would mark the width dirty and push it right
                                // back into the group state next render.
                                table.pivot_sidebar_width = f32::from(width)
                                    .clamp(MIN_PIVOT_SIDEBAR_WIDTH, MAX_PIVOT_SIDEBAR_WIDTH);
                                cx.notify();
                            });
                        });
                    let group = match position {
                        PivotSidebarPosition::Left => group.child(sidebar_panel).child(grid_panel),
                        PivotSidebarPosition::Right => group.child(grid_panel).child(sidebar_panel),
                    };
                    group.into_any_element()
                }
            }
            GridTab::Chart => {
                let Some(parts) = &self.chart else {
                    return div().size_full().child(grid_view);
                };
                let position = self.chart_sidebar_position;
                let mode = self.chart_sidebar_mode;

                if mode == SidebarMode::Hidden {
                    div()
                        .size_full()
                        .min_w_0()
                        .child(parts.canvas.clone())
                        .into_any_element()
                } else if mode == SidebarMode::Collapsed {
                    let rail = sidebar_collapsed_rail(
                        &theme,
                        position,
                        cx.entity().clone(),
                        "chart-sidebar-rail",
                        crate::localization::text("datatable.grid.sidebar.collapsed_chart"),
                        |table| table.ui_set_chart_sidebar_collapsed(false),
                    );
                    let canvas = div().flex_1().min_w_0().child(parts.canvas.clone());
                    let chart_view = div().flex().flex_row().size_full();
                    let chart_view = match position {
                        PivotSidebarPosition::Left => chart_view.child(rail).child(canvas),
                        PivotSidebarPosition::Right => chart_view.child(canvas).child(rail),
                    };
                    chart_view.into_any_element()
                } else {
                    // Same resizable-split layout as the pivot sidebar (see
                    // the Pivot arm for the reasoning behind each piece).
                    let sidebar_ix = match position {
                        PivotSidebarPosition::Left => 0,
                        PivotSidebarPosition::Right => 1,
                    };
                    let resize_state = match self.chart_sidebar_resize.clone() {
                        Some(state) => state,
                        None => {
                            let state = cx.new(|_| ResizableState::default());
                            self.chart_sidebar_resize = Some(state.clone());
                            state
                        }
                    };
                    if self.chart_sidebar_width_dirty {
                        self.chart_sidebar_width_dirty = false;
                        let width = px(self.chart_sidebar_width);
                        resize_state.update(cx, |state, cx| {
                            state.resize_panel(sidebar_ix, width, window, cx);
                        });
                    }

                    let toggle_strip = sidebar_toggle_strip(
                        &theme,
                        position,
                        cx.entity().clone(),
                        "chart-sidebar-toggle",
                        |table| table.ui_set_chart_sidebar_collapsed(true),
                    );
                    let sidebar_body = div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(parts.sidebar.clone());
                    let sidebar_content = div().flex().flex_row().size_full();
                    let sidebar_content = match position {
                        PivotSidebarPosition::Left => {
                            sidebar_content.child(sidebar_body).child(toggle_strip)
                        }
                        PivotSidebarPosition::Right => {
                            sidebar_content.child(toggle_strip).child(sidebar_body)
                        }
                    };
                    let sidebar_panel = resizable_panel()
                        .size(px(self.chart_sidebar_width))
                        .size_range(px(MIN_PIVOT_SIDEBAR_WIDTH)..px(MAX_PIVOT_SIDEBAR_WIDTH))
                        .child(sidebar_content);
                    let canvas_panel = resizable_panel()
                        .child(div().size_full().min_w_0().child(parts.canvas.clone()));

                    let table_resize = cx.entity().clone();
                    let group = h_resizable("chart-sidebar-split")
                        .with_state(&resize_state)
                        .on_resize(move |state, _window, cx| {
                            let Some(width) = state.read(cx).sizes().get(sidebar_ix).copied()
                            else {
                                return;
                            };
                            table_resize.update(cx, |table, cx| {
                                table.chart_sidebar_width = f32::from(width)
                                    .clamp(MIN_PIVOT_SIDEBAR_WIDTH, MAX_PIVOT_SIDEBAR_WIDTH);
                                cx.notify();
                            });
                        });
                    let group = match position {
                        PivotSidebarPosition::Left => {
                            group.child(sidebar_panel).child(canvas_panel)
                        }
                        PivotSidebarPosition::Right => {
                            group.child(canvas_panel).child(sidebar_panel)
                        }
                    };
                    group.into_any_element()
                }
            }
        };

        // A locked view stays on screen only when there is no Rows view to
        // fall back to; its numbers are then a stale snapshot, so the host's
        // status (e.g. "Loading") floats over it whether or not a tab bar
        // would have shown it.
        let locked_status = match self.active_tab {
            GridTab::Pivot if self.pivot_locked => self.pivot_status.clone(),
            GridTab::Chart if self.chart_locked => self.chart_status.clone(),
            _ => None,
        };
        let content = match locked_status {
            Some(status) => div()
                .relative()
                .size_full()
                .child(content)
                .child(crate::pivot::widget::scan_status_pill(status, &theme))
                .into_any_element(),
            None => content,
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .children(tab_bar)
            .child(div().flex_1().min_h_0().child(content))
    }
}

/// Human-readable summary of a drill-through's per-column value filters,
/// e.g. `region = East, location = Boston, txn_type = Sale`. Multi-value
/// sets list up to three values; longer sets are elided with a count.
pub(crate) fn drill_filter_label(
    columns: &[crate::data::Column],
    filter_sets: &[(usize, std::collections::HashSet<String>)],
) -> String {
    let mut parts = Vec::with_capacity(filter_sets.len());
    for (field, values) in filter_sets {
        let name = columns.get(*field).map_or("?", |c| c.name.as_str());
        let mut sorted: Vec<&str> = values.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        let shown = match sorted.len() {
            0 => continue,
            1..=3 => sorted.join(" | "),
            n => {
                let value_count = n.to_string();
                crate::localization::format(
                    "datatable.grid.drill_filter.values_omitted",
                    &[
                        ("values", &sorted[..2].join(" | ")),
                        ("value_count", &value_count),
                    ],
                )
            }
        };
        parts.push(crate::localization::format(
            "datatable.grid.drill_filter.field_equals",
            &[("field_name", name), ("values", &shown)],
        ));
    }
    parts.join(", ")
}

/// The slim labelled rail shown in place of a tab's sidebar while it is
/// collapsed. Ports the old `gpui-ui-kit` pane-divider collapsed strip:
/// expand arrows above and below a vertically stacked label; any click
/// expands the sidebar via `expand`.
fn sidebar_collapsed_rail(
    theme: &GridTheme,
    position: PivotSidebarPosition,
    table: Entity<SqllyDataTable>,
    rail_id: &'static str,
    label: String,
    expand: fn(&mut SqllyDataTable),
) -> impl IntoElement {
    // Lucide panel-open icons pointing toward where the sidebar reappears.
    let icon_name = match position {
        PivotSidebarPosition::Left => IconName::PanelLeftOpen,
        PivotSidebarPosition::Right => IconName::PanelRightOpen,
    };
    let label_chars = label.chars().map({
        let fg = theme.muted_text;
        move |c| {
            div()
                .text_color(fg)
                .text_size(px(11.0))
                .child(c.to_string())
        }
    });
    let hover_bg = theme.menu_hover_bg;
    let arrow_glyph = move |fg: gpui::Hsla| {
        div()
            .text_color(fg)
            .text_size(px(13.0))
            .child(Icon::new(icon_name.clone()))
    };

    div()
        .id(rail_id)
        .debug_selector(|| rail_id.into())
        .w(px(24.0))
        .h_full()
        .flex_none()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(4.0))
        .bg(theme.menu_bg)
        .border_x_1()
        .border_color(theme.grid_line)
        .cursor_pointer()
        .hover(move |style| style.bg(hover_bg))
        .child(arrow_glyph(theme.muted_text))
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(2.0))
                .py_2()
                .children(label_chars),
        )
        .child(arrow_glyph(theme.muted_text))
        .on_mouse_down(MouseButton::Left, move |_event, _window, cx| {
            table.update(cx, |table, cx| {
                expand(table);
                cx.notify();
            });
        })
}

/// The slim collapse strip on a tab sidebar's inner edge while expanded.
/// Clicking it collapses the sidebar into [`sidebar_collapsed_rail`]. Sits
/// beside the resizable group's drag handle, replacing the old pane-divider
/// double-click-to-collapse affordance with a single click.
fn sidebar_toggle_strip(
    theme: &GridTheme,
    position: PivotSidebarPosition,
    table: Entity<SqllyDataTable>,
    strip_id: &'static str,
    collapse: fn(&mut SqllyDataTable),
) -> impl IntoElement {
    // Lucide panel-close icon pointing toward where the sidebar collapses.
    let icon_name = match position {
        PivotSidebarPosition::Left => IconName::PanelLeftClose,
        PivotSidebarPosition::Right => IconName::PanelRightClose,
    };
    let hover_bg = theme.menu_hover_bg;

    div()
        .id(strip_id)
        .debug_selector(|| strip_id.into())
        .w(px(16.0))
        .h_full()
        .flex_none()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .bg(theme.header_bg)
        .border_x_1()
        .border_color(theme.grid_line)
        .cursor_pointer()
        .hover(move |style| style.bg(hover_bg))
        .child(
            div()
                .text_color(theme.muted_text)
                .text_size(px(13.0))
                .child(Icon::new(icon_name)),
        )
        .on_mouse_down(MouseButton::Left, move |_event, _window, cx| {
            table.update(cx, |table, cx| {
                collapse(table);
                cx.notify();
            });
        })
}

impl SqllyDataTable {
    /// The flat-grid element tree (canvas, overlays, input handlers). Shared
    /// by the tabless render path and the "Grid" tab.
    fn render_grid_view(&mut self, cx: &mut Context<Self>) -> Div {
        let state_canvas = self.state.clone();
        let state_status = self.state.clone();
        let state_mouse = self.state.clone();
        let state_move = self.state.clone();
        let state_up = self.state.clone();
        let state_scroll = self.state.clone();
        let state_key = self.state.clone();
        let state_right = self.state.clone();
        let bg = self.state.read(cx).theme.bg;
        let focus_handle = self.state.read(cx).focus_handle.clone();
        let focus_left = focus_handle.clone();
        let focus_right = focus_handle.clone();
        let debug_bar = self.state.read(cx).debug_bar_enabled;
        let status_h = self.state.read(cx).status_bar_height;

        // Process any pending menu action from a previous mouse-down on a
        // menu item (needs App access for clipboard).
        if let Some((action, col)) = self.state.read(cx).pending_action {
            self.state.update(cx, |s, cx| {
                s.execute_action(action, col, cx);
                s.pending_action = None;
            });
        }

        // Process any pending custom context-menu action.
        if let Some(pending) = self
            .state
            .read(cx)
            .pending_custom_context_menu_action
            .clone()
        {
            self.state.update(cx, |s, cx| {
                s.pending_custom_context_menu_action = None;
                s.execute_custom_context_menu_action(pending, cx);
            });
        }

        // Spawn an edge-scroll timer **only while a drag is in progress**, and
        // **only one at a time**. Without the `edge_scroll_active` guard,
        // `render` would spawn a fresh 16 ms loop on every frame/notify during
        // a drag — each successful tick calls `cx.notify()`, which re-renders
        // and spawned yet another task, stacking concurrent loops that each
        // apply a scroll delta per tick and multiply the effective speed
        // without bound. The task clears the flag when it exits.
        // The timer loops below hold only a weak handle, so a grid that is
        // closed mid-drag/glide/hover is freed at once and its loop ends at
        // the next tick instead of keeping the state alive.
        if self.state.read(cx).is_dragging && !self.state.read(cx).edge_scroll_active {
            self.state.update(cx, |s, _cx| s.edge_scroll_active = true);
            let state_edge = self.state.downgrade();
            cx.spawn(async move |_weak, cx| {
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(EDGE_SCROLL_TICK_MS))
                        .await;
                    let tick = state_edge.update(cx, |s, cx| {
                        if s.apply_edge_scroll() {
                            cx.notify();
                        }
                        s.is_dragging
                    });
                    if !matches!(tick, Ok(true)) {
                        break;
                    }
                }
                let _ = state_edge.update(cx, |s, _cx| s.edge_scroll_active = false);
            })
            .detach();
        }

        // Scroll-physics timer: drives rubber-band bounce-back and smooth
        // wheel glide (see `grid::scroll_physics`). Same guarded single-loop
        // pattern as edge scrolling above — the wheel handler notifies, this
        // render sees pending physics work and spawns exactly one 16 ms loop,
        // which exits (clearing the guard) once the surface is at rest.
        if self.state.read(cx).scroll_physics.needs_step()
            && !self.state.read(cx).scroll_anim_active
        {
            self.state.update(cx, |s, _cx| s.scroll_anim_active = true);
            let state_phys = self.state.downgrade();
            cx.spawn(async move |_weak, cx| {
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(EDGE_SCROLL_TICK_MS))
                        .await;
                    let step = state_phys.update(cx, |s, cx| {
                        let (changed, active) = s.step_scroll_physics();
                        if changed {
                            // Same pacing as wheel input: the glide/bounce
                            // loop runs at 60 Hz and would otherwise repaint
                            // between the paced wheel frames.
                            s.request_scroll_repaint(cx);
                        }
                        active
                    });
                    if !matches!(step, Ok(true)) {
                        break;
                    }
                }
                let _ = state_phys.update(cx, |s, _cx| s.scroll_anim_active = false);
            })
            .detach();
        }

        // Header-tooltip dwell timer: same guarded single-task pattern. It
        // sleeps exactly the remaining dwell (re-checking in case the hover
        // moved to another header meanwhile), then notifies once so the
        // overlay appears.
        if self.state.read(cx).header_tooltip_pending()
            && !self.state.read(cx).header_tooltip_timer_active
        {
            self.state
                .update(cx, |s, _cx| s.header_tooltip_timer_active = true);
            let state_tt = self.state.downgrade();
            cx.spawn(async move |_weak, cx| {
                while let Ok(Some(wait)) = state_tt.update(cx, |s, _| s.header_tooltip_wait()) {
                    cx.background_executor().timer(wait).await;
                }
                let _ = state_tt.update(cx, |s, cx| {
                    s.header_tooltip_timer_active = false;
                    cx.notify();
                });
            })
            .detach();
        }

        // Filter-operand debounce on large grids (see
        // `GridState::filter_apply_due`): wait out the pause, then apply.
        if self.state.read(cx).filter_apply_due.is_some()
            && !self.state.read(cx).filter_apply_timer_active
        {
            self.state
                .update(cx, |s, _cx| s.filter_apply_timer_active = true);
            let state_filter = self.state.downgrade();
            cx.spawn(async move |_weak, cx| {
                // Sleep one debounce interval at a time until an interval
                // passes with no further keystroke, then apply.
                while let Ok(Some(edit)) = state_filter.update(cx, |s, _| s.pending_filter_edit()) {
                    cx.background_executor()
                        .timer(crate::grid::state::FILTER_APPLY_DEBOUNCE)
                        .await;
                    let applied = state_filter.update(cx, |s, cx| {
                        if s.pending_filter_edit() == Some(edit) {
                            s.flush_filter_apply();
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    });
                    if !matches!(applied, Ok(false)) {
                        break;
                    }
                }
                let _ = state_filter.update(cx, |s, _| s.filter_apply_timer_active = false);
            })
            .detach();
        }

        div()
            .flex()
            .flex_col()
            .size_full()
            .relative()
            .track_focus(&focus_handle)
            .bg(bg)
            .child(
                canvas(
                    move |bounds, window, cx| -> GridFrame {
                        let viewport = window.viewport_size();
                        state_canvas.update(cx, |s, cx| {
                            if s.bounds != bounds {
                                s.bounds = bounds;
                                s.clamp_scroll_to_bounds();
                                cx.notify();
                            }
                            if s.window_viewport != viewport {
                                s.window_viewport = viewport;
                            }
                            let focused = s.focus_handle.is_focused(window);
                            build_grid_frame(s, window, bounds, focused)
                        })
                    },
                    move |_bounds, frame, window, cx| {
                        frame.paint(window, cx);
                    },
                )
                .flex_1(),
            )
            .children(debug_bar.then(|| {
                canvas(
                    move |_bounds, _window, cx| -> StatusBarData {
                        let s = state_status.read(cx);
                        StatusBarData::from_state(s)
                    },
                    move |bounds, data, window, cx| {
                        paint_status_bar(&data, window, cx, bounds);
                    },
                )
                .h(px(status_h))
            }))
            .children(render_context_menu_overlay(&self.state, cx))
            .children(render_filter_panel_overlay(&self.state, cx))
            .children(render_header_tooltip_overlay(&self.state, cx))
            .children(render_busy_overlay(&self.state, cx))
            .on_mouse_down(
                MouseButton::Left,
                move |event: &MouseDownEvent, window, cx| {
                    window.focus(&focus_left, cx);
                    // A left-click on a per-row action icon dispatches to the
                    // host handler and is consumed — it must NOT fall through to
                    // row selection. Resolve the hit (and clone the handler out)
                    // under the state borrow, then invoke it with the live
                    // `Window` / `App` once that borrow is released.
                    let row_action = state_mouse.update(cx, |s, _cx| {
                        if s.busy.is_some() {
                            return None;
                        }
                        let rel = state_inner::to_grid_relative(event.position, s.bounds.origin);
                        s.row_action_dispatch(s.hit_test(rel))
                    });
                    if let Some((action, source_row, handler)) = row_action {
                        handler(action, source_row, window, cx);
                        return;
                    }
                    state_mouse.update(cx, |s, cx| {
                        // Ignore grid input while a background task is running;
                        // the busy overlay is shown and occludes interaction.
                        if s.busy.is_some() {
                            return;
                        }
                        // Normalize the absolute window pointer into the grid's
                        // own frame. Menu hit-testing is handled by the deferred
                        // overlay's own item handlers, so a left-click that
                        // reaches the grid means the pointer was NOT on the menu;
                        // dismiss any open menu and proceed with grid selection.
                        let rel = state_inner::to_grid_relative(event.position, s.bounds.origin);
                        if s.context_menu.is_some() || s.filter_panel.is_some() {
                            s.context_menu = None;
                            s.close_filter_panel();
                        }
                        s.handle_mouse_down_with_modifiers(
                            rel,
                            event.modifiers.shift,
                            event.modifiers.platform,
                        );
                        cx.notify();
                    });
                },
            )
            .on_mouse_down(
                MouseButton::Right,
                move |event: &MouseDownEvent, window, cx| {
                    window.focus(&focus_right, cx);
                    state_right.update(cx, |s, cx| {
                        if s.busy.is_some() {
                            return;
                        }
                        let pos = state_inner::to_grid_relative(event.position, s.bounds.origin);
                        let hit = s.hit_test(pos);

                        // No provider — existing built-in behavior.
                        if s.context_menu_provider.is_none() {
                            match hit {
                                HitResult::ColumnHeader(col) | HitResult::SortButton(col) => {
                                    s.open_context_menu(col, pos);
                                }
                                _ => {
                                    s.context_menu = None;
                                    s.close_filter_panel();
                                }
                            }
                            cx.notify();
                            return;
                        }

                        // Provider exists — build custom menu.
                        let Some(target) = s.context_menu_target_from_hit(hit) else {
                            s.context_menu = None;
                            s.close_filter_panel();
                            cx.notify();
                            return;
                        };

                        let effective = s.effective_selection_for_context_target(&target);
                        if effective != s.selection {
                            s.selection = effective.clone();
                        }

                        let request = s.build_context_menu_request(target, &effective);
                        let col = request.target.column_index().unwrap_or(0);

                        let Some(provider) = s.context_menu_provider.clone() else {
                            return;
                        };
                        let public_items = provider.menu_items(&request);
                        let items = GridState::convert_context_menu_items(public_items);

                        if items.is_empty() {
                            s.context_menu = None;
                        } else {
                            s.context_menu =
                                Some(menu::ContextMenu::custom(col, pos, items, request));
                        }
                        s.close_filter_panel();
                        cx.notify();
                    });
                },
            )
            .on_mouse_move(move |event: &MouseMoveEvent, _window, cx| {
                state_move.update(cx, |s, cx| {
                    let rel = state_inner::to_grid_relative(event.position, s.bounds.origin);
                    if s.handle_mouse_move_repaints(rel, event.pressed_button) {
                        cx.notify();
                    }
                });
            })
            .on_mouse_up(
                MouseButton::Left,
                move |_event: &MouseUpEvent, _window, cx| {
                    state_up.update(cx, |s, cx| {
                        s.handle_mouse_up();
                        cx.notify();
                    });
                },
            )
            .on_scroll(move |event: &ScrollEvent, _window, cx| {
                state_scroll.update(cx, |s, cx| {
                    let line_h = px(s.row_height);
                    let delta = event.delta.pixel_delta(line_h);
                    let precise = matches!(event.delta, gpui::ScrollDelta::Pixels(_));
                    s.handle_wheel(
                        (f32::from(delta.x), f32::from(delta.y)),
                        precise,
                        event.touch_phase,
                    );
                    // Paced when `GridConfig::scroll_repaint_interval` is set:
                    // the offset is already updated above, the paint waits.
                    s.request_scroll_repaint(cx);
                });
            })
            .on_key_down(move |event: &KeyDownEvent, _window, cx| {
                // Application shortcuts (quit, close window, ...) belong to
                // the host; the grid only handles its own keys.
                let ks = &event.keystroke;
                state_key.update(cx, |s, cx| {
                    let kb = &s.config.key_bindings;
                    if kb.select_all.matches(ks) {
                        s.select_all();
                    } else if kb.copy.matches(ks) {
                        s.copy_selection_in_slices(false, cx);
                    } else if kb.copy_with_headers.matches(ks) {
                        s.copy_selection_in_slices(true, cx);
                    } else if kb.page_up.matches(ks) {
                        s.page_up();
                    } else if kb.page_down.matches(ks) {
                        s.page_down();
                    } else {
                        s.handle_key(ks);
                    }
                    cx.notify();
                });
            })
    }
}
