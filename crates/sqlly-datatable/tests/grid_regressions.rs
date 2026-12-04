#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Regression tests for grid bugs fixed in the performance review: scrolling
//! a reordered / frozen column into view, search over hidden columns and
//! appended rows, filter-operand debouncing, context-menu snapshots after
//! streaming appends, and painting every feature through the new
//! prepaint-recorded frame.

use std::time::Duration;

use gpui::{point, px, size, Bounds, Keystroke, TestAppContext};
use sqlly_datatable::{
    CellValue, Column, ColumnKind, ConditionalKind, ConditionalRule, GridConfig, GridData,
    RgbaColor, Selection, SqllyDataTable,
};

fn key(k: &str) -> Keystroke {
    Keystroke {
        key: k.into(),
        ..Default::default()
    }
}

fn viewport() -> Bounds<gpui::Pixels> {
    Bounds {
        origin: point(px(0.0), px(0.0)),
        size: size(px(400.0), px(200.0)),
    }
}

/// Three text columns; `needle` sits in source column `needle_col` of row 0.
fn three_columns(widths: [f32; 3], needle_col: usize) -> GridData {
    let cols = ["a", "b", "c"]
        .iter()
        .zip(widths)
        .map(|(name, w)| Column::new(*name, ColumnKind::Text, w))
        .collect();
    let rows = (0..5)
        .map(|r| {
            (0..3)
                .map(|c| {
                    CellValue::Text(if r == 0 && c == needle_col {
                        "needle".into()
                    } else {
                        "x".into()
                    })
                })
                .collect()
        })
        .collect();
    GridData::new(cols, rows).expect("rectangular")
}

#[gpui::test]
fn search_scrolls_a_reordered_column_into_view(cx: &mut TestAppContext) {
    // Source column 0 is drawn last, at content x = 950..1000.
    let data = three_columns([50.0, 50.0, 900.0], 0);
    let (view, cx) = cx.add_window_view(|_window, cx| SqllyDataTable::builder(data).build(cx));
    cx.run_until_parked();
    view.update(cx, |table, cx| {
        table.state.update(cx, |s, _cx| {
            s.bounds = viewport();
            s.set_column_order(&[2, 1, 0]);
            s.set_search_query("needle");
            assert_eq!(s.search_active_cell(), Some((0, 0)));
            let scroll_x = f32::from(s.scroll_handle.offset().x);
            // Before the fix this stayed at 0 (it summed widths in source
            // order, putting column 0 at x = 0).
            assert!(scroll_x > 600.0, "column scrolled into view: {scroll_x}");
        });
    });
}

#[gpui::test]
fn scrolling_into_view_accounts_for_frozen_columns(cx: &mut TestAppContext) {
    let data = three_columns([200.0, 300.0, 300.0], 2);
    let (view, cx) = cx.add_window_view(|_window, cx| SqllyDataTable::builder(data).build(cx));
    cx.run_until_parked();
    view.update(cx, |table, cx| {
        table.state.update(cx, |s, _cx| {
            s.bounds = viewport();
            s.set_frozen_columns(1);
            s.set_search_query("needle");
            // Column 2 spans scroll-space 300..600 behind a 200px frozen
            // block; with ~400px minus gutter and frozen block visible, it
            // must scroll so its right edge lands in view.
            let scroll_x = f32::from(s.scroll_handle.offset().x);
            let row_header = s.row_header_width;
            let view_w = 400.0 - row_header - 200.0;
            assert!(
                300.0 + 300.0 <= scroll_x + view_w + 0.5 || 300.0 >= scroll_x,
                "column 2 visible: scroll_x={scroll_x}, view_w={view_w}"
            );
            assert!(scroll_x > 0.0, "had to scroll: {scroll_x}");

            // A frozen column never needs scrolling.
            s.scroll_handle.set_offset(point(px(0.0), px(0.0)));
            s.selection = Selection::Cell(0, 1);
            s.handle_key(&key("left"));
            assert_eq!(f32::from(s.scroll_handle.offset().x), 0.0);
        });
    });
}

#[gpui::test]
fn search_ignores_hidden_columns_and_sees_appended_rows(cx: &mut TestAppContext) {
    let data = three_columns([100.0, 100.0, 100.0], 1);
    let (view, cx) = cx.add_window_view(|_window, cx| SqllyDataTable::builder(data).build(cx));
    cx.run_until_parked();
    view.update(cx, |table, cx| {
        table.state.update(cx, |s, _cx| {
            s.bounds = viewport();
            s.hide_column(1);
            s.set_search_query("needle");
            assert_eq!(s.search_match_count(), 0, "hidden column is not searched");

            s.show_all_columns();
            s.set_search_query("needle");
            assert_eq!(s.search_match_count(), 1);

            // Streaming append with an active search scans just the new rows.
            s.append_rows(vec![vec![
                CellValue::Text("x".into()),
                CellValue::Text("needle again".into()),
                CellValue::Text("needle".into()),
            ]])
            .expect("append");
            assert_eq!(s.search_matches(), &[(0, 1), (5, 1), (5, 2)]);
        });
    });
}

fn numbers(n: usize) -> GridData {
    let cols = vec![
        Column::new("label", ColumnKind::Text, 120.0),
        Column::new("n", ColumnKind::Integer, 80.0),
    ];
    let rows = (0..n)
        .map(|i| {
            vec![
                CellValue::Text(format!("row {i}")),
                CellValue::Integer(i as i64),
            ]
        })
        .collect();
    GridData::new(cols, rows).expect("rectangular")
}

/// Type `text` into the panel's first operand, with "contains" selected.
fn type_operand(s: &mut sqlly_datatable::GridState, text: &str) {
    s.open_filter_panel(0, None);
    s.set_filter_operator(1); // "contains"
    for ch in text.chars() {
        s.handle_key(&key(&ch.to_string()));
    }
}

#[gpui::test]
fn small_grids_apply_typed_filters_on_every_keystroke(cx: &mut TestAppContext) {
    let (view, cx) =
        cx.add_window_view(|_window, cx| SqllyDataTable::builder(numbers(100)).build(cx));
    cx.run_until_parked();
    view.update(cx, |table, cx| {
        table.state.update(cx, |s, _cx| {
            type_operand(s, "row 9");
            // "row 9" and "row 90".."row 99".
            assert_eq!(s.display_row_count(), 11);
        });
    });
}

#[gpui::test]
fn large_grids_apply_typed_filters_once_typing_pauses(cx: &mut TestAppContext) {
    let (view, cx) =
        cx.add_window_view(|_window, cx| SqllyDataTable::builder(numbers(60_000)).build(cx));
    cx.run_until_parked();
    view.update(cx, |table, cx| {
        table.state.update(cx, |s, cx| {
            type_operand(s, "row 5999");
            assert_eq!(s.display_row_count(), 60_000, "not applied while typing");
            cx.notify();
        });
    });
    // Let the widget start its debounce timer, then let the pause elapse.
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    view.update(cx, |table, cx| {
        // "row 5999" and "row 59990".."row 59999".
        assert_eq!(table.state.read(cx).display_row_count(), 11);
    });

    // Escape before the pause still applies what was typed.
    view.update(cx, |table, cx| {
        table.state.update(cx, |s, _cx| {
            s.open_filter_panel(0, None);
            s.set_filter_focus(sqlly_datatable::grid::FilterInput::OperandA);
            s.handle_key(&key("backspace"));
            s.handle_key(&key("escape"));
            assert!(s.filter_panel.is_none());
            // "row 599" prefix: 599 itself, 5990..5999, 59900..59999.
            assert_eq!(s.display_row_count(), 111);
        });
    });
}

#[gpui::test]
fn typing_in_the_value_search_never_refilters(cx: &mut TestAppContext) {
    let (view, cx) =
        cx.add_window_view(|_window, cx| SqllyDataTable::builder(numbers(50)).build(cx));
    cx.run_until_parked();
    view.update(cx, |table, cx| {
        table.state.update(cx, |s, _cx| {
            s.open_filter_panel(0, None);
            for ch in "row 1".chars() {
                s.handle_key(&key(&ch.to_string()));
            }
            assert_eq!(s.display_row_count(), 50);
            let panel = s.filter_panel.as_ref().expect("open");
            assert_eq!(panel.visible_indices().len(), 11, "list narrowed");
        });
    });
}

#[gpui::test]
fn every_feature_paints_through_the_recorded_frame(cx: &mut TestAppContext) {
    let config = GridConfig {
        conditional_rules: vec![ConditionalRule {
            column: "n".into(),
            kind: ConditionalKind::DataBar {
                color: RgbaColor::new(0.2, 0.4, 0.8, 1.0),
            },
        }],
        ..GridConfig::default()
    };
    let mut data = numbers(500);
    data.rows[3][0] = CellValue::None;
    data.rows[4][0] = CellValue::Text("multi\nline".into());
    let (view, cx) =
        cx.add_window_view(|_window, cx| SqllyDataTable::builder(data).config(config).build(cx));
    cx.run_until_parked();
    for step in 0..6 {
        view.update(cx, |table, cx| {
            table.state.update(cx, |s, cx| {
                match step {
                    0 => s.set_search_query("row 1"),
                    1 => s.set_grouped_column(Some(1)),
                    2 => {
                        s.set_grouped_column(None);
                        s.set_frozen_columns(1);
                        s.selection = Selection::Rows(vec![9, 2, 5]);
                    }
                    3 => s.selection = Selection::Cells(vec![(1, 1), (0, 0)]),
                    4 => {
                        s.append_rows(vec![vec![
                            CellValue::Text("late".into()),
                            CellValue::Integer(10_000),
                        ]])
                        .expect("append");
                    }
                    _ => s.scroll_handle.set_offset(point(px(30.0), px(4_000.0))),
                }
                cx.notify();
            });
        });
        cx.run_until_parked();
    }
}

#[gpui::test]
fn context_menu_requests_follow_appended_rows(cx: &mut TestAppContext) {
    use sqlly_datatable::{ContextMenuItem, ContextMenuProvider, ContextMenuRequest};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<usize>>>);
    impl ContextMenuProvider for Capture {
        fn menu_items(&self, request: &ContextMenuRequest) -> Vec<ContextMenuItem> {
            let mut rows = Vec::new();
            request.for_each_selected_row(|row| rows.push(row.source_row_index));
            *self.0.lock().unwrap() = rows;
            vec![ContextMenuItem::action("x", "X")]
        }
        fn on_action(
            &self,
            _id: &str,
            _request: &ContextMenuRequest,
            _state: &mut sqlly_datatable::GridState,
            _cx: &mut gpui::App,
        ) {
        }
    }

    let capture = Capture::default();
    let provider = capture.clone();
    let (view, cx) = cx.add_window_view(|_window, cx| {
        SqllyDataTable::builder(numbers(3))
            .context_menu_provider(provider)
            .build(cx)
    });
    cx.run_until_parked();
    view.update(cx, |table, cx| {
        table.state.update(cx, |s, _cx| {
            s.append_rows(vec![vec![
                CellValue::Text("new".into()),
                CellValue::Integer(3),
            ]])
            .expect("append");
            s.selection = Selection::RowRange(0, 3);
        });
    });
    // Right-click the last row's number gutter.
    let (x, y) = view.update(cx, |table, cx| {
        let s = table.state.read(cx);
        (
            f32::from(s.bounds.origin.x) + s.row_header_width * 0.5,
            f32::from(s.bounds.origin.y) + s.header_height + s.row_height * 3.5,
        )
    });
    cx.simulate_mouse_down(
        point(px(x), px(y)),
        gpui::MouseButton::Right,
        gpui::Modifiers::default(),
    );
    cx.run_until_parked();
    assert_eq!(*capture.0.lock().unwrap(), vec![0, 1, 2, 3]);
}

#[gpui::test]
fn small_copies_are_immediate_and_large_ones_build_in_slices(cx: &mut TestAppContext) {
    cx.update(sqlly_datatable::init);
    let (view, cx) =
        cx.add_window_view(|_window, cx| SqllyDataTable::builder(numbers(60_000)).build(cx));
    cx.run_until_parked();

    // Small: a 2 x 2 range, written to the clipboard before the call returns.
    view.update(cx, |table, cx| {
        table.state.update(cx, |s, cx| {
            s.selection = Selection::CellRange(0, 0, 1, 1);
            s.copy_selection(true, cx);
        });
    });
    let text = cx
        .read_from_clipboard()
        .and_then(|c| c.text())
        .expect("clipboard");
    assert_eq!(text, "label\tn\nrow 0\t0.00\nrow 1\t1.00\n");

    // Large: every row of both columns (120,000 cells) through the
    // interactive path. It shows the busy overlay and lands later.
    view.update(cx, |table, cx| {
        table.state.update(cx, |s, _cx| {
            s.selection = Selection::CellRange(0, 0, 59_999, 1);
            // The default copy binding drives the sliced path.
            let ks = Keystroke {
                key: "c".into(),
                modifiers: gpui::Modifiers {
                    platform: true,
                    ..gpui::Modifiers::default()
                },
                ..Default::default()
            };
            assert!(
                s.config.key_bindings.copy.matches(&ks),
                "cmd-c is the copy binding"
            );
        });
    });
    let focus = view.update(cx, |table, cx| table.state.read(cx).focus_handle.clone());
    cx.update(|window, cx| window.focus(&focus, cx));
    cx.simulate_keystrokes("cmd-c");
    view.update(cx, |table, cx| {
        assert!(
            table.state.read(cx).is_busy(),
            "a large copy shows progress"
        );
    });
    for _ in 0..50 {
        cx.executor().advance_clock(Duration::from_millis(5));
        cx.run_until_parked();
    }
    view.update(cx, |table, cx| {
        assert!(!table.state.read(cx).is_busy(), "the copy finished");
    });
    let text = cx
        .read_from_clipboard()
        .and_then(|c| c.text())
        .expect("clipboard");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 60_000);
    assert_eq!(lines[0], "row 0\t0.00");
    assert_eq!(lines[59_999], "row 59999\t59,999.00");
}

#[gpui::test]
fn column_copy_follows_the_display_order(cx: &mut TestAppContext) {
    use sqlly_datatable::{MenuAction, SortDirection};
    cx.update(sqlly_datatable::init);
    let (view, cx) =
        cx.add_window_view(|_window, cx| SqllyDataTable::builder(numbers(3)).build(cx));
    cx.run_until_parked();
    view.update(cx, |table, cx| {
        table.state.update(cx, |s, cx| {
            s.sort = Some((1, SortDirection::Descending));
            s.recompute();
            s.execute_action(MenuAction::CopyColumnWithHeaders, 0, cx);
        });
    });
    let text = cx
        .read_from_clipboard()
        .and_then(|c| c.text())
        .expect("clipboard");
    assert_eq!(text, "label\nrow 2\nrow 1\nrow 0\n");
}
