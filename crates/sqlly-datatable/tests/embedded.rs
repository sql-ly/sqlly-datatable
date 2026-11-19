//! Embedding a single grid, pivot or chart with no chrome: sidebar modes,
//! the tab bar, view locking, available views, and the decorative chrome
//! switches. Layout assertions read the bounds the widgets actually painted
//! into and the test-build debug selectors the widget tags its chrome with.

#![allow(clippy::expect_used)]

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{point, px, Modifiers, MouseButton, TestAppContext, VisualTestContext};
use sqlly_datatable::{
    AggregationFn, CellValue, ChartAggregate, ChartConfig, ChartKind, ChartOrder, Column,
    ColumnKind, GridChrome, GridData, GridTab, PivotConfig, RowSourceDrill, SidebarMode,
    SqllyDataTable, SqllyDataTableBuilder,
};

const REGIONS: [&str; 4] = ["East", "West", "North", "South"];

fn data() -> GridData {
    GridData::new(
        vec![
            Column::new("region", ColumnKind::Text, 120.0),
            Column::new("amount", ColumnKind::Integer, 90.0),
        ],
        (0..24)
            .map(|i| {
                vec![
                    CellValue::Text(REGIONS[i % REGIONS.len()].into()),
                    CellValue::Integer(i as i64 + 1),
                ]
            })
            .collect(),
    )
    .expect("rectangular data")
}

fn pivot_config() -> PivotConfig {
    PivotConfig {
        row_fields: vec![0],
        value_field: Some(1),
        aggregation: AggregationFn::Sum,
        ..PivotConfig::default()
    }
}

fn chart_config() -> ChartConfig {
    ChartConfig {
        kind: ChartKind::Bar,
        label_column: Some(0),
        value_columns: vec![1],
        aggregate: ChartAggregate::Sum,
        order: ChartOrder::ValueDescending,
        ..ChartConfig::default()
    }
}

/// A grid with both the pivot and chart tabs, shaped by `shape`.
fn table(
    cx: &mut TestAppContext,
    shape: impl FnOnce(SqllyDataTableBuilder) -> SqllyDataTableBuilder + 'static,
) -> (gpui::Entity<SqllyDataTable>, &mut VisualTestContext) {
    // The tabs draw gpui-component widgets, which need its theme.
    cx.update(sqlly_datatable::init);
    let (view, cx) = cx.add_window_view(move |_window, cx| {
        shape(
            SqllyDataTable::builder(data())
                .pivot(pivot_config())
                .chart(chart_config()),
        )
        .build(cx)
    });
    redraw(cx);
    (view, cx)
}

/// Repaint the window and settle.
fn redraw(cx: &mut VisualTestContext) {
    cx.update(|window, _cx| window.refresh());
    cx.run_until_parked();
}

fn viewport_width(cx: &mut VisualTestContext) -> f32 {
    cx.update(|window, _cx| f32::from(window.viewport_size().width))
}

fn pivot_bounds(view: &gpui::Entity<SqllyDataTable>, cx: &mut VisualTestContext) -> (f32, f32) {
    view.read_with(cx, |t, cx| {
        let b = t.pivot_state().expect("pivot").read(cx).bounds;
        (f32::from(b.origin.x), f32::from(b.size.width))
    })
}

fn chart_bounds(view: &gpui::Entity<SqllyDataTable>, cx: &mut VisualTestContext) -> (f32, f32) {
    view.read_with(cx, |t, cx| {
        let b = t.chart_state().expect("chart").read(cx).bounds();
        (f32::from(b.origin.x), f32::from(b.size.width))
    })
}

fn activate(view: &gpui::Entity<SqllyDataTable>, cx: &mut VisualTestContext, tab: GridTab) {
    view.update(cx, |t, cx| {
        t.set_active_tab(tab, cx);
        cx.notify();
    });
    redraw(cx);
}

fn capture_drills(
    view: &gpui::Entity<SqllyDataTable>,
    cx: &mut VisualTestContext,
) -> Rc<RefCell<Vec<RowSourceDrill>>> {
    let drills = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&drills);
    view.update(cx, |t, cx| {
        t.set_row_source_drill_handler(
            Some(Rc::new(move |drill, _cx| sink.borrow_mut().push(drill))),
            cx,
        );
    });
    drills
}

/// Click the chart canvas until a mark answers.
fn click_any_mark(view: &gpui::Entity<SqllyDataTable>, cx: &mut VisualTestContext) -> bool {
    view.update(cx, |t, cx| {
        let chart = t.chart_state().expect("chart").clone();
        chart.update(cx, |c, _cx| {
            for y in (0..800).step_by(4) {
                for x in (0..1600).step_by(4) {
                    if c.request_navigate_at(x as f32, y as f32) {
                        return true;
                    }
                }
            }
            false
        })
    })
}

// ----------------------------------------------------------------------
// Default behaviour (regression)
// ----------------------------------------------------------------------

#[gpui::test]
fn default_builder_keeps_the_tabbed_layout(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| b);
    view.read_with(cx, |t, _cx| {
        assert_eq!(t.active_tab(), GridTab::Grid);
        assert_eq!(
            t.available_tabs(),
            vec![GridTab::Grid, GridTab::Pivot, GridTab::Chart]
        );
        assert!(t.tab_bar_visible());
        assert!(t.tab_switching());
        assert_eq!(t.chrome(), GridChrome::full());
        assert_eq!(t.pivot_sidebar_mode(), SidebarMode::Expanded);
        assert_eq!(t.chart_sidebar_mode(), SidebarMode::Expanded);
        assert!(!t.pivot_sidebar_collapsed());
        assert!(!t.chart_sidebar_collapsed());
    });
    assert!(cx.debug_bounds("datatable-tab-bar").is_some());
    assert!(cx.debug_bounds("datatable-tab-grid").is_some());
    assert!(cx.debug_bounds("datatable-tab-pivot").is_some());
    assert!(cx.debug_bounds("datatable-tab-chart").is_some());

    // A tab click still switches views.
    let pivot_tab = cx.debug_bounds("datatable-tab-pivot").expect("pivot tab");
    cx.simulate_click(pivot_tab.center(), Modifiers::none());
    redraw(cx);
    view.read_with(cx, |t, _cx| assert_eq!(t.active_tab(), GridTab::Pivot));

    // Expanded sidebar: the collapse strip is drawn, the rail is not, and
    // the pivot grid starts right of the panel.
    assert!(cx.debug_bounds("pivot-sidebar-toggle").is_some());
    assert!(cx.debug_bounds("pivot-sidebar-rail").is_none());
    let (x, _) = pivot_bounds(&view, cx);
    assert!(x >= 180.0, "pivot grid sits beside the panel, x = {x}");
}

#[gpui::test]
fn default_pivot_drill_still_lands_on_the_filtered_grid(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| b);
    activate(&view, cx, GridTab::Pivot);
    view.update(cx, |t, cx| {
        t.pivot_state().expect("pivot").update(cx, |p, cx| {
            p.request_drill_down(0, 0);
            cx.notify();
        });
        cx.notify();
    });
    redraw(cx);
    view.read_with(cx, |t, cx| {
        assert_eq!(t.active_tab(), GridTab::Grid);
        assert!(t.drill_filter().is_some());
        assert_eq!(t.state.read(cx).display_row_count(), 6);
    });
    assert!(cx.debug_bounds("datatable-drill-banner").is_some());
}

// ----------------------------------------------------------------------
// Sidebar modes
// ----------------------------------------------------------------------

#[gpui::test]
fn hidden_pivot_sidebar_gives_the_pivot_the_full_width(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| b.pivot_sidebar_mode(SidebarMode::Hidden));
    activate(&view, cx, GridTab::Pivot);
    assert!(cx.debug_bounds("pivot-sidebar-rail").is_none());
    assert!(cx.debug_bounds("pivot-sidebar-toggle").is_none());
    let width = viewport_width(cx);
    let (x, w) = pivot_bounds(&view, cx);
    assert_eq!(x, 0.0);
    assert_eq!(w, width, "the pivot grid spans the whole window");
}

#[gpui::test]
fn collapsed_pivot_sidebar_keeps_its_rail(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| b.pivot_sidebar_mode(SidebarMode::Collapsed));
    activate(&view, cx, GridTab::Pivot);
    let rail = cx.debug_bounds("pivot-sidebar-rail").expect("rail drawn");
    assert!(cx.debug_bounds("pivot-sidebar-toggle").is_none());
    let (x, _) = pivot_bounds(&view, cx);
    assert_eq!(x, f32::from(rail.size.width), "pivot starts after the rail");

    // Clicking the rail expands the panel, as before.
    cx.simulate_click(rail.center(), Modifiers::none());
    redraw(cx);
    view.read_with(cx, |t, _cx| {
        assert_eq!(t.pivot_sidebar_mode(), SidebarMode::Expanded);
    });
    assert!(cx.debug_bounds("pivot-sidebar-toggle").is_some());
}

#[gpui::test]
fn hidden_chart_sidebar_gives_the_chart_the_full_width(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| b.chart_sidebar_mode(SidebarMode::Hidden));
    activate(&view, cx, GridTab::Chart);
    assert!(cx.debug_bounds("chart-sidebar-rail").is_none());
    assert!(cx.debug_bounds("chart-sidebar-toggle").is_none());
    let width = viewport_width(cx);
    let (x, w) = chart_bounds(&view, cx);
    assert_eq!(x, 0.0);
    assert_eq!(w, width, "the chart spans the whole window");

    // Collapsed and expanded are unchanged.
    view.update(cx, |t, cx| {
        t.set_chart_sidebar_mode(SidebarMode::Collapsed);
        cx.notify();
    });
    redraw(cx);
    let rail = cx.debug_bounds("chart-sidebar-rail").expect("rail drawn");
    assert_eq!(chart_bounds(&view, cx).0, f32::from(rail.size.width));
    view.update(cx, |t, cx| {
        t.set_chart_sidebar_mode(SidebarMode::Expanded);
        cx.notify();
    });
    redraw(cx);
    assert!(cx.debug_bounds("chart-sidebar-toggle").is_some());
    assert!(chart_bounds(&view, cx).0 >= 180.0);
}

#[gpui::test]
fn clicks_where_the_rail_was_do_not_bring_a_hidden_sidebar_back(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| {
        b.pivot_sidebar_mode(SidebarMode::Hidden)
            .chart_sidebar_mode(SidebarMode::Hidden)
    });
    for tab in [GridTab::Pivot, GridTab::Chart] {
        activate(&view, cx, tab);
        for x in [2.0, 10.0, 20.0, 30.0] {
            cx.simulate_click(point(px(x), px(300.0)), Modifiers::none());
            cx.simulate_mouse_down(
                point(px(x), px(300.0)),
                MouseButton::Right,
                Modifiers::none(),
            );
        }
        cx.simulate_keystrokes("escape tab enter");
        redraw(cx);
    }
    view.read_with(cx, |t, _cx| {
        assert_eq!(t.pivot_sidebar_mode(), SidebarMode::Hidden);
        assert_eq!(t.chart_sidebar_mode(), SidebarMode::Hidden);
    });
}

#[gpui::test]
fn bool_sidebar_apis_map_onto_modes(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| {
        b.pivot_sidebar_mode(SidebarMode::Hidden)
            .chart_sidebar_collapsed(true)
    });
    view.update(cx, |t, _cx| {
        assert!(t.pivot_sidebar_collapsed(), "hidden reports collapsed");
        assert_eq!(t.pivot_sidebar_mode(), SidebarMode::Hidden);
        assert!(t.chart_sidebar_collapsed());
        assert_eq!(t.chart_sidebar_mode(), SidebarMode::Collapsed);

        t.set_pivot_sidebar_collapsed(false);
        assert_eq!(t.pivot_sidebar_mode(), SidebarMode::Expanded);
        t.set_pivot_sidebar_collapsed(true);
        assert_eq!(t.pivot_sidebar_mode(), SidebarMode::Collapsed);
        t.set_chart_sidebar_mode(SidebarMode::Hidden);
        assert!(t.chart_sidebar_collapsed());
        t.set_chart_sidebar_collapsed(false);
        assert_eq!(t.chart_sidebar_mode(), SidebarMode::Expanded);
    });
}

#[gpui::test]
fn builder_sidebar_calls_last_one_wins(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| {
        b.pivot_sidebar_mode(SidebarMode::Hidden)
            .pivot_sidebar_collapsed(false)
            .chart_sidebar_collapsed(true)
            .chart_sidebar_mode(SidebarMode::Hidden)
    });
    view.read_with(cx, |t, _cx| {
        assert_eq!(t.pivot_sidebar_mode(), SidebarMode::Expanded);
        assert_eq!(t.chart_sidebar_mode(), SidebarMode::Hidden);
    });
}

// ----------------------------------------------------------------------
// Tab bar and view locking
// ----------------------------------------------------------------------

#[gpui::test]
fn hidden_tab_bar_leaves_only_the_view(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| b.tab_bar(false));
    assert!(cx.debug_bounds("datatable-tab-bar").is_none());
    assert!(cx.debug_bounds("datatable-tab-pivot").is_none());
    let grid_top = view.read_with(cx, |t, cx| f32::from(t.state.read(cx).bounds.origin.y));
    assert_eq!(grid_top, 0.0, "the grid starts at the top edge");

    view.update(cx, |t, cx| {
        assert!(!t.tab_bar_visible());
        t.set_tab_bar_visible(true);
        cx.notify();
    });
    redraw(cx);
    assert!(cx.debug_bounds("datatable-tab-bar").is_some());
}

#[gpui::test]
fn show_tab_bar_is_the_same_switch(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| b.show_tab_bar(false));
    assert!(cx.debug_bounds("datatable-tab-bar").is_none());
    view.read_with(cx, |t, _cx| assert!(!t.tab_bar_visible()));
}

#[gpui::test]
fn switching_off_ignores_tab_clicks_and_keys_but_not_the_host(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| b.tab_switching(false));
    for selector in ["datatable-tab-pivot", "datatable-tab-chart"] {
        let tab = cx.debug_bounds(selector).expect("tab drawn");
        cx.simulate_click(tab.center(), Modifiers::none());
        redraw(cx);
        view.read_with(cx, |t, _cx| assert_eq!(t.active_tab(), GridTab::Grid));
    }
    cx.simulate_keystrokes("tab ctrl-tab cmd-1 cmd-2 enter");
    redraw(cx);
    view.read_with(cx, |t, _cx| {
        assert_eq!(t.active_tab(), GridTab::Grid);
        assert!(!t.tab_switching());
    });

    // The host still switches.
    activate(&view, cx, GridTab::Chart);
    view.read_with(cx, |t, _cx| assert_eq!(t.active_tab(), GridTab::Chart));
    let grid_tab = cx.debug_bounds("datatable-tab-grid").expect("grid tab");
    cx.simulate_click(grid_tab.center(), Modifiers::none());
    redraw(cx);
    view.read_with(cx, |t, _cx| assert_eq!(t.active_tab(), GridTab::Chart));

    // Turning it back on restores clicks.
    view.update(cx, |t, cx| t.set_tab_switching(true, cx));
    redraw(cx);
    cx.simulate_click(grid_tab.center(), Modifiers::none());
    redraw(cx);
    view.read_with(cx, |t, _cx| assert_eq!(t.active_tab(), GridTab::Grid));
}

#[gpui::test]
fn locked_view_pivot_drill_stays_put_without_a_host_handler(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| b.tab_switching(false));
    activate(&view, cx, GridTab::Pivot);
    view.update(cx, |t, cx| {
        t.pivot_state().expect("pivot").update(cx, |p, cx| {
            p.request_drill_down(0, 0);
            cx.notify();
        });
        cx.notify();
    });
    redraw(cx);
    view.read_with(cx, |t, cx| {
        assert_eq!(t.active_tab(), GridTab::Pivot, "no jump to Rows");
        assert_eq!(t.drill_filter(), None);
        assert_eq!(
            t.state.read(cx).display_row_count(),
            24,
            "the hidden grid was not filtered behind the user's back"
        );
    });
}

#[gpui::test]
fn locked_view_pivot_drill_goes_to_the_host_handler(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| b.tab_switching(false));
    let drills = capture_drills(&view, cx);
    activate(&view, cx, GridTab::Pivot);
    view.update(cx, |t, cx| {
        t.pivot_state().expect("pivot").update(cx, |p, cx| {
            p.request_drill_down(0, 0);
            cx.notify();
        });
        cx.notify();
    });
    redraw(cx);
    view.read_with(cx, |t, _cx| assert_eq!(t.active_tab(), GridTab::Pivot));
    let drills = drills.borrow();
    assert_eq!(drills.len(), 1, "the host got the drill");
    assert_eq!(drills[0].label(), "region = East");
    let rows = data().rows;
    assert_eq!(rows.iter().filter(|r| drills[0].matches(r)).count(), 6);
}

#[gpui::test]
fn locked_view_chart_marks_go_to_the_host_or_nowhere(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| b.tab_switching(false));
    activate(&view, cx, GridTab::Chart);
    view.read_with(cx, |t, cx| {
        assert!(!t.chart_state().expect("chart").read(cx).marks_clickable());
    });
    assert!(!click_any_mark(&view, cx), "no handler: marks are inert");
    redraw(cx);
    view.read_with(cx, |t, _cx| assert_eq!(t.active_tab(), GridTab::Chart));

    let drills = capture_drills(&view, cx);
    redraw(cx);
    view.read_with(cx, |t, cx| {
        assert!(t.chart_state().expect("chart").read(cx).marks_clickable());
    });
    assert!(click_any_mark(&view, cx), "a bar answers");
    redraw(cx);
    view.read_with(cx, |t, cx| {
        assert_eq!(t.active_tab(), GridTab::Chart);
        assert_eq!(t.state.read(cx).selection, sqlly_datatable::Selection::None);
    });
    let drills = drills.borrow();
    assert_eq!(drills.len(), 1);
    assert!(drills[0].label().starts_with("region = "));
}

// ----------------------------------------------------------------------
// Available views
// ----------------------------------------------------------------------

#[gpui::test]
fn available_tabs_leave_views_out(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| b.available_tabs(&[GridTab::Chart, GridTab::Grid]));
    view.update(cx, |t, cx| {
        assert_eq!(t.available_tabs(), vec![GridTab::Grid, GridTab::Chart]);
        assert!(!t.is_tab_available(GridTab::Pivot));
        t.set_active_tab(GridTab::Pivot, cx);
        assert_eq!(t.active_tab(), GridTab::Grid, "pivot cannot be activated");
        t.set_active_tab(GridTab::Chart, cx);
        assert_eq!(t.active_tab(), GridTab::Chart);
    });
    redraw(cx);
    assert!(cx.debug_bounds("datatable-tab-pivot").is_none());
    assert!(cx.debug_bounds("datatable-tab-chart").is_some());

    // Taking away the active view moves to the first offered one.
    view.update(cx, |t, cx| {
        t.set_available_tabs(Some(&[GridTab::Grid, GridTab::Pivot]), cx);
        assert_eq!(t.active_tab(), GridTab::Grid);
        t.set_available_tabs(None, cx);
        assert_eq!(
            t.available_tabs(),
            vec![GridTab::Grid, GridTab::Pivot, GridTab::Chart]
        );
    });
}

#[gpui::test]
fn a_single_available_view_opens_on_it(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| b.available_tabs(&[GridTab::Pivot]));
    view.read_with(cx, |t, _cx| {
        assert_eq!(t.active_tab(), GridTab::Pivot);
        assert_eq!(t.available_tabs(), vec![GridTab::Pivot]);
    });
    assert!(cx.debug_bounds("datatable-tab-grid").is_none());

    // No Rows view to drill into, even with switching on.
    view.update(cx, |t, cx| {
        t.pivot_state().expect("pivot").update(cx, |p, cx| {
            p.request_drill_down(0, 0);
            cx.notify();
        });
        cx.notify();
    });
    redraw(cx);
    view.read_with(cx, |t, _cx| {
        assert_eq!(t.active_tab(), GridTab::Pivot);
        assert_eq!(t.drill_filter(), None);
    });

    // Disabling the only view falls back to the flat grid.
    view.update(cx, |t, _cx| {
        t.disable_pivot();
        assert_eq!(t.active_tab(), GridTab::Grid);
    });
}

#[gpui::test]
fn an_embedded_pivot_follows_appended_rows(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| {
        b.available_tabs(&[GridTab::Pivot])
            .tab_bar(false)
            .tab_switching(false)
    });
    let before = view.read_with(cx, |t, cx| {
        t.pivot_state()
            .expect("pivot")
            .read(cx)
            .visible_rows()
            .len()
    });
    view.update(cx, |t, cx| {
        t.state.update(cx, |g, cx| {
            g.append_rows(vec![vec![
                CellValue::Text("Central".into()),
                CellValue::Integer(5),
            ]])
            .expect("append");
            cx.notify();
        });
        cx.notify();
    });
    redraw(cx);
    let after = view.read_with(cx, |t, cx| {
        t.pivot_state()
            .expect("pivot")
            .read(cx)
            .visible_rows()
            .len()
    });
    assert_eq!(
        after,
        before + 1,
        "the new region shows without a tab switch"
    );
}

// ----------------------------------------------------------------------
// Chrome and honesty notes
// ----------------------------------------------------------------------

#[gpui::test]
fn chrome_off_hides_the_legend_but_keeps_the_showing_note(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| {
        b.available_tabs(&[GridTab::Chart])
            .tab_bar(false)
            .chart_sidebar_mode(SidebarMode::Hidden)
            .chrome(GridChrome::none())
    });
    view.update(cx, |t, cx| {
        t.chart_state().expect("chart").update(cx, |c, cx| {
            c.set_config(ChartConfig {
                top_n: 2,
                ..chart_config()
            });
            cx.notify();
        });
        assert!(
            t.chart_state()
                .expect("chart")
                .read(cx)
                .truncation_note()
                .is_some(),
            "four regions capped at two"
        );
        cx.notify();
    });
    redraw(cx);
    assert!(cx.debug_bounds("datatable-chart-legend").is_none());
    assert!(
        cx.debug_bounds("datatable-chart-note").is_some(),
        "the capped-categories note is never hidden"
    );

    view.update(cx, |t, cx| {
        t.set_chrome(GridChrome::full(), cx);
        cx.notify();
    });
    redraw(cx);
    assert!(cx.debug_bounds("datatable-chart-legend").is_some());
    assert!(cx.debug_bounds("datatable-chart-note").is_some());
}

#[gpui::test]
fn a_locked_embedded_pivot_shows_the_host_status(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| {
        b.available_tabs(&[GridTab::Pivot])
            .tab_bar(false)
            .tab_switching(false)
            .pivot_sidebar_mode(SidebarMode::Hidden)
            .chrome(GridChrome::none())
    });
    assert!(cx.debug_bounds("datatable-status-pill").is_none());
    view.update(cx, |t, cx| {
        t.set_pivot_locked(true, Some("Loading".into()));
        assert_eq!(
            t.active_tab(),
            GridTab::Pivot,
            "no Rows view to fall back to"
        );
        cx.notify();
    });
    redraw(cx);
    assert!(
        cx.debug_bounds("datatable-status-pill").is_some(),
        "the stale-pivot status shows with the tab bar and chrome off"
    );
    view.update(cx, |t, cx| {
        t.set_pivot_locked(false, None);
        cx.notify();
    });
    redraw(cx);
    assert!(cx.debug_bounds("datatable-status-pill").is_none());
}

#[gpui::test]
fn a_host_drill_banner_still_shows_with_chrome_off(cx: &mut TestAppContext) {
    let (view, cx) = table(cx, |b| {
        b.tab_bar(false)
            .tab_switching(false)
            .chrome(GridChrome::none())
    });
    view.update(cx, |t, cx| {
        t.show_row_source_drill("region = East".into(), Rc::new(|_cx| {}));
        cx.notify();
    });
    redraw(cx);
    assert!(cx.debug_bounds("datatable-drill-banner").is_some());
}
