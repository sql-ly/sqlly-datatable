//! Rough timings for the chart's extraction and per-frame paths. Ignored by
//! default; run in release mode:
//!
//! ```text
//! cargo test --release -p sqlly-datatable --test chart_bench -- --ignored --nocapture
//! ```
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::TestAppContext;
use sqlly_datatable::chart::model::ChartData;
use sqlly_datatable::{
    CellValue, ChartAggregate, ChartConfig, ChartKind, ChartOrder, ChartState, Column, ColumnKind,
};

fn columns() -> Vec<Column> {
    vec![
        Column::new("label", ColumnKind::Text, 80.0),
        Column::new("a", ColumnKind::Decimal, 80.0),
        Column::new("b", ColumnKind::Integer, 80.0),
        Column::new("c", ColumnKind::Text, 80.0),
    ]
}

fn rows(n: usize, groups: usize) -> Vec<Vec<CellValue>> {
    (0..n)
        .map(|i| {
            vec![
                CellValue::Text(format!("group-{}", (i * 7919) % groups)),
                CellValue::Decimal(((i * 31) % 997) as f64 - 400.0),
                CellValue::Integer((i % 1000) as i64),
                // Numeric-looking text: the classifier parses it.
                CellValue::Text(format!("{}.5", i % 100)),
            ]
        })
        .collect()
}

fn time(label: &str, runs: u32, mut f: impl FnMut()) -> Duration {
    f();
    let start = Instant::now();
    for _ in 0..runs {
        f();
    }
    let per = start.elapsed() / runs;
    println!("{label:<48} {per:>12.3?}");
    per
}

#[test]
#[ignore = "timing only"]
fn extraction_timings() {
    let cols = columns();
    let data = rows(1_000_000, 100_000);
    let cases = [
        (
            "bar / source / per row",
            ChartKind::Bar,
            ChartAggregate::None,
            ChartOrder::Source,
        ),
        (
            "bar / value desc / sum (100k groups)",
            ChartKind::Bar,
            ChartAggregate::Sum,
            ChartOrder::ValueDescending,
        ),
        (
            "bar / category asc / sum",
            ChartKind::Bar,
            ChartAggregate::Sum,
            ChartOrder::CategoryAscending,
        ),
        (
            "bar / source / sum",
            ChartKind::Bar,
            ChartAggregate::Sum,
            ChartOrder::Source,
        ),
        (
            "line / source / downsample",
            ChartKind::Line,
            ChartAggregate::None,
            ChartOrder::Source,
        ),
        (
            "histogram",
            ChartKind::Histogram,
            ChartAggregate::None,
            ChartOrder::Source,
        ),
    ];
    for (label, kind, aggregate, order) in cases {
        let config = ChartConfig {
            kind,
            aggregate,
            order,
            ..ChartConfig::default()
        };
        time(label, 3, || {
            let _ = ChartData::extract_with_config(&cols, &data, &config);
        });
    }
}

#[gpui::test]
#[ignore = "timing only"]
fn per_frame_timings(cx: &mut TestAppContext) {
    let focus = cx.update(|cx| cx.focus_handle());
    // At the synchronous-extraction limit, so the chart is ready right away.
    let data = Arc::new(rows(50_000, 10));
    let mut state = ChartState::new(
        columns(),
        data,
        ChartConfig {
            kind: ChartKind::Bar,
            aggregate: ChartAggregate::Sum,
            ..ChartConfig::default()
        },
        sqlly_datatable::grid::GridTheme::default(),
        false,
        14.0,
        focus,
    );
    time(
        "sidebar classification (effective_value_columns)",
        50,
        || {
            let _ = state.effective_value_columns();
        },
    );
    time("set_config: kind Bar -> Line -> Bar", 5, || {
        let mut config = state.config.clone();
        config.kind = ChartKind::Line;
        state.set_config(config.clone());
        config.kind = ChartKind::Bar;
        state.set_config(config);
    });
    time("paint_for (public, owned)", 50, || {
        let _ = state.paint_for();
    });
}
