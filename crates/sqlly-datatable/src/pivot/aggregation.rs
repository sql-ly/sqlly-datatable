//! Aggregation functions applied at every pivot intersection.
//!
//! GPUI-free on purpose: the same [`AggregationFn`] / [`Accumulator`] pair is
//! usable from export pipelines and tests. All five functions are streaming —
//! the engine feeds source cells one at a time and never materializes the
//! per-group value lists.

use crate::data::{compare_cells, CellValue};
use std::cmp::Ordering;

/// How the value field is combined at each pivot intersection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AggregationFn {
    /// Number of non-null values.
    Count,
    /// Numeric sum. Integers stay integers until a decimal (or `i64`
    /// overflow) forces promotion to `f64`.
    #[default]
    Sum,
    /// Numeric mean; always produces [`CellValue::Decimal`].
    Avg,
    /// Smallest value under [`compare_cells`]; preserves the source kind.
    Min,
    /// Largest value under [`compare_cells`]; preserves the source kind.
    Max,
    /// First non-null value seen in source order; preserves the source kind.
    /// Useful for carrying a representative label into an aggregated cell.
    First,
}

impl AggregationFn {
    /// All functions, in the order pickers should present them.
    #[must_use]
    pub fn all() -> [AggregationFn; 6] {
        [
            Self::Count,
            Self::Sum,
            Self::Avg,
            Self::Min,
            Self::Max,
            Self::First,
        ]
    }

    /// Short label ("Count", "Sum", …).
    #[must_use]
    pub fn label(&self) -> String {
        crate::localization::text(match self {
            Self::Count => "datatable.pivot.aggregation.count",
            Self::Sum => "datatable.pivot.aggregation.sum",
            Self::Avg => "datatable.pivot.aggregation.average",
            Self::Min => "datatable.pivot.aggregation.minimum",
            Self::Max => "datatable.pivot.aggregation.maximum",
            Self::First => "datatable.pivot.aggregation.first",
        })
    }

    /// Header caption for the value area, e.g. `"Sum of Amount"`.
    #[must_use]
    pub fn caption(&self, field_name: &str) -> String {
        let key = match self {
            Self::Count => "datatable.pivot.aggregation.count_caption",
            Self::Sum => "datatable.pivot.aggregation.sum_caption",
            Self::Avg => "datatable.pivot.aggregation.average_caption",
            Self::Min => "datatable.pivot.aggregation.minimum_caption",
            Self::Max => "datatable.pivot.aggregation.maximum_caption",
            Self::First => "datatable.pivot.aggregation.first_caption",
        };
        crate::localization::format(key, &[("field_name", field_name)])
    }
}

/// Running numeric total shared by `Sum` and `Avg`: exact `i64` while
/// every value is an integer and the sum fits, promoted to `f64` on the
/// first decimal or on overflow. The pivot engine's per-intersection slots
/// reuse it so both paths round identically.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct NumericSum {
    int_sum: i64,
    float_sum: f64,
    /// Set once an ingested value was `Decimal`, or the integer sum
    /// overflowed and had to be promoted.
    promoted: bool,
}

impl NumericSum {
    /// Add one cell. Returns `false` (and adds nothing) for cells that do
    /// not participate in numeric sums (text, dates, booleans, nulls).
    #[inline]
    pub(crate) fn add(&mut self, value: &CellValue) -> bool {
        match value {
            CellValue::Integer(v) => {
                if self.promoted {
                    self.float_sum += *v as f64;
                } else {
                    match self.int_sum.checked_add(*v) {
                        Some(next) => self.int_sum = next,
                        None => {
                            self.promote();
                            self.float_sum += *v as f64;
                        }
                    }
                }
                true
            }
            CellValue::Decimal(_) | CellValue::ExactDecimal(_) => {
                if !self.promoted {
                    self.promote();
                }
                self.float_sum += value.as_f64().unwrap_or_default();
                true
            }
            _ => false,
        }
    }

    fn promote(&mut self) {
        self.float_sum += self.int_sum as f64;
        self.int_sum = 0;
        self.promoted = true;
    }

    /// The sum as a cell: `Integer` while exact, `Decimal` once promoted.
    pub(crate) fn sum(&self) -> CellValue {
        if self.promoted {
            CellValue::Decimal(self.float_sum)
        } else {
            CellValue::Integer(self.int_sum)
        }
    }

    /// The mean over `count` values (always `Decimal`).
    pub(crate) fn mean(&self, count: u64) -> CellValue {
        let total = if self.promoted {
            self.float_sum
        } else {
            self.int_sum as f64
        };
        CellValue::Decimal(total / count as f64)
    }
}

/// Streaming accumulator for one pivot intersection. Feed cells with
/// [`Accumulator::ingest`], read the result with [`Accumulator::finish`].
#[derive(Clone, Debug)]
pub struct Accumulator {
    func: AggregationFn,
    count: u64,
    sum: NumericSum,
    extreme: Option<CellValue>,
    /// First non-null value seen, for [`AggregationFn::First`].
    first: Option<CellValue>,
}

impl Accumulator {
    /// A fresh accumulator for `func` with no values ingested.
    #[must_use]
    pub fn new(func: AggregationFn) -> Self {
        Self {
            func,
            count: 0,
            sum: NumericSum::default(),
            extreme: None,
            first: None,
        }
    }

    /// Feed one source cell. `CellValue::None` is skipped by every function
    /// (Excel semantics: blanks do not count and do not sum). Non-numeric
    /// values contribute to `Count`/`Min`/`Max` but are ignored by
    /// `Sum`/`Avg`.
    pub fn ingest(&mut self, value: &CellValue) {
        if matches!(value, CellValue::None) {
            return;
        }
        match self.func {
            AggregationFn::Count => self.count += 1,
            // Text/Date/Boolean cells do not participate in numeric sums, so
            // an Avg over a purely non-numeric group finishes as None below.
            AggregationFn::Sum | AggregationFn::Avg => {
                if self.sum.add(value) {
                    self.count += 1;
                }
            }
            AggregationFn::Min => {
                self.count += 1;
                replace_extreme(&mut self.extreme, value, Ordering::Less);
            }
            AggregationFn::Max => {
                self.count += 1;
                replace_extreme(&mut self.extreme, value, Ordering::Greater);
            }
            AggregationFn::First => {
                self.count += 1;
                if self.first.is_none() {
                    self.first = Some(value.clone());
                }
            }
        }
    }

    /// Final aggregated cell. Empty input finishes as [`CellValue::None`]
    /// (the paint layer renders those as blank, not `0`).
    #[must_use]
    pub fn finish(&self) -> CellValue {
        if self.count == 0 && !matches!(self.func, AggregationFn::Count) {
            return CellValue::None;
        }
        match self.func {
            AggregationFn::Count => CellValue::Integer(self.count as i64),
            AggregationFn::Sum => self.sum.sum(),
            AggregationFn::Avg => self.sum.mean(self.count),
            AggregationFn::Min | AggregationFn::Max => {
                self.extreme.clone().unwrap_or(CellValue::None)
            }
            AggregationFn::First => self.first.clone().unwrap_or(CellValue::None),
        }
    }
}

/// Keep the running `Min` (`wins == Less`) or `Max` (`wins == Greater`):
/// replace `current` when `value` beats it under [`compare_cells`]. Ties
/// keep the earlier value.
#[inline]
pub(crate) fn replace_extreme(current: &mut Option<CellValue>, value: &CellValue, wins: Ordering) {
    let replace = match current {
        Some(existing) => compare_cells(value, existing) == wins,
        None => true,
    };
    if replace {
        *current = Some(value.clone());
    }
}

/// One-shot convenience over [`Accumulator`] for slices; used by tests and
/// small export paths.
#[must_use]
pub fn aggregate(values: &[CellValue], func: AggregationFn) -> CellValue {
    let mut acc = Accumulator::new(func);
    for v in values {
        acc.ingest(v);
    }
    acc.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use CellValue::{Boolean, Decimal, Integer, None as Null, Text};

    #[test]
    fn count_skips_nulls_and_counts_everything_else() {
        let vals = vec![
            Integer(1),
            Null,
            Text("x".into()),
            Boolean(true),
            Decimal(2.5),
            Null,
        ];
        assert_eq!(aggregate(&vals, AggregationFn::Count), Integer(4));
    }

    #[test]
    fn count_of_empty_is_zero() {
        assert_eq!(aggregate(&[], AggregationFn::Count), Integer(0));
        assert_eq!(aggregate(&[Null, Null], AggregationFn::Count), Integer(0));
    }

    #[test]
    fn sum_of_integers_stays_integer() {
        let vals = vec![Integer(1), Integer(2), Integer(3)];
        assert_eq!(aggregate(&vals, AggregationFn::Sum), Integer(6));
    }

    #[test]
    fn sum_of_pure_decimals_is_decimal() {
        let vals = vec![Decimal(1.25), Decimal(2.5), Decimal(-0.75)];
        assert_eq!(aggregate(&vals, AggregationFn::Sum), Decimal(3.0));
    }

    #[test]
    fn sum_promotes_on_mixed_numeric() {
        let vals = vec![Integer(1), Decimal(0.5)];
        assert_eq!(aggregate(&vals, AggregationFn::Sum), Decimal(1.5));
    }

    #[test]
    fn sum_promotes_on_i64_overflow() {
        let vals = vec![Integer(i64::MAX), Integer(1)];
        match aggregate(&vals, AggregationFn::Sum) {
            Decimal(v) => {
                let expected = i64::MAX as f64 + 1.0;
                assert!((v - expected).abs() < 1e3, "got {v}");
            }
            other => panic!("expected Decimal, got {other:?}"),
        }
    }

    #[test]
    fn sum_ignores_non_numeric_and_null() {
        let vals = vec![Integer(4), Text("x".into()), Null, Boolean(true)];
        assert_eq!(aggregate(&vals, AggregationFn::Sum), Integer(4));
    }

    #[test]
    fn sum_of_empty_is_none() {
        assert_eq!(aggregate(&[], AggregationFn::Sum), Null);
        assert_eq!(aggregate(&[Null], AggregationFn::Sum), Null);
    }

    #[test]
    fn avg_is_always_decimal() {
        let vals = vec![Integer(1), Integer(2)];
        assert_eq!(aggregate(&vals, AggregationFn::Avg), Decimal(1.5));
        let vals = vec![Integer(2), Integer(2)];
        assert_eq!(aggregate(&vals, AggregationFn::Avg), Decimal(2.0));
    }

    #[test]
    fn avg_of_empty_is_none() {
        assert_eq!(aggregate(&[], AggregationFn::Avg), Null);
    }

    #[test]
    fn min_max_preserve_kind_and_skip_null() {
        let vals = vec![Null, Integer(5), Integer(2), Integer(9)];
        assert_eq!(aggregate(&vals, AggregationFn::Min), Integer(2));
        assert_eq!(aggregate(&vals, AggregationFn::Max), Integer(9));
        let dates = vec![CellValue::Date(200), CellValue::Date(100)];
        assert_eq!(aggregate(&dates, AggregationFn::Min), CellValue::Date(100));
        let texts = vec![Text("beta".into()), Text("alpha".into())];
        assert_eq!(aggregate(&texts, AggregationFn::Max), Text("beta".into()));
    }

    #[test]
    fn min_max_on_decimals() {
        let vals = vec![Decimal(2.5), Decimal(-1.25), Decimal(9.75), Null];
        assert_eq!(aggregate(&vals, AggregationFn::Min), Decimal(-1.25));
        assert_eq!(aggregate(&vals, AggregationFn::Max), Decimal(9.75));
    }

    #[test]
    fn min_max_on_mixed_integer_and_decimal_compare_numerically() {
        let vals = vec![Integer(2), Decimal(1.5), Decimal(2.5), Integer(3)];
        assert_eq!(aggregate(&vals, AggregationFn::Min), Decimal(1.5));
        assert_eq!(aggregate(&vals, AggregationFn::Max), Integer(3));
    }

    #[test]
    fn min_max_of_empty_is_none() {
        assert_eq!(aggregate(&[], AggregationFn::Min), Null);
        assert_eq!(aggregate(&[Null], AggregationFn::Max), Null);
    }

    #[test]
    fn caption_formats_label_and_field() {
        assert_eq!(AggregationFn::Sum.caption("Amount"), "Sum of Amount");
        assert_eq!(AggregationFn::Count.caption("Id"), "Count of Id");
    }

    #[test]
    fn all_lists_six_distinct_functions() {
        let all = AggregationFn::all();
        assert_eq!(all.len(), 6);
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn first_returns_the_first_non_null_in_source_order() {
        let vals = vec![Null, Text("beta".into()), Text("alpha".into()), Integer(3)];
        assert_eq!(aggregate(&vals, AggregationFn::First), Text("beta".into()));
        // Preserves the source kind of whatever came first.
        let nums = vec![Integer(7), Integer(1)];
        assert_eq!(aggregate(&nums, AggregationFn::First), Integer(7));
    }

    #[test]
    fn first_of_empty_or_all_null_is_none() {
        assert_eq!(aggregate(&[], AggregationFn::First), Null);
        assert_eq!(aggregate(&[Null, Null], AggregationFn::First), Null);
    }

    #[test]
    fn first_caption_reads_naturally() {
        assert_eq!(AggregationFn::First.caption("Name"), "First of Name");
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn exact_decimals_sum_and_keep_exact_extremes() {
        let wide = CellValue::from_decimal_text("12345678901234567890002").expect("decimal");
        let vals = vec![
            CellValue::from_decimal_text("12345678901234567890001").expect("decimal"),
            wide.clone(),
            Integer(1),
        ];
        match aggregate(&vals, AggregationFn::Sum) {
            Decimal(v) => assert!((v - 2.4691357802469135e22).abs() < 1e7),
            other => panic!("expected Decimal, got {other:?}"),
        }
        assert_eq!(aggregate(&vals, AggregationFn::Max), wide);
        assert_eq!(aggregate(&vals, AggregationFn::Min), Integer(1));
    }
}
