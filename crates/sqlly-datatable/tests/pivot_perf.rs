//! Pivot engine throughput over a large in-memory source. Ignored by
//! default; run in release mode:
//!
//! ```text
//! cargo test --release --locked -p sqlly-datatable --test pivot_perf -- --ignored --nocapture
//! ```

use std::time::Instant;

use sqlly_datatable::pivot::compute_pivot;
use sqlly_datatable::{AggregationFn, CellValue, Column, ColumnKind, GridConfig, PivotConfig};

const ROWS: usize = 500_000;

/// Deterministic xorshift so the benchmark needs no extra dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn columns() -> Vec<Column> {
    vec![
        Column::new("region", ColumnKind::Text, 100.0),
        Column::new("product", ColumnKind::Text, 100.0),
        Column::new("year", ColumnKind::Integer, 80.0),
        Column::new("amount", ColumnKind::Decimal, 100.0),
        Column::new("units", ColumnKind::Integer, 80.0),
    ]
}

fn rows() -> Vec<Vec<CellValue>> {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    (0..ROWS)
        .map(|_| {
            let region = rng.below(12);
            let product = rng.below(150);
            let year = 2010 + rng.below(12);
            let cents = rng.below(1_000_000);
            vec![
                CellValue::Text(format!("Region {region}")),
                CellValue::Text(format!("Product {product:03}")),
                CellValue::Integer(i64::try_from(year).unwrap_or_default()),
                CellValue::Decimal(cents as f64 / 100.0),
                CellValue::Integer(i64::try_from(cents % 97).unwrap_or_default()),
            ]
        })
        .collect()
}

fn time_pivot(label: &str, config: &PivotConfig) {
    let columns = columns();
    let rows = rows();
    let formats = GridConfig::default().resolve_all(&columns);
    let all: Vec<usize> = (0..rows.len()).collect();
    // Warm up once, then report the best of a few runs.
    let _ = compute_pivot(&columns, &rows, &all, config, &formats);
    let mut best = f64::MAX;
    let mut cells = 0;
    for _ in 0..5 {
        let start = Instant::now();
        let result = compute_pivot(&columns, &rows, &all, config, &formats);
        best = best.min(start.elapsed().as_secs_f64() * 1e3);
        cells = result.values.len();
        assert_eq!(result.source_row_count, ROWS);
    }
    println!("{label}: {best:.1} ms for {ROWS} rows ({cells} cells)");
}

#[test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
fn pivot_engine_500k_rows() {
    let base = PivotConfig {
        row_fields: vec![0, 1],
        column_fields: vec![2],
        value_field: Some(3),
        aggregation: AggregationFn::Sum,
        ..PivotConfig::default()
    };
    time_pivot("sum(decimal) 2 rows x 1 col", &base);
    time_pivot(
        "sum(integer) 2 rows x 1 col",
        &PivotConfig {
            value_field: Some(4),
            ..base.clone()
        },
    );
    time_pivot(
        "avg(decimal) 2 rows x 1 col",
        &PivotConfig {
            aggregation: AggregationFn::Avg,
            ..base.clone()
        },
    );
    time_pivot(
        "count 2 rows x 1 col",
        &PivotConfig {
            aggregation: AggregationFn::Count,
            ..base.clone()
        },
    );
    time_pivot(
        "max(decimal) 2 rows x 1 col",
        &PivotConfig {
            aggregation: AggregationFn::Max,
            ..base
        },
    );
}
