//! The chart sidebar driven through real clicks.
#![allow(clippy::expect_used)]

use gpui::{Modifiers, TestAppContext, VisualTestContext};
use sqlly_datatable::{
    CellValue, ChartConfig, ChartKind, Column, ColumnKind, GridData, GridTab, SqllyDataTable,
};

fn data() -> GridData {
    GridData::new(
        vec![
            Column::new("name", ColumnKind::Text, 120.0),
            Column::new("score", ColumnKind::Integer, 90.0),
        ],
        ["a", "b", "c"]
            .iter()
            .enumerate()
            .map(|(i, name)| {
                vec![
                    CellValue::Text((*name).into()),
                    CellValue::Integer(i as i64 + 1),
                ]
            })
            .collect(),
    )
    .expect("rectangular")
}

fn redraw(cx: &mut VisualTestContext) {
    cx.update(|window, _cx| window.refresh());
    cx.run_until_parked();
}

fn chart_table(
    cx: &mut TestAppContext,
    config: ChartConfig,
) -> (gpui::Entity<SqllyDataTable>, &mut VisualTestContext) {
    // The sidebar draws gpui-component widgets, which need its theme.
    cx.update(sqlly_datatable::init);
    let (view, cx) = cx.add_window_view(move |_window, cx| {
        SqllyDataTable::builder(data()).chart(config).build(cx)
    });
    view.update(cx, |table, cx| {
        table.set_active_tab(GridTab::Chart, cx);
        cx.notify();
    });
    redraw(cx);
    (view, cx)
}

/// Clicking "Copy SVG" exports from inside the state's own update; reading
/// the state entity again there used to panic with a GPUI double lease.
#[gpui::test]
fn copy_svg_row_puts_the_chart_on_the_clipboard(cx: &mut TestAppContext) {
    let (view, cx) = chart_table(cx, ChartConfig::default());
    // Collapse the Data section so the Export rows sit inside the window.
    let data = cx
        .debug_bounds("datatable-chart-section-data")
        .expect("the Data section header is drawn");
    cx.simulate_click(data.center(), Modifiers::none());
    redraw(cx);
    let row = cx
        .debug_bounds("datatable-chart-action-chart-copy-svg")
        .expect("the Copy SVG row is drawn");
    let viewport = cx.update(|window, _cx| window.viewport_size());
    assert!(row.bottom() < viewport.height, "{row:?} is on screen");
    cx.simulate_click(row.center(), Modifiers::none());
    redraw(cx);
    let svg = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("the clipboard holds the export");
    assert!(svg.starts_with("<svg"), "{svg}");
    assert!(svg.ends_with("</svg>"));
    assert!(svg.contains(">score<"), "the legend names the series");

    // Same document as the state exports directly.
    let expected = view.read_with(cx, |table, cx| {
        table.chart_state().expect("chart").read(cx).svg()
    });
    assert_eq!(Some(svg), expected);
}

/// Picking a kind in the sidebar switches the chart; element ids no longer
/// depend on localized labels.
#[gpui::test]
fn kind_buttons_switch_the_chart(cx: &mut TestAppContext) {
    let (view, cx) = chart_table(cx, ChartConfig::default());
    let kind = |view: &gpui::Entity<SqllyDataTable>, cx: &mut VisualTestContext| {
        view.read_with(cx, |table, cx| {
            table.chart_state().expect("chart").read(cx).config.kind
        })
    };
    assert_eq!(kind(&view, cx), ChartKind::Bar);
    let line = cx
        .debug_bounds("datatable-chart-kind-1")
        .expect("the Line button is drawn");
    cx.simulate_click(line.center(), Modifiers::none());
    redraw(cx);
    assert_eq!(kind(&view, cx), ChartKind::Line);
}
