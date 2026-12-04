//! `PivotState` behavior through the public API: which interactions re-run
//! the engine and which only re-flatten or repaint, large in-memory sources
//! pivoting in the background, and sort keys surviving recomputes.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use gpui::{point, px, TestAppContext};
use sqlly_datatable::pivot::{compute_pivot, PivotSortKey, BACKGROUND_PIVOT_MIN_ROWS, TOTAL_KEY};
use sqlly_datatable::{
    AggregationFn, CellValue, Column, ColumnKind, GridConfig, GridData, GridTab, KeyBindings,
    PivotConfig, PivotState, PivotZone, SortDirection, SqllyDataTable, TextAlignment,
};

fn columns() -> Vec<Column> {
    vec![
        Column::new("region", ColumnKind::Text, 100.0),
        Column::new("year", ColumnKind::Integer, 80.0),
        Column::new("amount", ColumnKind::Integer, 100.0),
    ]
}

fn row(region: &str, year: i64, amount: i64) -> Vec<CellValue> {
    vec![
        CellValue::Text(region.into()),
        CellValue::Integer(year),
        CellValue::Integer(amount),
    ]
}

fn ledger() -> Vec<Vec<CellValue>> {
    vec![
        row("Europe", 2023, 10),
        row("Europe", 2024, 20),
        row("Asia", 2023, 7),
        row("Asia", 2024, 3),
        row("Asia", 2025, 1),
        row("Africa", 2025, 40),
    ]
}

fn region_by_year() -> PivotConfig {
    PivotConfig {
        row_fields: vec![0],
        column_fields: vec![1],
        value_field: Some(2),
        aggregation: AggregationFn::Sum,
        ..PivotConfig::default()
    }
}

fn pivot(cx: &TestAppContext, rows: Vec<Vec<CellValue>>, config: PivotConfig) -> PivotState {
    let focus = cx.update(|cx| cx.focus_handle());
    let columns = columns();
    let formats = GridConfig::default().resolve_all(&columns);
    PivotState::new(
        columns,
        Arc::new(rows),
        formats,
        config,
        KeyBindings::default(),
        focus,
    )
}

/// Labels of the visible leaf rows, top to bottom.
fn row_labels(p: &PivotState) -> Vec<String> {
    p.visible_rows()
        .iter()
        .filter(|r| r.key != TOTAL_KEY)
        .map(|r| p.row_label(r))
        .collect()
}

/// The column node grouping `year`.
fn col_key(p: &PivotState, year: i64) -> usize {
    p.result
        .col_nodes
        .iter()
        .position(|n| n.sort_key == CellValue::Integer(year))
        .expect("column group")
}

#[gpui::test]
fn sort_by_column_follows_its_path_across_recomputes(cx: &mut TestAppContext) {
    let mut p = pivot(cx, ledger(), region_by_year());
    // Sort rows by the 2025 column (not the total): Asia=1 < Africa=40,
    // Europe has none (blank sorts first).
    let y2025 = col_key(&p, 2025);
    p.cycle_sort_by_column(y2025);
    assert_eq!(row_labels(&p), ["Europe", "Asia", "Africa"]);

    // Reversing the source creates the column groups in a different order,
    // so "2025" gets a different node id after the recompute.
    let mut reversed = ledger();
    reversed.reverse();
    p.set_source(columns(), Arc::new(reversed));
    let moved = col_key(&p, 2025);
    assert_ne!(moved, y2025, "column node ids were reassigned");
    assert_eq!(
        p.sort,
        Some((PivotSortKey::RowsByColumn(moved), SortDirection::Ascending)),
        "the sort still targets the 2025 column"
    );
    assert_eq!(row_labels(&p), ["Europe", "Asia", "Africa"]);

    // When the column disappears, the sort falls back to canonical order
    // instead of reading whatever column now has that id.
    let without_2025: Vec<_> = ledger()
        .into_iter()
        .filter(|r| r[1] != CellValue::Integer(2025))
        .collect();
    p.set_source(columns(), Arc::new(without_2025));
    assert_eq!(p.sort, None);
    assert_eq!(row_labels(&p), ["Asia", "Europe"]);
}

#[gpui::test]
fn presentation_toggles_reflatten_without_recomputing(cx: &mut TestAppContext) {
    let mut p = pivot(cx, ledger(), region_by_year());
    let result = Arc::clone(&p.result);
    let rows_before = p.visible_rows().len();
    let cols_before = p.visible_cols().len();

    p.set_show_row_grand_total(false);
    assert_eq!(p.visible_rows().len(), rows_before - 1);
    p.set_show_column_grand_total(false);
    assert_eq!(p.visible_cols().len(), cols_before - 1);
    p.set_show_row_subtotals(false);
    p.set_show_column_subtotals(true);
    p.set_flat_rows(true);
    assert!(!p.config.show_row_grand_total);
    assert!(p.config.flat_rows);

    assert!(
        Arc::ptr_eq(&result, &p.result),
        "no engine recompute for presentation-only options"
    );
}

#[gpui::test]
fn format_dialog_only_recomputes_when_labels_change(cx: &mut TestAppContext) {
    let mut p = pivot(cx, ledger(), region_by_year());
    let anchor = point(px(0.0), px(0.0));

    // Value-cell formats are display-only.
    let result = Arc::clone(&p.result);
    p.open_format_dialog(2, PivotZone::Values, anchor);
    p.update_format_dialog(|f| f.decimals = 3);
    assert_eq!(p.value_format().number.decimals, 3);
    p.update_format_dialog(|f| f.thousands_separator = !f.thousands_separator);
    p.reset_format_dialog();
    assert!(Arc::ptr_eq(&result, &p.result));

    // A row field's alignment changes no label text.
    p.open_format_dialog(1, PivotZone::Columns, anchor);
    p.update_format_dialog(|f| f.alignment = TextAlignment::Center);
    assert_eq!(
        p.label_format(1).expect("format").number.alignment,
        TextAlignment::Center
    );
    assert!(Arc::ptr_eq(&result, &p.result));

    // Toggling thousands separators changes the year labels: regroup.
    let before = p.result.col_nodes[0].label.clone();
    p.update_format_dialog(|f| f.thousands_separator = !f.thousands_separator);
    assert!(!Arc::ptr_eq(&result, &p.result));
    assert_ne!(p.result.col_nodes[0].label, before);
}

#[gpui::test]
fn label_sort_skips_work_when_already_canonical(cx: &mut TestAppContext) {
    let mut p = pivot(cx, ledger(), region_by_year());
    // A paint snapshot holding the result would force a copy-on-write.
    let snapshot = Arc::clone(&p.result);
    p.cycle_label_sort(); // ascending == canonical
    assert!(
        Arc::ptr_eq(&snapshot, &p.result),
        "no copy for a no-op sort"
    );
    assert_eq!(row_labels(&p), ["Africa", "Asia", "Europe"]);

    p.cycle_label_sort(); // descending
    assert_eq!(row_labels(&p), ["Europe", "Asia", "Africa"]);
    p.cycle_label_sort(); // back to canonical
    assert_eq!(row_labels(&p), ["Africa", "Asia", "Europe"]);
    // The snapshot never changed under the reader.
    let roots: Vec<&str> = snapshot
        .row_roots
        .iter()
        .map(|&r| snapshot.row_nodes[r].label.as_str())
        .collect();
    assert_eq!(roots, ["Africa", "Asia", "Europe"]);
}

#[gpui::test]
fn small_in_memory_sources_pivot_synchronously(cx: &mut TestAppContext) {
    let p = pivot(cx, ledger(), region_by_year());
    assert!(!p.is_scanning());
    assert_eq!(p.result.source_row_count, 6);
    assert_eq!(p.result.grand_total, CellValue::Integer(81));
}

fn big_rows() -> Vec<Vec<CellValue>> {
    let regions = ["North", "South", "East", "West"];
    (0..BACKGROUND_PIVOT_MIN_ROWS + 1_000)
        .map(|i| {
            row(
                regions[i % regions.len()],
                2020 + i64::try_from(i % 5).expect("small"),
                i64::try_from(i % 100).expect("small"),
            )
        })
        .collect()
}

#[gpui::test]
fn large_in_memory_sources_pivot_in_the_background(cx: &mut TestAppContext) {
    cx.update(sqlly_datatable::init);
    let rows = big_rows();
    let total = rows.len();
    let expected = {
        let columns = columns();
        let formats = GridConfig::default().resolve_all(&columns);
        let all: Vec<usize> = (0..rows.len()).collect();
        compute_pivot(&columns, &rows, &all, &region_by_year(), &formats)
    };
    let (view, cx) = cx.add_window_view(|_window, cx| {
        SqllyDataTable::builder(GridData::new(columns(), rows).expect("rectangular"))
            .pivot(region_by_year())
            .build(cx)
    });
    // Building (and the public `recompute`) pivots inline, so a host that
    // reads the result right away — an export — always sees it.
    view.update(cx, |table, cx| {
        let pivot = table.pivot_state().expect("pivot").read(cx);
        assert!(!pivot.is_scanning());
        assert_eq!(pivot.result.source_row_count, total);
        assert_eq!(pivot.result.grand_total, expected.grand_total);
    });

    // An interactive change on a large source is queued instead.
    view.update(cx, |table, cx| {
        let pivot = table.pivot_state().expect("pivot").clone();
        pivot.update(cx, |p, _cx| {
            p.config.aggregation = AggregationFn::Count;
            p.recompute_in_background();
            assert!(p.is_scanning(), "queued, not computed on the UI thread");
            assert!(p.scan_status().is_some(), "with a progress label");
            assert_eq!(
                p.result.grand_total, expected.grand_total,
                "old result stays"
            );
        });
        table.set_active_tab(GridTab::Pivot, cx);
        cx.notify();
    });
    cx.run_until_parked();

    view.update(cx, |table, cx| {
        let pivot = table.pivot_state().expect("pivot").clone();
        pivot.update(cx, |p, _cx| {
            assert!(!p.is_scanning());
            assert_eq!(p.scan_status(), None);
            assert_eq!(p.result.source_row_count, total);
            assert_eq!(
                p.result.grand_total,
                CellValue::Integer(i64::try_from(total).expect("fits"))
            );
            assert_eq!(p.visible_rows().len(), 4 + 1);

            // The public recompute computes inline whatever the size.
            p.config.aggregation = AggregationFn::Sum;
            p.recompute();
            assert!(!p.is_scanning());
            assert_eq!(p.result.grand_total, expected.grand_total);
        });
    });
}

#[gpui::test]
fn filter_changes_on_large_sources_rescan_in_the_background(cx: &mut TestAppContext) {
    cx.update(sqlly_datatable::init);
    let (view, cx) = cx.add_window_view(|_window, cx| {
        SqllyDataTable::builder(GridData::new(columns(), big_rows()).expect("rectangular"))
            .pivot(PivotConfig {
                filter_fields: vec![0],
                ..region_by_year()
            })
            .build(cx)
    });
    view.update(cx, |table, cx| {
        table.set_active_tab(GridTab::Pivot, cx);
        cx.notify();
    });
    cx.run_until_parked();
    view.update(cx, |table, cx| {
        let pivot = table.pivot_state().expect("pivot").clone();
        pivot.update(cx, |p, cx| {
            assert_eq!(p.result.row_roots.len(), 4);
            // Uncheck "East" in the Filters-zone checklist.
            p.open_filter_popover(0, point(px(0.0), px(0.0)));
            let east = p
                .filter_popover()
                .expect("popover")
                .rows
                .iter()
                .position(|r| r.label == "East")
                .expect("East listed");
            p.toggle_filter_popover_value(east);
            assert!(p.is_scanning());
            cx.notify();
        });
    });
    cx.run_until_parked();
    view.read_with(cx, |table, cx| {
        let p = table.pivot_state().expect("pivot").read(cx);
        assert!(!p.is_scanning());
        assert_eq!(p.result.row_roots.len(), 3);
        assert!(p.result.row_nodes.iter().all(|n| n.label != "East"));
    });
}
