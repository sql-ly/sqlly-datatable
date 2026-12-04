//! [`SqllyDataTableBuilder`] and construction of the pivot and chart tabs.

use super::*;

/// Create the chart entities over the grid's current data snapshot.
pub(super) fn build_chart_parts(
    grid_state: &Entity<GridState>,
    config: ChartConfig,
    save_config_handler: Option<ChartSaveConfigHandler>,
    cx: &mut App,
) -> ChartParts {
    // The chart gets the rows the first time it is shown (or synced): until
    // then it holds none, so a grid whose chart tab is never opened keeps no
    // second copy of its data. See `SqllyDataTable::sync_chart_source`.
    let (columns, rows, theme, animations, font_size) = grid_state.update(cx, |s, _| {
        (
            s.data.columns.clone(),
            Arc::new(Vec::new()),
            s.theme.clone(),
            s.config.animations,
            s.font_size,
        )
    });
    let focus = cx.focus_handle();
    let state = cx.new(|_| {
        let mut cs = ChartState::new(columns, rows, config, theme, animations, font_size, focus);
        cs.save_config_handler = save_config_handler;
        cs
    });
    let canvas = cx.new(|_| ChartCanvas::new(state.clone()));
    let sidebar = cx.new(|_| ChartSidebar::new(state.clone()));
    ChartParts {
        state,
        canvas,
        sidebar,
    }
}

/// Create the pivot entities over the grid's current data snapshot.
pub(super) fn build_pivot_parts(
    grid_state: &Entity<GridState>,
    config: PivotConfig,
    menu_provider: Option<PivotContextMenuProviderHandle>,
    save_config_handler: Option<PivotSaveConfigHandler>,
    row_height: f32,
    column_width: f32,
    cx: &mut App,
) -> PivotParts {
    // A pivot with a layout gets the rows now, so a host can read its result
    // (an export, say) without ever showing the tab. One without a layout has
    // nothing to compute yet: it gets the rows when it is first shown or
    // synced (see `SqllyDataTable::sync_pivot_source`).
    let eager = config.is_ready();
    let (columns, rows, formats, key_bindings, theme, animations) =
        grid_state.update(cx, |s, _| {
            (
                s.data.columns.clone(),
                if eager {
                    s.rows_snapshot()
                } else {
                    Arc::new(Vec::new())
                },
                s.resolved_formats.as_ref().clone(),
                s.config.key_bindings.clone(),
                s.theme.clone(),
                s.config.animations,
            )
        });
    let focus = cx.focus_handle();
    let state = cx.new(|_| {
        let mut ps = PivotState::new(columns, rows, formats, config, key_bindings, focus);
        ps.theme = theme;
        ps.animations = animations;
        ps.context_menu_provider = menu_provider;
        ps.save_config_handler = save_config_handler;
        ps.set_row_height(row_height);
        ps.set_column_width(column_width);
        ps
    });
    let grid = cx.new(|_| PivotGrid::new(state.clone()));
    let sidebar = cx.new(|_| PivotSidebar::new(state.clone()));
    PivotParts {
        state,
        grid,
        sidebar,
    }
}

/// Builder for `SqllyDataTable`.
pub struct SqllyDataTableBuilder {
    pub(super) data: GridData,
    pub(super) config: GridConfig,
    pub(super) context_menu_provider: Option<ContextMenuProviderHandle>,
    pub(super) row_actions: Option<RowActionsHandle>,
    pub(super) context_menu_visibility: Option<ContextMenuVisibilityHandler>,
    pub(super) theme: Option<GridTheme>,
    pub(super) theme_family: Option<GridThemePair>,
    pub(super) debug_bar: bool,
    pub(super) grouped_column: Option<usize>,
    pub(super) pivot: Option<PivotConfig>,
    pub(super) pivot_context_menu_provider: Option<PivotContextMenuProviderHandle>,
    pub(super) pivot_save_config_handler: Option<PivotSaveConfigHandler>,
    pub(super) chart: Option<ChartConfig>,
    pub(super) chart_save_config_handler: Option<ChartSaveConfigHandler>,
    pub(super) chart_sidebar_position: PivotSidebarPosition,
    pub(super) chart_sidebar_mode: SidebarMode,
    pub(super) chart_sidebar_width: f32,
    pub(super) pivot_sidebar_position: PivotSidebarPosition,
    pub(super) pivot_sidebar_mode: SidebarMode,
    pub(super) pivot_sidebar_width: f32,
    pub(super) pivot_row_height: f32,
    pub(super) pivot_column_width: f32,
    pub(super) frozen_columns: usize,
    pub(super) available_tabs: Option<Vec<GridTab>>,
    pub(super) tab_bar_visible: bool,
    pub(super) tab_switching: bool,
    pub(super) chrome: GridChrome,
}

impl SqllyDataTableBuilder {
    /// Override the entire [`GridConfig`].
    #[must_use]
    pub fn config(mut self, config: GridConfig) -> Self {
        self.config = config;
        self
    }

    /// Override the [`GridTheme`]. Supplying an explicit theme opts out of the
    /// automatic OS light/dark following; the grid uses exactly this theme.
    #[must_use]
    pub fn theme(mut self, theme: GridTheme) -> Self {
        self.theme = Some(theme);
        self
    }

    /// Choose the light/dark theme family used while following the OS window
    /// appearance (default: [`GridThemePair::neutral`]). Unlike
    /// [`SqllyDataTableBuilder::theme`], this keeps automatic light/dark
    /// following — the pair's matching variant is applied whenever the
    /// system appearance changes. Ignored when an explicit theme override is
    /// also supplied.
    #[must_use]
    pub fn theme_family(mut self, family: GridThemePair) -> Self {
        self.theme_family = Some(family);
        self
    }

    /// Register a custom right-click menu provider. When registered, the
    /// provider fully controls the right-click menu for all targets (cells,
    /// row headers, column headers). The built-in column-header menu is
    /// suppressed; use
    /// [`crate::grid::context_menu::ContextMenuItem::standard_column_header_items`]
    /// to compose built-in actions.
    #[must_use]
    pub fn context_menu_provider(mut self, provider: impl ContextMenuProvider + 'static) -> Self {
        self.context_menu_provider = Some(ContextMenuProviderHandle::new(provider));
        self
    }

    /// Add always-visible per-row action icons to the left row-number gutter.
    ///
    /// When registered, the grid widens the gutter and paints a small vector
    /// "View" (eye) icon on the left of every data row — plus an "Edit"
    /// (pencil) icon when `edit_enabled` is `true`. The row number stays
    /// right-aligned as before. A left-click on an icon does NOT select the
    /// row; it invokes `handler` with the tapped [`RowAction`] and the
    /// **source row index** (post sort/filter/grouping — the same index a
    /// row-header right-click reports via
    /// [`crate::grid::ContextMenuTarget::RowHeader`]), so the host can look the
    /// row up in its own data model regardless of the current display order.
    ///
    /// The icons are painted as platform-safe vector paths (not font/emoji
    /// glyphs) so they render identically on every backend, including the web
    /// build, which embeds no emoji font.
    ///
    /// If this is never called the gutter is unchanged: no icons, just the row
    /// number as today.
    #[must_use]
    pub fn row_actions(
        mut self,
        edit_enabled: bool,
        handler: impl Fn(RowAction, usize, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.row_actions = Some(RowActionsHandle {
            edit_enabled,
            handler: Rc::new(handler),
        });
        self
    }

    /// Be told when the grid's right-click menu opens and closes.
    ///
    /// `handler(true, cx)` fires on the frame the menu appears, `handler(false,
    /// cx)` on the frame it goes away — however it was dismissed. Hosts use it
    /// to stand down hover UI of their own (tooltips, hover cards) that would
    /// otherwise paint on top of the menu.
    #[must_use]
    pub fn context_menu_visibility(mut self, handler: impl Fn(bool, &mut App) + 'static) -> Self {
        self.context_menu_visibility = Some(ContextMenuVisibilityHandler(Rc::new(handler)));
        self
    }

    /// Enable or disable the debug status bar. When enabled, a bar is painted
    /// at the bottom of the grid showing click position, scroll offset, and
    /// hovered cell coordinates. Off by default.
    #[must_use]
    pub fn debug_bar(mut self, enabled: bool) -> Self {
        self.debug_bar = enabled;
        self
    }

    /// Group the initial flat-grid rows into expandable sections using the
    /// formatted values in `column`. Invalid indices are ignored at build time.
    #[must_use]
    pub fn group_by_column(mut self, column: usize) -> Self {
        self.grouped_column = Some(column);
        self
    }

    /// Pin the first `n` display columns so they stay in view while the rest
    /// scroll horizontally. Clamped to the column count at build time.
    #[must_use]
    pub fn frozen_columns(mut self, n: usize) -> Self {
        self.frozen_columns = n;
        self
    }

    /// Enable the pivot tab, preconfigured with `config`. The widget renders
    /// a "Grid" / "Pivot" tab bar; the pivot tab shows resizable accordion
    /// controls next to the pivot grid. Pass
    /// [`PivotConfig::default()`] for an unconfigured pivot the user builds
    /// interactively.
    #[must_use]
    pub fn pivot(mut self, config: PivotConfig) -> Self {
        self.pivot = Some(config);
        self
    }

    /// Place the pivot control panel on the left or right side of the grid.
    #[must_use]
    pub fn pivot_sidebar_position(mut self, position: PivotSidebarPosition) -> Self {
        self.pivot_sidebar_position = position;
        self
    }

    /// Build the pivot control panel initially collapsed. Same as
    /// [`Self::pivot_sidebar_mode`] with [`SidebarMode::Collapsed`]
    /// (`true`) or [`SidebarMode::Expanded`] (`false`); the later call wins.
    #[must_use]
    pub fn pivot_sidebar_collapsed(mut self, collapsed: bool) -> Self {
        self.pivot_sidebar_mode = SidebarMode::from_collapsed(collapsed);
        self
    }

    /// Show the pivot control panel expanded (the default), collapsed into
    /// its rail, or not at all ([`SidebarMode::Hidden`]: the pivot grid
    /// takes the full width and the user cannot open the panel).
    #[must_use]
    pub fn pivot_sidebar_mode(mut self, mode: SidebarMode) -> Self {
        self.pivot_sidebar_mode = mode;
        self
    }

    /// Set the initial width of the expanded pivot control panel.
    #[must_use]
    pub fn pivot_sidebar_width(mut self, width: f32) -> Self {
        self.pivot_sidebar_width = width.clamp(MIN_PIVOT_SIDEBAR_WIDTH, MAX_PIVOT_SIDEBAR_WIDTH);
        self
    }

    /// Set the initial height of every row in the pivot view.
    #[must_use]
    pub fn pivot_row_height(mut self, height: f32) -> Self {
        if height.is_finite() {
            self.pivot_row_height = height.max(crate::pivot::state::MIN_PIVOT_ROW_HEIGHT);
        }
        self
    }

    /// Set the initial width of every value column in the pivot view.
    #[must_use]
    pub fn pivot_column_width(mut self, width: f32) -> Self {
        if width.is_finite() {
            self.pivot_column_width = width.max(crate::pivot::state::MIN_PIVOT_COLUMN_WIDTH);
        }
        self
    }

    /// Register a custom right-click menu provider for the pivot view. When
    /// registered, the provider fully controls the pivot's context menu (the
    /// built-in `pivot.*` action ids remain handled by the pivot; compose
    /// them via [`crate::pivot::PivotMenuItem::standard_items`]). Only takes
    /// effect together with [`SqllyDataTableBuilder::pivot`].
    #[must_use]
    pub fn pivot_context_menu_provider(
        mut self,
        provider: impl PivotContextMenuProvider + 'static,
    ) -> Self {
        self.pivot_context_menu_provider = Some(PivotContextMenuProviderHandle::new(provider));
        self
    }

    /// Register a save-configuration action for the pivot view. While
    /// registered, the pivot controls sidebar shows a save button next to
    /// the Layout section that invokes `handler` with the live
    /// [`PivotConfig`] (persist it and pass it back to
    /// [`SqllyDataTableBuilder::pivot`] on the next launch). Without a
    /// handler the button is not rendered. Only takes effect together with
    /// [`SqllyDataTableBuilder::pivot`].
    #[must_use]
    pub fn pivot_save_config(mut self, handler: impl Fn(&PivotConfig, &mut App) + 'static) -> Self {
        self.pivot_save_config_handler = Some(std::rc::Rc::new(handler));
        self
    }

    /// Enable the chart tab, preconfigured with `config`. The widget renders
    /// a "Chart" tab beside Grid/Pivot; the tab shows resizable accordion
    /// controls next to the canvas plot. Pass [`ChartConfig::default()`] for
    /// an auto-detected bar chart.
    #[must_use]
    pub fn chart(mut self, config: ChartConfig) -> Self {
        self.chart = Some(config);
        self
    }

    /// Place the chart control panel on the left or right side of the plot.
    #[must_use]
    pub fn chart_sidebar_position(mut self, position: PivotSidebarPosition) -> Self {
        self.chart_sidebar_position = position;
        self
    }

    /// Build the chart control panel initially collapsed. Same as
    /// [`Self::chart_sidebar_mode`] with [`SidebarMode::Collapsed`]
    /// (`true`) or [`SidebarMode::Expanded`] (`false`); the later call wins.
    #[must_use]
    pub fn chart_sidebar_collapsed(mut self, collapsed: bool) -> Self {
        self.chart_sidebar_mode = SidebarMode::from_collapsed(collapsed);
        self
    }

    /// Show the chart control panel expanded (the default), collapsed into
    /// its rail, or not at all ([`SidebarMode::Hidden`]: the plot takes the
    /// full width and the user cannot open the panel).
    #[must_use]
    pub fn chart_sidebar_mode(mut self, mode: SidebarMode) -> Self {
        self.chart_sidebar_mode = mode;
        self
    }

    /// Offer only the listed views (see
    /// [`SqllyDataTable::set_available_tabs`]). A listed Pivot or Chart
    /// still needs [`Self::pivot`] or [`Self::chart`]. Without this call
    /// every configured view is offered. The widget opens on the first
    /// offered view in Grid, Pivot, Chart order, so `&[GridTab::Chart]`
    /// opens straight onto the chart.
    #[must_use]
    pub fn available_tabs(mut self, tabs: &[GridTab]) -> Self {
        self.available_tabs = Some(normalize_tabs(tabs));
        self
    }

    /// Draw the tab bar (`true`, the default) or leave it out so the active
    /// view fills the widget.
    #[must_use]
    pub fn tab_bar(mut self, visible: bool) -> Self {
        self.tab_bar_visible = visible;
        self
    }

    /// Alias of [`Self::tab_bar`].
    #[must_use]
    pub fn show_tab_bar(self, visible: bool) -> Self {
        self.tab_bar(visible)
    }

    /// Let the user change the active view (`true`, the default) or hold
    /// them to it (see [`SqllyDataTable::set_tab_switching`] for what
    /// happens to drills).
    #[must_use]
    pub fn tab_switching(mut self, enabled: bool) -> Self {
        self.tab_switching = enabled;
        self
    }

    /// Choose which decorative chrome is drawn (default
    /// [`GridChrome::full`]).
    #[must_use]
    pub fn chrome(mut self, chrome: GridChrome) -> Self {
        self.chrome = chrome;
        self
    }

    /// Set the initial width of the expanded chart control panel.
    #[must_use]
    pub fn chart_sidebar_width(mut self, width: f32) -> Self {
        self.chart_sidebar_width = width.clamp(MIN_PIVOT_SIDEBAR_WIDTH, MAX_PIVOT_SIDEBAR_WIDTH);
        self
    }

    /// Register a save-configuration action for the chart view. While
    /// registered, the chart controls sidebar shows a save button next to
    /// the Type section that invokes `handler` with the live
    /// [`ChartConfig`] (persist it and pass it back to
    /// [`SqllyDataTableBuilder::chart`] on the next launch). Without a
    /// handler the button is not rendered. Only takes effect together with
    /// [`SqllyDataTableBuilder::chart`].
    #[must_use]
    pub fn chart_save_config(mut self, handler: impl Fn(&ChartConfig, &mut App) + 'static) -> Self {
        self.chart_save_config_handler = Some(std::rc::Rc::new(handler));
        self
    }

    /// Build the widget inside the supplied [`gpui::App`].
    pub fn build(self, cx: &mut App) -> SqllyDataTable {
        let focus = cx.focus_handle();
        let provider = self.context_menu_provider;
        let row_actions = self.row_actions;
        let context_menu_visibility = self.context_menu_visibility;
        let theme_override = self.theme;
        let theme_family = self.theme_family;
        let debug_bar = self.debug_bar;
        let grouped_column = self.grouped_column;
        let pivot_config = self.pivot;
        let pivot_sidebar_position = self.pivot_sidebar_position;
        let pivot_sidebar_mode = self.pivot_sidebar_mode;
        let pivot_sidebar_width = self.pivot_sidebar_width;
        let pivot_row_height = self.pivot_row_height;
        let pivot_column_width = self.pivot_column_width;
        let frozen_columns = self.frozen_columns;
        let follow_system_appearance = theme_override.is_none();
        let state = cx.new(|cx| {
            let mut s = GridState::new(self.data, self.config, focus.clone());
            s.context_menu_provider = provider;
            s.set_row_actions(row_actions);
            s.context_menu_visibility = context_menu_visibility;
            s.debug_bar_enabled = debug_bar;
            s.set_grouped_column(grouped_column);
            s.set_frozen_columns(frozen_columns);
            s.self_weak = Some(cx.weak_entity());
            if let Some(family) = theme_family {
                s.theme = family.light.clone();
                s.theme_family = family;
            }
            if let Some(theme) = theme_override {
                s.theme = theme;
            }
            s
        });
        let pivot_menu_provider = self.pivot_context_menu_provider;
        let pivot_save_config_handler = self.pivot_save_config_handler;
        let pivot = pivot_config.map(|cfg| {
            build_pivot_parts(
                &state,
                cfg,
                pivot_menu_provider,
                pivot_save_config_handler,
                pivot_row_height,
                pivot_column_width,
                cx,
            )
        });
        let chart_config = self.chart;
        let chart_save_config_handler = self.chart_save_config_handler;
        let chart_sidebar_position = self.chart_sidebar_position;
        let chart_sidebar_mode = self.chart_sidebar_mode;
        let available_tabs = self.available_tabs;
        let tab_bar_visible = self.tab_bar_visible;
        let tab_switching = self.tab_switching;
        let chrome = self.chrome;
        let chart_sidebar_width = self.chart_sidebar_width;
        let chart =
            chart_config.map(|cfg| build_chart_parts(&state, cfg, chart_save_config_handler, cx));
        let mut table = SqllyDataTable {
            state,
            pivot,
            active_tab: GridTab::Grid,
            pivot_locked: false,
            pivot_status: None,
            pivot_sidebar_position,
            pivot_sidebar_mode,
            pivot_sidebar_width,
            pivot_sidebar_resize: None,
            pivot_sidebar_width_dirty: false,
            drill_filter: None,
            chart,
            chart_locked: false,
            chart_status: None,
            chart_sidebar_position,
            chart_sidebar_mode,
            chart_sidebar_width,
            chart_sidebar_resize: None,
            chart_sidebar_width_dirty: false,
            follow_system_appearance,
            appearance_subscription: None,
            row_source: None,
            row_source_drill_handler: None,
            drill_clear_handler: None,
            available_tabs,
            tab_bar_visible,
            tab_switching,
            chrome,
        };
        table.ensure_active_tab_offered();
        table.push_drill_routing(cx);
        table.push_chrome_into_states(cx);
        table
    }
}
