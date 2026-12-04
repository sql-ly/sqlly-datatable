//! Throughput of the grid's data-path hot spots over a realistic result set.
//!
//! Run with `cargo bench -p sqlly-datatable`. Each group works on
//! [`ROWS`] rows of mixed text, integer, decimal, date, and boolean columns.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use sqlly_datatable::format::{format_cell, format_cell_into};
use sqlly_datatable::{
    CellValue, Column, ColumnFilter, ColumnKind, CompiledFilter, FilterPredicate, FilterScratch,
    GridConfig, GridData, GridState, SortDirection, TextOp,
};

const ROWS: usize = 200_000;

fn columns() -> Vec<Column> {
    vec![
        Column::new("name", ColumnKind::Text, 200.0),
        Column::new("id", ColumnKind::Integer, 90.0),
        Column::new("amount", ColumnKind::Decimal, 90.0),
        Column::new("when", ColumnKind::Date, 120.0),
        Column::new("flag", ColumnKind::Boolean, 60.0),
    ]
}

fn row(r: usize) -> Vec<CellValue> {
    vec![
        CellValue::Text(format!("customer name number {r}")),
        CellValue::Integer(r as i64 * 37),
        CellValue::Decimal(r as f64 * 0.25 - 1_000.0),
        CellValue::Date(1_700_000_000 + r as i64 * 3_600),
        CellValue::Boolean(r.is_multiple_of(3)),
    ]
}

fn rows(n: usize) -> Vec<Vec<CellValue>> {
    (0..n).map(row).collect()
}

fn formatting(c: &mut Criterion) {
    let data = rows(1_000);
    let formats = GridConfig::default().resolve_all(&columns());
    let mut group = c.benchmark_group("format_cell");
    group.throughput(Throughput::Elements(data.len() as u64));
    for (col, name) in ["text", "integer", "decimal", "date", "boolean"]
        .iter()
        .enumerate()
    {
        group.bench_function(format!("{name}/owned"), |b| {
            b.iter(|| {
                for r in &data {
                    black_box(format_cell(&r[col], &formats[col]));
                }
            });
        });
        group.bench_function(format!("{name}/into_buffer"), |b| {
            let mut buf = String::new();
            b.iter(|| {
                for r in &data {
                    black_box(format_cell_into(&r[col], &formats[col], &mut buf));
                }
            });
        });
    }
    group.finish();
}

fn filtering(c: &mut Criterion) {
    let data = rows(ROWS);
    let formats = GridConfig::default().resolve_all(&columns());
    let mut group = c.benchmark_group("filter");
    group.throughput(Throughput::Elements(ROWS as u64));
    group.sample_size(20);
    for (name, op, operand) in [
        ("contains", TextOp::Contains, "number 19"),
        ("regex", TextOp::Matches, r"number 19\d+$"),
    ] {
        let filter = ColumnFilter {
            predicate: FilterPredicate::Text {
                op,
                operand: operand.into(),
            },
            values: None,
        };
        group.bench_function(name, |b| {
            let compiled = CompiledFilter::new(&filter);
            let mut scratch = FilterScratch::default();
            b.iter(|| {
                data.iter()
                    .filter(|r| compiled.matches(&r[0], &formats[0], &mut scratch))
                    .count()
            });
        });
    }
    group.finish();
}

/// Run `f` against a fresh `GridState` over [`ROWS`] rows.
fn with_state(f: impl FnOnce(&mut GridState)) {
    gpui::TestAppContext::single().update(|cx| {
        let data = GridData::new(columns(), rows(ROWS)).expect("rectangular");
        let mut state = GridState::new(data, GridConfig::default(), cx.focus_handle());
        f(&mut state);
    });
}

fn grid_state(c: &mut Criterion) {
    let mut group = c.benchmark_group("grid_state");
    group.throughput(Throughput::Elements(ROWS as u64));
    group.sample_size(10);
    with_state(|state| {
        group.bench_function("recompute/contains_filter", |b| {
            state.filters[0] = ColumnFilter {
                predicate: FilterPredicate::Text {
                    op: TextOp::Contains,
                    operand: "number 19".into(),
                },
                values: None,
            };
            b.iter(|| state.recompute());
            state.filters[0] = ColumnFilter::default();
        });
        group.bench_function("recompute/sort_text", |b| {
            state.sort = Some((0, SortDirection::Ascending));
            b.iter(|| state.recompute());
            state.sort = None;
            state.recompute();
        });
        group.bench_function("search", |b| {
            b.iter(|| state.set_search_query("number 1999"));
            state.clear_search();
        });
    });
    group.bench_function("append_1000_rows", |b| {
        with_state(|state| {
            b.iter_batched(
                || rows(1_000),
                |batch| state.append_rows(batch).expect("append"),
                BatchSize::SmallInput,
            );
        });
    });
    group.finish();
}

criterion_group!(benches, formatting, filtering, grid_state);
criterion_main!(benches);
