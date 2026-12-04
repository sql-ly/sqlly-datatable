//! Core data model for the grid: cell values, columns, and the rectangular
//! [`GridData`] container.
//!
//! `GridData` is intentionally simple — a column list paired with a `Vec` of
//! rectangular rows of [`CellValue`]. It carries no rendering, sorting, or
//! filtering state: those live on [`crate::grid::GridState`]. Keeping the data
//! layer pure makes it reusable from outside the widget (export pipelines,
//! server-side previews, test fixtures).
//!
//! [`CellValue`] does not implement [`Eq`]/[`Ord`] because [`CellValue::Decimal`]
//! holds an `f64`. Use [`compare_cells`] when you need a deterministic total
//! ordering that handles `NaN` and mixed numeric kinds deliberately rather
//! than collapsing to `Equal`.

use std::cmp::Ordering;

use crate::decimal::ExactDecimal;

/// A single cell value.
///
/// Decimal values are stored as `f64` when that keeps every digit; wider
/// decimals and integers past `i64` use [`CellValue::ExactDecimal`]. Build
/// numeric cells from database text with [`CellValue::from_decimal_text`],
/// which picks the right variant.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum CellValue {
    /// Free-form text. The grid will case-fold, truncate, and align it per
    /// [`crate::config::StringFormat`].
    Text(String),
    /// 64-bit signed integer.
    Integer(i64),
    /// 64-bit floating point. `NaN` is permitted; [`compare_cells`] places it
    /// after all finite numbers so sorting remains stable.
    Decimal(f64),
    /// A decimal whose digits would not survive `f64`. It displays and sorts
    /// by its exact digits; filters, conditional formatting, aggregation, and
    /// charts read [`ExactDecimal::to_f64`].
    ExactDecimal(ExactDecimal),
    /// Unix timestamp in seconds. Formatting is driven by
    /// [`crate::config::DateFormat`].
    Date(i64),
    /// Boolean value rendered with [`crate::config::BooleanFormat`].
    Boolean(bool),
    /// Explicit "no value" — distinct from empty string and zero. Sorts before
    /// every other variant. This is the [`Default`] variant.
    #[default]
    None,
}

/// Declared column kind. Drives the default [`crate::config::ResolvedColumnFormat`]
/// when no [`crate::config::ColumnOverride`] is supplied.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColumnKind {
    /// Text columns (`StringFormat`).
    Text,
    /// Integer columns (`NumberFormat`, default decimals = 0).
    Integer,
    /// Decimal columns (`NumberFormat`, default decimals = 2).
    Decimal,
    /// Date columns (`DateFormat`).
    Date,
    /// Boolean columns (`BooleanFormat`).
    Boolean,
    /// Unknown / un-inferred kind. Falls back to [`crate::config::StringFormat`] for display.
    None,
}

/// A single column declaration.
#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    /// Human-readable column name. Rendered as the header label.
    pub name: String,
    /// Inferred kind driving default formatting.
    pub kind: ColumnKind,
    /// Initial column width in logical pixels. Resizable by the user at runtime.
    pub width: f32,
}

impl Column {
    /// Convenience constructor.
    #[must_use]
    pub fn new(name: impl Into<String>, kind: ColumnKind, width: f32) -> Self {
        Self {
            name: name.into(),
            kind,
            width,
        }
    }
}

/// Rectangular grid data: `rows.len()` rows each of length `columns.len()`.
///
/// The library does not silently fix ragged rows; use [`GridData::new`] or
/// [`GridData::validate`] to detect and reject them.
#[derive(Clone, Debug)]
pub struct GridData {
    /// Column metadata. `columns.len()` is the row width for every row.
    pub columns: Vec<Column>,
    /// Row contents. Every row must have exactly `columns.len()` cells.
    pub rows: Vec<Vec<CellValue>>,
}

/// Error returned when [`GridData`] cannot be constructed or validated because
/// at least one row's length disagrees with the column count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GridDataError {
    /// A row had a different number of cells than `columns.len()`.
    RaggedRow {
        /// Index of the offending row.
        row_index: usize,
        /// Expected number of cells (always `columns.len()`).
        expected: usize,
        /// Actual number of cells found in the row.
        actual: usize,
    },
}

impl std::fmt::Display for GridDataError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GridDataError::RaggedRow {
                row_index,
                expected,
                actual,
            } => {
                let row_index = row_index.to_string();
                let expected = expected.to_string();
                let actual = actual.to_string();
                f.write_str(&crate::localization::format(
                    "datatable.grid.data_error.ragged_row",
                    &[
                        ("row_index", &row_index),
                        ("expected", &expected),
                        ("actual", &actual),
                    ],
                ))
            }
        }
    }
}

impl std::error::Error for GridDataError {}

impl GridData {
    /// Construct a new `GridData`, validating that every row has exactly
    /// `columns.len()` cells.
    ///
    /// # Errors
    ///
    /// Returns [`GridDataError::RaggedRow`] pointing at the first mis-sized row.
    pub fn new(columns: Vec<Column>, rows: Vec<Vec<CellValue>>) -> Result<Self, GridDataError> {
        let data = Self { columns, rows };
        data.validate()?;
        Ok(data)
    }

    /// Validate the rectangular invariant. Cheap; called by [`GridData::new`]
    /// and by debug assertions in the paint/copy hot paths.
    ///
    /// # Errors
    ///
    /// Returns [`GridDataError::RaggedRow`] pointing at the first mis-sized row.
    pub fn validate(&self) -> Result<(), GridDataError> {
        let expected = self.columns.len();
        for (row_index, row) in self.rows.iter().enumerate() {
            if row.len() != expected {
                return Err(GridDataError::RaggedRow {
                    row_index,
                    expected,
                    actual: row.len(),
                });
            }
        }
        Ok(())
    }

    /// Safe accessor for cell `(row, col)`. Returns `None` if either index is
    /// out of bounds.
    #[must_use]
    pub fn cell(&self, row: usize, col: usize) -> Option<&CellValue> {
        self.rows.get(row).and_then(|r| r.get(col))
    }

    /// Number of rows (after sort/filter this reflects the live `display_indices`
    /// length, not `rows.len()`).
    #[must_use]
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// Number of columns. Always equal to any row's length if [`Self::validate`]
    /// succeeded.
    #[must_use]
    pub fn column_count(&self) -> usize {
        self.columns.len()
    }

    /// Ordinal index of the first column whose name matches `name` exactly
    /// (case-sensitive). If duplicate names exist, the first match wins.
    #[must_use]
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|col| col.name == name)
    }
}

impl CellValue {
    /// The numeric cell for a database's decimal text: [`CellValue::Integer`]
    /// for an integer that fits `i64`, [`CellValue::Decimal`] when `f64` keeps
    /// every digit, and [`CellValue::ExactDecimal`] otherwise. `None` when the
    /// text is not a plain decimal (exponents included).
    #[must_use]
    pub fn from_decimal_text(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        if let Ok(v) = trimmed.parse::<i64>() {
            return Some(CellValue::Integer(v));
        }
        let exact = ExactDecimal::parse(trimmed)?;
        Some(if exact.fits_f64() {
            CellValue::Decimal(exact.to_f64())
        } else {
            CellValue::ExactDecimal(exact)
        })
    }

    /// The numeric reading of a number cell: `Integer`, `Decimal`, or
    /// `ExactDecimal` (nearest `f64`). Other variants return `None`.
    #[must_use]
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            CellValue::Integer(v) => Some(*v as f64),
            CellValue::Decimal(v) => Some(*v),
            CellValue::ExactDecimal(d) => Some(d.to_f64()),
            _ => None,
        }
    }
}

impl From<&str> for CellValue {
    fn from(s: &str) -> Self {
        CellValue::Text(s.to_owned())
    }
}

impl From<String> for CellValue {
    fn from(s: String) -> Self {
        CellValue::Text(s)
    }
}

impl From<i64> for CellValue {
    fn from(v: i64) -> Self {
        CellValue::Integer(v)
    }
}

impl From<i32> for CellValue {
    fn from(v: i32) -> Self {
        CellValue::Integer(v.into())
    }
}

impl From<f64> for CellValue {
    fn from(v: f64) -> Self {
        CellValue::Decimal(v)
    }
}

impl From<bool> for CellValue {
    fn from(v: bool) -> Self {
        CellValue::Boolean(v)
    }
}

impl From<Option<CellValue>> for CellValue {
    fn from(v: Option<CellValue>) -> Self {
        v.unwrap_or(CellValue::None)
    }
}

/// Total deterministic ordering for `CellValue`.
///
/// Behavior:
///
/// * Same-kind numeric values compare numerically; decimals use
///   [`f64::total_cmp`] so `NaN` is ordered consistently (after all finite
///   values, and `0.0` before `-0.0` is reversed by `total_cmp` semantics —
///   we keep that contract).
/// * Mixed `Integer` / `Decimal` pairs compare numerically.
/// * `ExactDecimal` compares exactly with `ExactDecimal` and `Integer`, and
///   by its nearest `f64` with `Decimal`.
/// * `None` always sorts before every other variant.
/// * Cross-type non-numeric pairs fall back to a stable type-rank order so
///   the return value is never `Equal` for genuinely different values.
///
/// Use [`std::cmp::Ordering`] directly via `slice::sort_by`; do not rely on
/// whatever a future `PartialOrd` derive might produce.
#[must_use]
pub fn compare_cells(a: &CellValue, b: &CellValue) -> Ordering {
    match (a, b) {
        (CellValue::None, CellValue::None) => Ordering::Equal,
        (CellValue::None, _) => Ordering::Less,
        (_, CellValue::None) => Ordering::Greater,

        (CellValue::Integer(x), CellValue::Integer(y)) => x.cmp(y),
        (CellValue::Decimal(x), CellValue::Decimal(y)) => x.total_cmp(y),
        (CellValue::Integer(x), CellValue::Decimal(y)) => (*x as f64).total_cmp(y),
        (CellValue::Decimal(x), CellValue::Integer(y)) => x.total_cmp(&(*y as f64)),
        (CellValue::ExactDecimal(x), CellValue::ExactDecimal(y)) => x.cmp_exact(y),
        (CellValue::ExactDecimal(x), CellValue::Integer(y)) => x.cmp_exact(&ExactDecimal::from(*y)),
        (CellValue::Integer(x), CellValue::ExactDecimal(y)) => ExactDecimal::from(*x).cmp_exact(y),
        (CellValue::ExactDecimal(x), CellValue::Decimal(y)) => x.to_f64().total_cmp(y),
        (CellValue::Decimal(x), CellValue::ExactDecimal(y)) => x.total_cmp(&y.to_f64()),

        (CellValue::Text(x), CellValue::Text(y)) => x.cmp(y),
        (CellValue::Date(x), CellValue::Date(y)) => x.cmp(y),
        (CellValue::Boolean(x), CellValue::Boolean(y)) => x.cmp(y),

        (left, right) => type_rank(left).cmp(&type_rank(right)),
    }
}

/// Stable rank used as a tie-breaker when two cells have different, non-numeric
/// kinds. Sort order is `None < Boolean < Integer == Decimal < Date < Text`.
fn type_rank(value: &CellValue) -> u8 {
    match value {
        CellValue::None => 0,
        CellValue::Boolean(_) => 1,
        CellValue::Integer(_) | CellValue::Decimal(_) | CellValue::ExactDecimal(_) => 2,
        CellValue::Date(_) => 3,
        CellValue::Text(_) => 4,
    }
}

mod sample;

pub use sample::sample_data;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_same_kind_numeric() {
        assert_eq!(
            compare_cells(&CellValue::Integer(1), &CellValue::Integer(2)),
            Ordering::Less
        );
        assert_eq!(
            compare_cells(&CellValue::Integer(2), &CellValue::Integer(1)),
            Ordering::Greater
        );
        assert_eq!(
            compare_cells(&CellValue::Integer(7), &CellValue::Integer(7)),
            Ordering::Equal
        );
        assert_eq!(
            compare_cells(&CellValue::Decimal(1.5), &CellValue::Decimal(2.5)),
            Ordering::Less
        );
    }

    #[test]
    fn compare_decimal_handles_nan_deterministically() {
        let nan = CellValue::Decimal(f64::NAN);
        let one = CellValue::Decimal(1.0);
        // `NaN` should not collapse to Equal: it sits at a defined slot in total_cmp.
        assert_ne!(compare_cells(&nan, &one), Ordering::Equal);
        // Two `NaN` should be equal under total_cmp.
        assert_eq!(
            compare_cells(&nan, &CellValue::Decimal(f64::NAN)),
            Ordering::Equal
        );
    }

    #[test]
    fn compare_mixed_numeric_via_total_cmp() {
        assert_eq!(
            compare_cells(&CellValue::Integer(5), &CellValue::Decimal(5.5)),
            Ordering::Less,
        );
        assert_eq!(
            compare_cells(&CellValue::Decimal(5.5), &CellValue::Integer(5)),
            Ordering::Greater,
        );
        assert_eq!(
            compare_cells(&CellValue::Integer(5), &CellValue::Decimal(5.0)),
            Ordering::Equal,
        );
    }

    #[test]
    fn compare_null_is_always_less_than_other() {
        assert_eq!(
            compare_cells(&CellValue::None, &CellValue::Integer(0)),
            Ordering::Less
        );
        assert_eq!(
            compare_cells(&CellValue::Integer(0), &CellValue::None),
            Ordering::Greater
        );
        assert_eq!(
            compare_cells(&CellValue::None, &CellValue::None),
            Ordering::Equal
        );
        assert_eq!(
            compare_cells(&CellValue::None, &CellValue::Text("z".into())),
            Ordering::Less
        );
    }

    #[test]
    fn compare_cross_type_non_numeric_is_deterministic_non_equal() {
        // Different kinds, neither numeric, both non-null -> type-rank, Equal only by rank.
        assert_ne!(
            compare_cells(&CellValue::Boolean(true), &CellValue::Text("x".into())),
            Ordering::Equal,
        );
        assert_eq!(
            compare_cells(&CellValue::Boolean(true), &CellValue::Boolean(true)),
            Ordering::Equal,
        );
    }

    #[test]
    fn grid_data_construction_validates_rows() {
        let cols = vec![
            Column::new("a", ColumnKind::Integer, 80.0),
            Column::new("b", ColumnKind::Integer, 80.0),
        ];
        // Good.
        let ok = GridData::new(
            cols.clone(),
            vec![vec![CellValue::Integer(1), CellValue::Integer(2)]],
        );
        assert!(ok.is_ok());

        // Ragged row.
        let bad = GridData::new(
            cols,
            vec![vec![
                CellValue::Integer(1),
                CellValue::Integer(2),
                CellValue::Integer(3),
            ]],
        );
        assert_eq!(
            bad.err(),
            Some(GridDataError::RaggedRow {
                row_index: 0,
                expected: 2,
                actual: 3
            }),
        );
    }

    #[test]
    #[allow(clippy::unwrap_used, clippy::expect_used)]
    fn grid_data_cell_safe_access() {
        let data = GridData::new(
            vec![Column::new("a", ColumnKind::Integer, 80.0)],
            vec![vec![CellValue::Integer(9)]],
        )
        .expect("row width matches columns");
        assert_eq!(data.cell(0, 0), Some(&CellValue::Integer(9)));
        assert_eq!(data.cell(1, 0), Option::None);
        assert_eq!(data.cell(0, 1), Option::None);
    }

    #[test]
    fn from_conversions_match_variant() {
        assert_eq!(
            CellValue::from(String::from("x")),
            CellValue::Text("x".into())
        );
        assert_eq!(CellValue::from(42_i64), CellValue::Integer(42));
        assert_eq!(CellValue::from(7_i32), CellValue::Integer(7));
        assert_eq!(CellValue::from(0.5_f64), CellValue::Decimal(0.5));
        assert_eq!(CellValue::from(true), CellValue::Boolean(true));
        assert_eq!(
            CellValue::from(Some(CellValue::Integer(3))),
            CellValue::Integer(3),
        );
        assert_eq!(CellValue::from(Option::None::<CellValue>), CellValue::None);
    }

    #[test]
    fn sample_data_is_rectangular() {
        let sample = sample_data();
        assert!(
            sample.validate().is_ok(),
            "sample rows should be rectangular"
        );
        assert!(sample.row_count() > 0);
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn column_index_exact_match() {
        let data = GridData::new(
            vec![
                Column::new("alpha", ColumnKind::Integer, 80.0),
                Column::new("beta", ColumnKind::Text, 80.0),
                Column::new("gamma", ColumnKind::Decimal, 80.0),
            ],
            vec![vec![
                CellValue::Integer(1),
                CellValue::Text("x".into()),
                CellValue::Decimal(1.0),
            ]],
        )
        .expect("rectangular");
        assert_eq!(data.column_index("alpha"), Some(0));
        assert_eq!(data.column_index("beta"), Some(1));
        assert_eq!(data.column_index("gamma"), Some(2));
        assert_eq!(data.column_index("Alpha"), None);
        assert_eq!(data.column_index("missing"), None);
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn column_index_first_duplicate_wins() {
        let data = GridData::new(
            vec![
                Column::new("dup", ColumnKind::Integer, 80.0),
                Column::new("dup", ColumnKind::Integer, 80.0),
            ],
            vec![vec![CellValue::Integer(1), CellValue::Integer(2)]],
        )
        .expect("rectangular");
        assert_eq!(data.column_index("dup"), Some(0));
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn column_index_empty_data_returns_none() {
        let data = GridData::new(vec![], vec![]).expect("empty");
        assert_eq!(data.column_index("anything"), None);
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn from_decimal_text_picks_the_lossless_variant() {
        assert_eq!(
            CellValue::from_decimal_text(" 42 "),
            Some(CellValue::Integer(42))
        );
        assert_eq!(
            CellValue::from_decimal_text("-3790.62"),
            Some(CellValue::Decimal(-3790.62))
        );
        assert!(matches!(
            CellValue::from_decimal_text("99999999999999999999"),
            Some(CellValue::ExactDecimal(_))
        ));
        assert!(matches!(
            CellValue::from_decimal_text("1234567890.1234567891"),
            Some(CellValue::ExactDecimal(_))
        ));
        assert_eq!(CellValue::from_decimal_text("1e5"), None);
        assert_eq!(CellValue::from_decimal_text("n/a"), None);
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn compare_exact_decimal_orders_by_digits_among_numbers() {
        let exact = |s: &str| CellValue::from_decimal_text(s).expect("decimal");
        let a = exact("12345678901234567890001");
        let b = exact("12345678901234567890002");
        assert_eq!(compare_cells(&a, &b), Ordering::Less);
        assert_eq!(
            compare_cells(&CellValue::Integer(i64::MAX), &a),
            Ordering::Less
        );
        assert_eq!(
            compare_cells(&a, &CellValue::Decimal(1.0)),
            Ordering::Greater
        );
        assert_eq!(
            compare_cells(&exact("-99999999999999999999"), &CellValue::Integer(-1)),
            Ordering::Less
        );
        assert_eq!(
            compare_cells(&a, &CellValue::Text("0".into())),
            Ordering::Less
        );
        assert_eq!(compare_cells(&CellValue::None, &a), Ordering::Less);
        assert_eq!(a.as_f64(), Some(1.2345678901234568e22));
    }
}
