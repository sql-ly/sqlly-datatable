//! Embedding controls: how much of the widget's own chrome is drawn around
//! the data. [`SidebarMode`] covers the pivot and chart control panels;
//! [`GridChrome`] covers the remaining decorative pieces. The tab bar and
//! view locking live on [`crate::SqllyDataTableBuilder`].
//!
//! Notes that say the data on screen is partial, capped, summarized,
//! filtered or stale are not chrome and have no switch here: the chart's
//! "Showing …" note, the "Pivoting… / Charting… N%" progress label, the
//! "couldn't read all of the result rows" failure, the drill banner over a
//! filtered grid, and a locked view's host status stay visible whatever
//! these settings say.

/// How a pivot or chart tab shows its control panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SidebarMode {
    /// The full panel beside the canvas, resizable, with a collapse strip.
    #[default]
    Expanded,
    /// A slim labelled rail where the panel was; clicking it expands the
    /// panel again.
    Collapsed,
    /// No panel, rail or toggle at all: the canvas takes the full width.
    /// Nothing the user does brings the panel back; only the host can, by
    /// changing the mode.
    Hidden,
}

impl SidebarMode {
    /// `Collapsed` for `true`, `Expanded` for `false`: what the older
    /// `*_sidebar_collapsed(bool)` APIs set.
    #[must_use]
    pub const fn from_collapsed(collapsed: bool) -> Self {
        if collapsed {
            Self::Collapsed
        } else {
            Self::Expanded
        }
    }

    /// Whether the full panel is not showing. `Hidden` counts as collapsed,
    /// which is what the older `*_sidebar_collapsed()` getters report.
    #[must_use]
    pub const fn is_collapsed(self) -> bool {
        !matches!(self, Self::Expanded)
    }
}

/// The purely decorative pieces of chrome the widget draws, each on by
/// default. [`GridChrome::none`] turns them all off for an embedded view.
///
/// Honesty notes (partial, capped, summarized, filtered or stale data) are
/// deliberately not listed and always draw; see the [module docs](self).
/// The debug status bar is separate and already off unless
/// [`crate::SqllyDataTableBuilder::debug_bar`] turns it on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct GridChrome {
    /// The chart's legend strip: one swatch per series (or per category for
    /// pie and donut charts) and the "by `<label column>`" tag. The
    /// "Showing …" note that shares the strip is drawn regardless.
    pub chart_legend: bool,
    /// Hints painted when there is nothing to show: the flat grid's
    /// [`crate::GridConfig::empty_text`], the pivot's "No data matches the
    /// current pivot filters." and "Drag fields into Rows, Columns, and
    /// Values" prompts, and the chart's "No rows to chart"-style messages.
    /// Progress and read failures are drawn regardless.
    pub empty_state: bool,
}

impl Default for GridChrome {
    fn default() -> Self {
        Self::full()
    }
}

impl GridChrome {
    /// Every decorative piece on: the widget's normal look.
    #[must_use]
    pub const fn full() -> Self {
        Self {
            chart_legend: true,
            empty_state: true,
        }
    }

    /// Every decorative piece off. Honesty notes still draw.
    #[must_use]
    pub const fn none() -> Self {
        Self {
            chart_legend: false,
            empty_state: false,
        }
    }

    /// This chrome with the chart legend strip on or off.
    #[must_use]
    pub const fn with_chart_legend(mut self, show: bool) -> Self {
        self.chart_legend = show;
        self
    }

    /// This chrome with the empty-state hints on or off.
    #[must_use]
    pub const fn with_empty_state(mut self, show: bool) -> Self {
        self.empty_state = show;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_mode_maps_to_and_from_collapsed() {
        assert_eq!(SidebarMode::from_collapsed(true), SidebarMode::Collapsed);
        assert_eq!(SidebarMode::from_collapsed(false), SidebarMode::Expanded);
        assert!(!SidebarMode::Expanded.is_collapsed());
        assert!(SidebarMode::Collapsed.is_collapsed());
        assert!(
            SidebarMode::Hidden.is_collapsed(),
            "hidden reports collapsed"
        );
        assert_eq!(SidebarMode::default(), SidebarMode::Expanded);
    }

    #[test]
    fn chrome_defaults_to_full_and_builds_fluently() {
        assert_eq!(GridChrome::default(), GridChrome::full());
        let chrome = GridChrome::none().with_chart_legend(true);
        assert!(chrome.chart_legend);
        assert!(!chrome.empty_state);
        assert_eq!(
            GridChrome::full()
                .with_chart_legend(false)
                .with_empty_state(false),
            GridChrome::none()
        );
    }
}

/// The flags `SqllyDataTable` mirrors into the states that paint, and the
/// pivot's menu routing while the user cannot reach the Grid tab.
#[cfg(test)]
mod widget_tests {
    #![allow(clippy::expect_used)]

    use super::{GridChrome, SidebarMode};
    use crate::chart::config::{ChartAggregate, ChartConfig, ChartKind};
    use crate::data::{CellValue, Column, ColumnKind, GridData};
    use crate::pivot::config::PivotConfig;
    use crate::pivot::context_menu::{PivotMenuItem, PIVOT_ACTION_SHOW_SOURCE_ROWS};
    use crate::pivot::paint::PivotPaintData;
    use crate::pivot::state::PivotHitResult;
    use crate::pivot::AggregationFn;
    use crate::{GridTab, SqllyDataTable, SqllyDataTableBuilder};
    use gpui::{point, px, Entity, TestAppContext, VisualTestContext};

    fn data() -> GridData {
        GridData::new(
            vec![
                Column::new("region", ColumnKind::Text, 120.0),
                Column::new("amount", ColumnKind::Integer, 90.0),
            ],
            (0..8)
                .map(|i| {
                    vec![
                        CellValue::Text(if i % 2 == 0 { "East" } else { "West" }.into()),
                        CellValue::Integer(i),
                    ]
                })
                .collect(),
        )
        .expect("rectangular")
    }

    fn table(
        cx: &mut TestAppContext,
        pivot: PivotConfig,
        shape: impl FnOnce(SqllyDataTableBuilder) -> SqllyDataTableBuilder + 'static,
    ) -> (Entity<SqllyDataTable>, &mut VisualTestContext) {
        cx.update(crate::init);
        let (view, cx) = cx.add_window_view(move |_window, cx| {
            shape(
                SqllyDataTable::builder(data())
                    .pivot(pivot)
                    .chart(ChartConfig {
                        kind: ChartKind::Bar,
                        label_column: Some(0),
                        value_columns: vec![1],
                        aggregate: ChartAggregate::Sum,
                        ..ChartConfig::default()
                    }),
            )
            .build(cx)
        });
        cx.run_until_parked();
        (view, cx)
    }

    fn configured() -> PivotConfig {
        PivotConfig {
            row_fields: vec![0],
            value_field: Some(1),
            aggregation: AggregationFn::Sum,
            ..PivotConfig::default()
        }
    }

    /// `(grid empty hint, pivot no-match hint, pivot setup hint, chart
    /// legend, chart empty hint)` as the painters will see them.
    fn flags(view: &Entity<SqllyDataTable>, cx: &mut VisualTestContext) -> [bool; 5] {
        view.read_with(cx, |t, cx| {
            let grid = t.state.read(cx);
            let pivot = PivotPaintData::from_state(t.pivot_state().expect("pivot").read(cx));
            let chart = t.chart_state().expect("chart").read(cx);
            [
                grid.empty_state_hint,
                pivot.empty_state_hint,
                pivot.setup_hint,
                chart.show_legend,
                chart.empty_state_hint,
            ]
        })
    }

    fn redraw(view: &Entity<SqllyDataTable>, cx: &mut VisualTestContext) {
        view.update(cx, |_t, cx| cx.notify());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn chrome_reaches_every_painter(cx: &mut TestAppContext) {
        let (view, cx) = table(cx, PivotConfig::default(), |b| b);
        assert_eq!(flags(&view, cx), [true; 5], "default chrome is full");

        view.update(cx, |t, cx| t.set_chrome(GridChrome::none(), cx));
        assert_eq!(flags(&view, cx), [false; 5]);

        view.update(cx, |t, cx| {
            t.set_chrome(GridChrome::none().with_chart_legend(true), cx);
        });
        assert_eq!(flags(&view, cx), [false, false, false, true, false]);

        // The "drag fields" prompt points at the sidebar, so a hidden
        // sidebar drops it even with full chrome.
        view.update(cx, |t, cx| {
            t.set_chrome(GridChrome::full(), cx);
            t.set_pivot_sidebar_mode(SidebarMode::Hidden);
        });
        redraw(&view, cx);
        assert_eq!(flags(&view, cx), [true, true, false, true, true]);
        view.update(cx, |t, _cx| {
            t.set_pivot_sidebar_mode(SidebarMode::Collapsed)
        });
        redraw(&view, cx);
        assert_eq!(flags(&view, cx), [true; 5]);
    }

    #[gpui::test]
    fn builder_chrome_applies_before_the_first_paint(cx: &mut TestAppContext) {
        let (view, cx) = table(cx, PivotConfig::default(), |b| {
            b.chrome(GridChrome::none().with_empty_state(true))
                .pivot_sidebar_mode(SidebarMode::Hidden)
        });
        assert_eq!(flags(&view, cx), [true, true, false, false, true]);
    }

    /// The pivot's right-click menu on its first value cell.
    fn cell_menu(view: &Entity<SqllyDataTable>, cx: &mut VisualTestContext) -> Vec<String> {
        view.update(cx, |t, cx| {
            t.pivot_state().expect("pivot").update(cx, |p, _cx| {
                p.open_context_menu(
                    PivotHitResult::Cell { row: 0, col: 0 },
                    point(px(10.0), px(10.0)),
                );
                p.menu
                    .as_ref()
                    .map(|m| {
                        m.items
                            .iter()
                            .filter_map(|item| match item {
                                PivotMenuItem::Action { id, .. } => Some(id.clone()),
                                PivotMenuItem::Separator => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            })
        })
    }

    #[gpui::test]
    fn show_source_rows_needs_somewhere_to_go(cx: &mut TestAppContext) {
        let (view, cx) = table(cx, configured(), |b| b);
        view.update(cx, |t, cx| t.set_active_tab(GridTab::Pivot, cx));
        assert!(
            cell_menu(&view, cx).contains(&PIVOT_ACTION_SHOW_SOURCE_ROWS.to_owned()),
            "default: drills land on the Grid tab"
        );

        view.update(cx, |t, cx| t.set_tab_switching(false, cx));
        assert!(
            !cell_menu(&view, cx).contains(&PIVOT_ACTION_SHOW_SOURCE_ROWS.to_owned()),
            "locked with no host handler: the item would do nothing"
        );

        view.update(cx, |t, cx| {
            t.set_row_source_drill_handler(Some(std::rc::Rc::new(|_drill, _cx| {})), cx);
        });
        assert!(
            cell_menu(&view, cx).contains(&PIVOT_ACTION_SHOW_SOURCE_ROWS.to_owned()),
            "locked with a host handler: the host takes the drill"
        );
    }
}
