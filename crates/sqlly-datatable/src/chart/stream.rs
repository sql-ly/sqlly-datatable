//! Chart extraction over rows that stream by once, so a chart can cover a
//! result of any size with memory bounded by what it draws.
//!
//! The column roles (which columns are numeric, which label the categories)
//! come from a sample: the first [`MAX_SOURCE_ROWS`] rows, classified once
//! per source by the caller. Every row then feeds the chart, kept in bounded
//! state per ordering:
//!
//! * aggregated, source order — the first `top_n` categories seen;
//! * aggregated, by category — the `top_n` smallest categories by their raw
//!   cell value (a category pushed out can never come back, because the
//!   bound only tightens);
//! * aggregated, by value — every category up to [`MAX_TRACKED_CATEGORIES`];
//! * per row, source order — the first `top_n` rows (the read stops right
//!   after them), except line, area and scatter charts of more rows than
//!   that, which keep each row bucket's minimum and maximum of every series
//!   so the drawn shape keeps its spikes and dips;
//! * per row, by value or by category — the best `top_n` rows.
//!
//! Rows are read without per-row allocations: values land in a fixed array,
//! labels borrow the cell (or a reused buffer), and a label is copied only
//! when its category or row is kept.
//!
//! Histograms read the rows once for the range, buffering up to
//! [`HISTOGRAM_BUFFER`] values to count the bins from; only a larger column
//! is read a second time.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use crate::data::{compare_cells, CellValue, Column};
use crate::fxhash::FxHashMap;
use crate::source::RowSourceError;

use super::config::{
    ChartAggregate, ChartConfig, ChartError, ChartKind, ChartOrder, MAX_CATEGORIES, MAX_SERIES,
};
use super::model::{
    classify_rows, histogram_layout, numeric_cell, ChartData, ChartSeries, ColumnRole,
    HistogramBins, LabelFormat,
};

/// Most distinct categories tracked when ordering aggregated categories by
/// value; past this, later categories are left out and the note says so.
pub const MAX_TRACKED_CATEGORIES: usize = 100_000;

/// Most histogram values kept from the range pass so the bins can be counted
/// without reading the rows again.
pub(crate) const HISTOGRAM_BUFFER: usize = 1 << 20;

/// One pass over the rows: `(pass, passes, visit)`. `visit` receives each
/// row with its position and returns `false` once it needs no more rows.
/// Returns `Ok(false)` when the pass was cancelled (stopping because `visit`
/// asked to is not a cancellation).
pub(crate) type Scan<'a> = dyn FnMut(usize, usize, &mut dyn FnMut(usize, &[CellValue]) -> bool) -> Result<bool, RowSourceError>
    + 'a;

/// Why a histogram cannot be drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistogramError {
    /// No numeric column to bin.
    NoNumericColumn,
    /// The numeric column holds no values.
    NoNumericValues,
}

impl HistogramError {
    pub(crate) fn message(self) -> String {
        match self {
            HistogramError::NoNumericColumn => {
                crate::localization::text("datatable.chart.error.no_numeric_column_to_histogram")
            }
            HistogramError::NoNumericValues => {
                crate::localization::text("datatable.chart.error.no_numeric_values_to_histogram")
            }
        }
    }
}

/// A histogram ready to paint: the binned column and its bins. The rows
/// inside each bin (in-memory rows only) are the chart data's
/// `category_rows`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HistogramData {
    /// Source column the bins count.
    pub(crate) column: usize,
    pub(crate) name: String,
    pub(crate) bins: HistogramBins,
}

/// Everything one extraction produced.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Extraction {
    /// The categories and series drawn. For [`ChartKind::Histogram`] these
    /// are the bins (range labels) and their counts.
    pub(crate) data: Result<ChartData, ChartError>,
    /// Present only for [`ChartKind::Histogram`].
    pub(crate) histogram: Option<Result<HistogramData, HistogramError>>,
    /// Source column labelling the categories; `None` when categories are
    /// row numbers (or histogram bins).
    pub(crate) label_index: Option<usize>,
}

/// Which columns play which part, decided from the sample's roles.
struct Plan {
    value_columns: Vec<usize>,
    series_truncated: bool,
    label_index: Option<usize>,
    histogram_column: Option<usize>,
}

fn plan(column_count: usize, roles: &[ColumnRole], config: &ChartConfig) -> Plan {
    let column_count = column_count.max(roles.len());
    let numeric: Vec<usize> = roles
        .iter()
        .enumerate()
        .filter(|(_, r)| **r == ColumnRole::Numeric)
        .map(|(i, _)| i)
        .collect();
    let value_columns: Vec<usize> = if config.value_columns.is_empty() {
        numeric.clone()
    } else {
        config
            .value_columns
            .iter()
            .copied()
            .filter(|index| numeric.contains(index))
            .collect()
    };
    let series_truncated = value_columns.len() > MAX_SERIES;
    let label_index = config
        .label_column
        .filter(|index| *index < column_count)
        .or_else(|| roles.iter().position(|role| *role == ColumnRole::Label));
    let histogram_column = config
        .value_columns
        .iter()
        .copied()
        .find(|index| numeric.contains(index))
        .or_else(|| numeric.first().copied());
    Plan {
        value_columns: value_columns.into_iter().take(MAX_SERIES).collect(),
        series_truncated,
        label_index,
        histogram_column,
    }
}

/// Whether `a` and `b` extract the same data from a source of `total_rows`
/// rows — they differ at most in presentation (click-to-navigate, or a kind
/// that draws the same categories and series).
pub(crate) fn same_extraction(a: &ChartConfig, b: &ChartConfig, total_rows: usize) -> bool {
    /// What the kind contributes to extraction.
    #[derive(PartialEq)]
    enum Shape {
        Histogram,
        /// Line, area and scatter over more rows than drawn are downsampled.
        Downsampled,
        Plain,
    }
    let shape = |config: &ChartConfig| match config.kind {
        ChartKind::Histogram => Shape::Histogram,
        ChartKind::Line | ChartKind::Area | ChartKind::Scatter
            if config.aggregate == ChartAggregate::None
                && config.order == ChartOrder::Source
                && total_rows > config.top_n.clamp(1, MAX_CATEGORIES) =>
        {
            Shape::Downsampled
        }
        _ => Shape::Plain,
    };
    let (shape_a, shape_b) = (shape(a), shape(b));
    if shape_a != shape_b {
        return false;
    }
    if shape_a == Shape::Histogram {
        // Bins depend on the value column alone.
        return a.value_columns == b.value_columns;
    }
    a.label_column == b.label_column
        && a.value_columns == b.value_columns
        && a.aggregate == b.aggregate
        && a.order == b.order
        && a.top_n.clamp(1, MAX_CATEGORIES) == b.top_n.clamp(1, MAX_CATEGORIES)
}

/// Run one extraction. `roles` classifies the source's columns (see
/// [`super::model::RoleClassifier`]); `total_rows` is how many rows a pass
/// visits. `track_rows` keeps the source rows behind each mark for
/// click-to-navigate — only sensible for in-memory rows. `Ok(None)` when
/// cancelled.
pub(crate) fn extract(
    columns: &[Column],
    roles: &[ColumnRole],
    total_rows: usize,
    config: &ChartConfig,
    track_rows: bool,
    scan: &mut Scan<'_>,
) -> Result<Option<Extraction>, RowSourceError> {
    let histogram_kind = config.kind == ChartKind::Histogram;
    if total_rows == 0 {
        return Ok(Some(Extraction {
            data: Err(ChartError::NoRows),
            histogram: histogram_kind.then_some(Err(HistogramError::NoNumericColumn)),
            label_index: None,
        }));
    }
    let plan = plan(columns.len(), roles, config);
    if histogram_kind {
        return extract_histogram(columns, &plan, total_rows, track_rows, scan);
    }
    let label_index = plan.label_index;
    if plan.value_columns.is_empty() {
        return Ok(Some(Extraction {
            data: Err(ChartError::NoNumericColumns),
            histogram: None,
            label_index,
        }));
    }

    let labeler = Labeler {
        column: label_index,
        format: LabelFormat::for_column(columns, label_index.unwrap_or(0)),
    };
    let mut collector = Collector::new(config, plan.value_columns.len(), total_rows, track_rows);
    let mut buf = String::new();
    let complete = scan(0, 1, &mut |row_index, row| {
        let values = read_values(row, &plan.value_columns);
        collector.push(row_index, row, &values, &labeler, &mut buf)
    })?;
    if !complete {
        return Ok(None);
    }

    let (categories, values, category_rows, notes) = collector.finish();
    let series = plan
        .value_columns
        .iter()
        .zip(values)
        .map(|(&col, values)| ChartSeries {
            name: series_name(columns, col),
            values,
        })
        .collect();
    Ok(Some(Extraction {
        data: Ok(ChartData {
            label_column: label_index.and_then(|i| columns.get(i).map(|c| c.name.clone())),
            categories,
            series,
            category_rows,
            categories_truncated: notes.categories_truncated,
            series_truncated: plan.series_truncated,
            categories_capped: notes.categories_capped,
            downsampled_rows: notes.downsampled_rows,
        }),
        histogram: None,
        label_index,
    }))
}

/// The histogram of the plan's histogram column: the range pass (buffering
/// values while they fit), then the counts. The chart data mirrors the bins
/// so `ChartState::data` describes what is drawn.
fn extract_histogram(
    columns: &[Column],
    plan: &Plan,
    total_rows: usize,
    track_rows: bool,
    scan: &mut Scan<'_>,
) -> Result<Option<Extraction>, RowSourceError> {
    let failed = |error: HistogramError| {
        Ok(Some(Extraction {
            data: Err(ChartError::NoNumericColumns),
            histogram: Some(Err(error)),
            label_index: None,
        }))
    };
    let Some(column) = plan.histogram_column else {
        return failed(HistogramError::NoNumericColumn);
    };
    // A column that cannot fit the buffer is read twice; plan progress for
    // it up front so the shown percentage only rises.
    let passes = if total_rows > HISTOGRAM_BUFFER { 2 } else { 1 };
    let mut range = Range::default();
    let mut buffer = Some(Vec::new());
    let complete = scan(0, passes, &mut |row_index, row| {
        if let Some(value) = row.get(column).and_then(numeric_cell) {
            range.add(value);
            if let Some(values) = buffer.as_mut() {
                if values.len() < HISTOGRAM_BUFFER {
                    values.push((value, row_index));
                } else {
                    buffer = None;
                }
            }
        }
        true
    })?;
    if !complete {
        return Ok(None);
    }
    let Some(layout) = histogram_layout(range.min, range.max, range.count) else {
        return failed(HistogramError::NoNumericValues);
    };
    let mut counts = vec![0usize; layout.bins()];
    let mut rows: Vec<Vec<usize>> = vec![Vec::new(); counts.len()];
    let mut count = |value: f64, row_index: usize| {
        let bin = layout.bin_for(value);
        if let Some(count) = counts.get_mut(bin) {
            *count += 1;
            if track_rows {
                rows[bin].push(row_index);
            }
        }
    };
    match buffer {
        Some(values) => {
            for (value, row_index) in values {
                count(value, row_index);
            }
        }
        None => {
            let complete = scan(1, passes.max(2), &mut |row_index, row| {
                if let Some(value) = row.get(column).and_then(numeric_cell) {
                    count(value, row_index);
                }
                true
            })?;
            if !complete {
                return Ok(None);
            }
        }
    }
    let bins = HistogramBins {
        edges: layout.edges,
        counts,
    };
    let name = series_name(columns, column);
    let data = ChartData {
        label_column: None,
        categories: (0..bins.counts.len()).map(|i| bins.label(i)).collect(),
        series: vec![ChartSeries {
            name: name.clone(),
            values: bins.counts.iter().map(|&c| Some(c as f64)).collect(),
        }],
        category_rows: rows,
        categories_truncated: false,
        series_truncated: false,
        categories_capped: false,
        downsampled_rows: None,
    };
    Ok(Some(Extraction {
        data: Ok(data),
        histogram: Some(Ok(HistogramData { column, name, bins })),
        label_index: None,
    }))
}

fn series_name(columns: &[Column], col: usize) -> String {
    columns
        .get(col)
        .map(|c| c.name.clone())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| {
            crate::localization::format(
                "datatable.chart.series.fallback_name",
                &[("column_number", &(col + 1).to_string())],
            )
        })
}

/// Running range of a histogram column's finite values.
#[derive(Debug)]
struct Range {
    min: f64,
    max: f64,
    count: usize,
}

impl Default for Range {
    fn default() -> Self {
        Self {
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            count: 0,
        }
    }
}

impl Range {
    fn add(&mut self, value: f64) {
        self.min = self.min.min(value);
        self.max = self.max.max(value);
        self.count += 1;
    }
}

// ---------------------------------------------------------------------------
// Row reading
// ---------------------------------------------------------------------------

/// One row's series values; slots past the series count stay `None`.
type Values = [Option<f64>; MAX_SERIES];

fn read_values(row: &[CellValue], columns: &[usize]) -> Values {
    let mut values = [None; MAX_SERIES];
    for (slot, column) in values.iter_mut().zip(columns) {
        *slot = row.get(*column).and_then(numeric_cell);
    }
    values
}

/// A missing cell, as a sort key.
static NULL_CELL: CellValue = CellValue::None;

/// Category labels and sort keys for rows: the label column's cell, or the
/// 1-based row number when there is none.
struct Labeler {
    column: Option<usize>,
    format: LabelFormat,
}

impl Labeler {
    /// The row's label, borrowed from a text cell or written into `buf`.
    fn label<'a>(&self, row_index: usize, row: &'a [CellValue], buf: &'a mut String) -> &'a str {
        use std::fmt::Write as _;
        match self.column {
            Some(column) => match row.get(column) {
                Some(CellValue::Text(text)) => return text,
                other => self.format.write(other, buf),
            },
            None => {
                buf.clear();
                let _ = write!(buf, "{}", row_index + 1);
            }
        }
        buf
    }

    /// The raw value the row's category sorts by under
    /// [`ChartOrder::CategoryAscending`]: numbers and dates by value, row
    /// numbers numerically.
    fn key<'a>(
        &self,
        row_index: usize,
        row: &'a [CellValue],
        scratch: &'a mut CellValue,
    ) -> &'a CellValue {
        match self.column {
            Some(column) => row.get(column).unwrap_or(&NULL_CELL),
            None => {
                *scratch = CellValue::Integer(i64::try_from(row_index + 1).unwrap_or(i64::MAX));
                scratch
            }
        }
    }
}

/// Category order: raw value first, label as the tie-break.
fn category_cmp(
    key: &CellValue,
    label: &str,
    other_key: &CellValue,
    other_label: &str,
) -> Ordering {
    compare_cells(key, other_key).then_with(|| label.cmp(other_label))
}

/// Highest first; gaps (and NaN) last.
fn value_desc(a: Option<f64>, b: Option<f64>) -> Ordering {
    match (a.filter(|v| !v.is_nan()), b.filter(|v| !v.is_nan())) {
        (Some(a), Some(b)) => b.partial_cmp(&a).unwrap_or(Ordering::Equal),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

// ---------------------------------------------------------------------------
// Collectors
// ---------------------------------------------------------------------------

/// What the drawn data left out, for the "Showing …" note.
#[derive(Debug, Default)]
struct Notes {
    categories_truncated: bool,
    categories_capped: bool,
    downsampled_rows: Option<usize>,
}

/// Categories, per-series values, rows behind each category, and notes.
type Finished = (Vec<String>, Vec<Vec<Option<f64>>>, Vec<Vec<usize>>, Notes);

enum Collector {
    Aggregate(AggregateCollector),
    Category(CategoryCollector),
    Rows(RowCollector),
    Downsample(Box<DownsampleCollector>),
}

impl Collector {
    fn new(config: &ChartConfig, series: usize, total_rows: usize, track_rows: bool) -> Self {
        let top_n = config.top_n.clamp(1, MAX_CATEGORIES);
        if config.aggregate != ChartAggregate::None {
            if config.order == ChartOrder::CategoryAscending {
                return Collector::Category(CategoryCollector {
                    aggregate: config.aggregate,
                    top_n,
                    series,
                    track_rows,
                    ranking: BTreeMap::new(),
                    members: FxHashMap::default(),
                    groups: Vec::new(),
                    truncated: false,
                });
            }
            return Collector::Aggregate(AggregateCollector {
                order: config.order,
                aggregate: config.aggregate,
                top_n,
                series,
                track_rows,
                groups: Vec::new(),
                index: FxHashMap::default(),
                truncated: false,
                capped: false,
            });
        }
        let shape_kind = matches!(
            config.kind,
            ChartKind::Line | ChartKind::Area | ChartKind::Scatter
        );
        if config.order == ChartOrder::Source && shape_kind && total_rows > top_n {
            // Per-row marks keep their row however rows arrive: one number
            // per drawn point, and it lets a click jump to the row.
            return Collector::Downsample(Box::new(DownsampleCollector::new(
                top_n, series, total_rows,
            )));
        }
        Collector::Rows(RowCollector {
            order: config.order,
            top_n,
            series,
            kept: Vec::new(),
            compacted: false,
            seen: 0,
        })
    }

    /// Feed one row. Returns `false` once no later row can change the
    /// result.
    fn push(
        &mut self,
        row_index: usize,
        row: &[CellValue],
        values: &Values,
        labeler: &Labeler,
        buf: &mut String,
    ) -> bool {
        match self {
            Collector::Aggregate(c) => {
                c.push(row_index, labeler.label(row_index, row, buf), values)
            }
            Collector::Category(c) => c.push(row_index, row, values, labeler, buf),
            Collector::Rows(c) => c.push(row_index, row, values, labeler, buf),
            Collector::Downsample(c) => c.push(row_index, row, values, labeler, buf),
        }
    }

    fn finish(self) -> Finished {
        match self {
            Collector::Aggregate(c) => c.finish(),
            Collector::Category(c) => c.finish(),
            Collector::Rows(c) => c.finish(),
            Collector::Downsample(c) => c.finish(),
        }
    }
}

/// Running aggregate of one series within one category. `min`/`max` are
/// meaningful only once `count > 0`.
#[derive(Clone, Copy)]
struct AggregateCell {
    count: usize,
    sum: f64,
    min: f64,
    max: f64,
}

impl Default for AggregateCell {
    fn default() -> Self {
        Self {
            count: 0,
            sum: 0.0,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
        }
    }
}

impl AggregateCell {
    fn add(&mut self, value: f64) {
        self.count += 1;
        self.sum += value;
        self.min = self.min.min(value);
        self.max = self.max.max(value);
    }

    fn finish(self, aggregate: ChartAggregate) -> Option<f64> {
        let any = self.count > 0;
        match aggregate {
            ChartAggregate::None => None,
            ChartAggregate::Sum => any.then_some(self.sum),
            ChartAggregate::Average => any.then(|| self.sum / self.count as f64),
            ChartAggregate::Minimum => any.then_some(self.min),
            ChartAggregate::Maximum => any.then_some(self.max),
            ChartAggregate::Count => Some(self.count as f64),
        }
    }
}

/// One aggregated category. Its label lives in the collector's index until
/// the result is assembled.
struct Group {
    label: String,
    cells: [AggregateCell; MAX_SERIES],
    rows: Vec<usize>,
}

impl Group {
    fn new() -> Self {
        Self {
            label: String::new(),
            cells: [AggregateCell::default(); MAX_SERIES],
            rows: Vec::new(),
        }
    }

    fn add(&mut self, row: usize, values: &Values, series: usize, track_rows: bool) {
        if track_rows {
            self.rows.push(row);
        }
        for (cell, value) in self.cells.iter_mut().zip(values).take(series) {
            if let Some(value) = value {
                cell.add(*value);
            }
        }
    }
}

/// Categories, values, and rows of `groups`, in order.
fn finish_groups(
    groups: Vec<Group>,
    series: usize,
    aggregate: ChartAggregate,
    notes: Notes,
) -> Finished {
    let values = (0..series)
        .map(|series| {
            groups
                .iter()
                .map(|group| group.cells[series].finish(aggregate))
                .collect()
        })
        .collect();
    let (categories, rows) = groups
        .into_iter()
        .map(|group| (group.label, group.rows))
        .unzip();
    (categories, values, rows, notes)
}

/// Aggregated categories in source or by-value order (every row collapses
/// into its label's group).
struct AggregateCollector {
    order: ChartOrder,
    aggregate: ChartAggregate,
    top_n: usize,
    series: usize,
    track_rows: bool,
    /// Groups in first-seen order.
    groups: Vec<Group>,
    /// Label → position in `groups`.
    index: FxHashMap<String, usize>,
    truncated: bool,
    capped: bool,
}

impl AggregateCollector {
    fn push(&mut self, row: usize, label: &str, values: &Values) -> bool {
        if let Some(&index) = self.index.get(label) {
            self.groups[index].add(row, values, self.series, self.track_rows);
            return true;
        }
        let limit = match self.order {
            ChartOrder::Source => self.top_n,
            _ => MAX_TRACKED_CATEGORIES,
        };
        if self.groups.len() >= limit {
            self.truncated = true;
            self.capped |= self.order != ChartOrder::Source;
            return true;
        }
        let mut group = Group::new();
        group.add(row, values, self.series, self.track_rows);
        self.index.insert(label.to_owned(), self.groups.len());
        self.groups.push(group);
        true
    }

    fn finish(self) -> Finished {
        let aggregate = self.aggregate;
        let mut groups = self.groups;
        for (label, index) in self.index {
            groups[index].label = label;
        }
        let truncated = self.truncated || groups.len() > self.top_n;
        if self.order == ChartOrder::ValueDescending {
            // Rank by value (ties keep first-seen order, as a stable sort
            // would), selecting the top `top_n` before sorting only them.
            let mut ranked: Vec<(Option<f64>, usize)> = groups
                .iter()
                .enumerate()
                .map(|(index, group)| (group.cells[0].finish(aggregate), index))
                .collect();
            let cmp = |a: &(Option<f64>, usize), b: &(Option<f64>, usize)| {
                value_desc(a.0, b.0).then(a.1.cmp(&b.1))
            };
            if ranked.len() > self.top_n {
                ranked.select_nth_unstable_by(self.top_n - 1, cmp);
                ranked.truncate(self.top_n);
            }
            ranked.sort_unstable_by(cmp);
            let mut slots: Vec<Option<Group>> = groups.into_iter().map(Some).collect();
            groups = ranked
                .iter()
                .filter_map(|(_, index)| slots.get_mut(*index).and_then(Option::take))
                .collect();
        } else {
            groups.truncate(self.top_n);
        }
        finish_groups(
            groups,
            self.series,
            aggregate,
            Notes {
                categories_truncated: truncated,
                categories_capped: self.capped,
                downsampled_rows: None,
            },
        )
    }
}

/// A kept category's place in [`ChartOrder::CategoryAscending`] order.
#[derive(Debug)]
struct CategoryKey {
    key: CellValue,
    label: String,
}

impl Ord for CategoryKey {
    fn cmp(&self, other: &Self) -> Ordering {
        category_cmp(&self.key, &self.label, &other.key, &other.label)
    }
}

impl PartialOrd for CategoryKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for CategoryKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for CategoryKey {}

/// Aggregated categories by category: the `top_n` smallest by raw value.
struct CategoryCollector {
    aggregate: ChartAggregate,
    top_n: usize,
    series: usize,
    track_rows: bool,
    /// Kept categories in order → their slot in `groups`.
    ranking: BTreeMap<CategoryKey, usize>,
    /// Label → slot in `groups`, for the kept categories.
    members: FxHashMap<String, usize>,
    /// Slots; an evicted category's slot is reused.
    groups: Vec<Group>,
    truncated: bool,
}

impl CategoryCollector {
    fn push(
        &mut self,
        row_index: usize,
        row: &[CellValue],
        values: &Values,
        labeler: &Labeler,
        buf: &mut String,
    ) -> bool {
        let label = labeler.label(row_index, row, buf);
        if let Some(&slot) = self.members.get(label) {
            self.groups[slot].add(row_index, values, self.series, self.track_rows);
            return true;
        }
        let mut scratch = CellValue::None;
        let key = labeler.key(row_index, row, &mut scratch);
        let slot = if self.ranking.len() >= self.top_n {
            self.truncated = true;
            let smaller = self.ranking.last_key_value().is_some_and(|(largest, _)| {
                category_cmp(key, label, &largest.key, &largest.label) == Ordering::Less
            });
            if !smaller {
                return true;
            }
            let Some((evicted, slot)) = self.ranking.pop_last() else {
                return true;
            };
            self.members.remove(&evicted.label);
            self.groups[slot] = Group::new();
            slot
        } else {
            self.groups.push(Group::new());
            self.groups.len() - 1
        };
        self.groups[slot].add(row_index, values, self.series, self.track_rows);
        self.members.insert(label.to_owned(), slot);
        self.ranking.insert(
            CategoryKey {
                key: key.clone(),
                label: label.to_owned(),
            },
            slot,
        );
        true
    }

    fn finish(self) -> Finished {
        let mut slots: Vec<Option<Group>> = self.groups.into_iter().map(Some).collect();
        let groups = self
            .ranking
            .into_iter()
            .filter_map(|(key, slot)| {
                let mut group = slots.get_mut(slot).and_then(Option::take)?;
                group.label = key.label;
                Some(group)
            })
            .collect();
        finish_groups(
            groups,
            self.series,
            self.aggregate,
            Notes {
                categories_truncated: self.truncated,
                categories_capped: false,
                downsampled_rows: None,
            },
        )
    }
}

/// One source row kept as its own category.
#[derive(Default)]
struct KeptRow {
    row: usize,
    label: String,
    /// The category sort key ([`ChartOrder::CategoryAscending`] only).
    key: CellValue,
    values: Values,
}

/// Values, labels, and rows of `kept`, in order.
fn finish_rows(kept: Vec<KeptRow>, series: usize, notes: Notes) -> Finished {
    let values = (0..series)
        .map(|s| kept.iter().map(|row| row.values[s]).collect())
        .collect();
    let (categories, rows) = kept
        .into_iter()
        .map(|row| (row.label, vec![row.row]))
        .unzip();
    (categories, values, rows, notes)
}

/// Per-row categories (no aggregation), keeping the best `top_n` rows.
struct RowCollector {
    order: ChartOrder,
    top_n: usize,
    series: usize,
    kept: Vec<KeptRow>,
    /// After the first compaction `kept[top_n - 1]` is the worst row that
    /// can still be drawn; anything no better is skipped unread.
    compacted: bool,
    seen: usize,
}

impl RowCollector {
    fn push(
        &mut self,
        row_index: usize,
        row: &[CellValue],
        values: &Values,
        labeler: &Labeler,
        buf: &mut String,
    ) -> bool {
        self.seen += 1;
        if self.order == ChartOrder::Source {
            if self.kept.len() < self.top_n {
                self.kept.push(KeptRow {
                    row: row_index,
                    label: labeler.label(row_index, row, buf).to_owned(),
                    key: CellValue::None,
                    values: *values,
                });
            }
            // One row past the limit proves the truncation; nothing later
            // can change the result.
            return self.seen <= self.top_n;
        }
        let by_category = self.order == ChartOrder::CategoryAscending;
        let mut scratch = CellValue::None;
        if self.compacted {
            if let Some(worst) = self.kept.get(self.top_n - 1) {
                // Later rows lose ties, so "not better" means "skip".
                let better = if by_category {
                    let key = labeler.key(row_index, row, &mut scratch);
                    let label = labeler.label(row_index, row, buf);
                    category_cmp(key, label, &worst.key, &worst.label) == Ordering::Less
                } else {
                    value_desc(values[0], worst.values[0]) == Ordering::Less
                };
                if !better {
                    return true;
                }
            }
        }
        let key = if by_category {
            labeler.key(row_index, row, &mut scratch).clone()
        } else {
            CellValue::None
        };
        self.kept.push(KeptRow {
            row: row_index,
            label: labeler.label(row_index, row, buf).to_owned(),
            key,
            values: *values,
        });
        // Keep at most twice the bound between compactions: selecting and
        // cutting back to `top_n` keeps the work O(rows) amortized.
        if self.kept.len() >= self.top_n * 2 {
            self.compact();
        }
        true
    }

    fn cmp(order: ChartOrder, a: &KeptRow, b: &KeptRow) -> Ordering {
        match order {
            ChartOrder::Source => a.row.cmp(&b.row),
            ChartOrder::ValueDescending => {
                value_desc(a.values[0], b.values[0]).then(a.row.cmp(&b.row))
            }
            ChartOrder::CategoryAscending => {
                category_cmp(&a.key, &a.label, &b.key, &b.label).then(a.row.cmp(&b.row))
            }
        }
    }

    /// Cut `kept` back to the best `top_n`, the worst of them last.
    fn compact(&mut self) {
        let order = self.order;
        if self.kept.len() > self.top_n {
            self.kept
                .select_nth_unstable_by(self.top_n - 1, |a, b| Self::cmp(order, a, b));
            self.kept.truncate(self.top_n);
            self.compacted = true;
        }
    }

    fn finish(mut self) -> Finished {
        let order = self.order;
        self.compact();
        self.kept.sort_unstable_by(|a, b| Self::cmp(order, a, b));
        finish_rows(
            self.kept,
            self.series,
            Notes {
                categories_truncated: self.seen > self.top_n,
                categories_capped: false,
                downsampled_rows: None,
            },
        )
    }
}

/// Line/area/scatter shape of more rows than can be drawn: rows split into
/// consecutive buckets, each drawn as the rows holding every series'
/// minimum and maximum, in row order — so no series loses its extremes. A
/// bucket without a numeric value keeps its first row, drawn as a gap.
struct DownsampleCollector {
    series: usize,
    buckets: usize,
    total_rows: usize,
    current: Option<Bucket>,
    out: Vec<KeptRow>,
    seen: usize,
}

/// Rows that are (or were) a series extreme within one bucket. Each extreme
/// refers to a candidate by position; candidates no extreme refers to any
/// more are dropped as the bucket fills.
struct Bucket {
    index: usize,
    first: Option<KeptRow>,
    candidates: Vec<KeptRow>,
    min: [Option<(f64, usize)>; MAX_SERIES],
    max: [Option<(f64, usize)>; MAX_SERIES],
}

impl Bucket {
    fn new(index: usize) -> Self {
        Self {
            index,
            first: None,
            candidates: Vec::new(),
            min: [None; MAX_SERIES],
            max: [None; MAX_SERIES],
        }
    }

    /// Candidate positions some extreme refers to, ascending.
    fn referenced(&self) -> Vec<usize> {
        let mut slots: Vec<usize> = self
            .min
            .iter()
            .chain(&self.max)
            .flatten()
            .map(|(_, slot)| *slot)
            .collect();
        slots.sort_unstable();
        slots.dedup();
        slots
    }

    /// Drop candidates no extreme refers to.
    fn compact(&mut self) {
        let referenced = self.referenced();
        let mut kept = Vec::with_capacity(referenced.len());
        for &slot in &referenced {
            if let Some(row) = self.candidates.get_mut(slot) {
                kept.push(std::mem::take(row));
            }
        }
        for extreme in self.min.iter_mut().chain(self.max.iter_mut()).flatten() {
            if let Ok(position) = referenced.binary_search(&extreme.1) {
                extreme.1 = position;
            }
        }
        self.candidates = kept;
    }

    /// The bucket's drawn rows, in row order.
    fn into_rows(mut self) -> Vec<KeptRow> {
        let referenced = self.referenced();
        if referenced.is_empty() {
            return self.first.into_iter().collect();
        }
        self.compact();
        // Candidates are pushed in row order, so they stay sorted.
        self.candidates
    }
}

impl DownsampleCollector {
    fn new(top_n: usize, series: usize, total_rows: usize) -> Self {
        let series = series.clamp(1, MAX_SERIES);
        Self {
            series,
            buckets: (top_n / (2 * series)).max(1),
            total_rows: total_rows.max(1),
            current: None,
            out: Vec::new(),
            seen: 0,
        }
    }

    fn push(
        &mut self,
        row_index: usize,
        row: &[CellValue],
        values: &Values,
        labeler: &Labeler,
        buf: &mut String,
    ) -> bool {
        self.seen += 1;
        // Bucket by the row's position among `total_rows`; past the expected
        // count (a source that grew), everything joins the last bucket.
        let position = self.seen - 1;
        let index = (position.min(self.total_rows - 1) * self.buckets / self.total_rows)
            .min(self.buckets - 1);
        if self.current.as_ref().is_some_and(|b| b.index != index) {
            self.flush();
        }
        let bucket = self.current.get_or_insert_with(|| Bucket::new(index));
        let mut lower = [false; MAX_SERIES];
        let mut higher = [false; MAX_SERIES];
        let mut extreme = false;
        for s in 0..self.series {
            let Some(v) = values[s] else {
                continue;
            };
            lower[s] = bucket.min[s].is_none_or(|(m, _)| v < m);
            higher[s] = bucket.max[s].is_none_or(|(m, _)| v > m);
            extreme |= lower[s] || higher[s];
        }
        if !extreme {
            if bucket.first.is_none() {
                bucket.first = Some(KeptRow {
                    row: row_index,
                    label: labeler.label(row_index, row, buf).to_owned(),
                    key: CellValue::None,
                    values: *values,
                });
            }
            return true;
        }
        let slot = bucket.candidates.len();
        bucket.candidates.push(KeptRow {
            row: row_index,
            label: labeler.label(row_index, row, buf).to_owned(),
            key: CellValue::None,
            values: *values,
        });
        for s in 0..self.series {
            if let Some(v) = values[s] {
                if lower[s] {
                    bucket.min[s] = Some((v, slot));
                }
                if higher[s] {
                    bucket.max[s] = Some((v, slot));
                }
            }
        }
        if bucket.candidates.len() > 4 * self.series + 4 {
            bucket.compact();
        }
        true
    }

    fn flush(&mut self) {
        if let Some(bucket) = self.current.take() {
            self.out.extend(bucket.into_rows());
        }
    }

    fn finish(mut self) -> Finished {
        self.flush();
        finish_rows(
            self.out,
            self.series,
            Notes {
                categories_truncated: false,
                categories_capped: false,
                downsampled_rows: Some(self.seen),
            },
        )
    }
}

/// [`extract`] over rows already in memory, tracking the rows behind each
/// mark. Never cancelled.
pub(crate) fn extract_rows(
    columns: &[Column],
    rows: &[Vec<CellValue>],
    config: &ChartConfig,
) -> Extraction {
    let roles = classify_rows(columns.len(), rows);
    extract_rows_with_roles(columns, &roles, rows, config)
}

/// [`extract_rows`] with the column roles already decided.
pub(crate) fn extract_rows_with_roles(
    columns: &[Column],
    roles: &[ColumnRole],
    rows: &[Vec<CellValue>],
    config: &ChartConfig,
) -> Extraction {
    let mut scan =
        |_pass: usize, _passes: usize, visit: &mut dyn FnMut(usize, &[CellValue]) -> bool| {
            for (index, row) in rows.iter().enumerate() {
                if !visit(index, row) {
                    break;
                }
            }
            Ok::<bool, RowSourceError>(true)
        };
    match extract(columns, roles, rows.len(), config, true, &mut scan) {
        Ok(Some(extraction)) => extraction,
        // In-memory rows neither fail nor cancel.
        _ => Extraction {
            data: Err(ChartError::NoRows),
            histogram: None,
            label_index: None,
        },
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::chart::config::MAX_SOURCE_ROWS;
    use crate::chart::model::label_text;
    use crate::data::ColumnKind;
    use std::collections::HashMap;

    fn columns() -> Vec<Column> {
        vec![
            Column::new("label", ColumnKind::Text, 80.0),
            Column::new("value", ColumnKind::Decimal, 80.0),
        ]
    }

    fn rows(
        n: usize,
        label: impl Fn(usize) -> String,
        value: impl Fn(usize) -> f64,
    ) -> Vec<Vec<CellValue>> {
        (0..n)
            .map(|i| vec![CellValue::Text(label(i)), CellValue::Decimal(value(i))])
            .collect()
    }

    fn config(kind: ChartKind, aggregate: ChartAggregate, order: ChartOrder) -> ChartConfig {
        ChartConfig {
            kind,
            aggregate,
            order,
            ..ChartConfig::default()
        }
    }

    /// The pre-streaming algorithm (aggregate everything, sort, truncate),
    /// as the reference the bounded collectors must match.
    fn reference_aggregate(
        rows: &[Vec<CellValue>],
        config: &ChartConfig,
    ) -> (Vec<String>, Vec<Option<f64>>) {
        let mut order: Vec<String> = Vec::new();
        let mut cells: HashMap<String, AggregateCell> = HashMap::new();
        for row in rows {
            let label = label_text(row.first());
            let entry = cells.entry(label.clone()).or_insert_with(|| {
                order.push(label);
                AggregateCell::default()
            });
            if let Some(v) = row.get(1).and_then(numeric_cell) {
                entry.add(v);
            }
        }
        let value = |label: &String| cells[label].finish(config.aggregate);
        match config.order {
            ChartOrder::Source => {}
            ChartOrder::CategoryAscending => order.sort(),
            ChartOrder::ValueDescending => order.sort_by(|a, b| {
                value(b)
                    .partial_cmp(&value(a))
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
        }
        order.truncate(config.top_n);
        let values = order.iter().map(value).collect();
        (order, values)
    }

    #[test]
    fn bounded_aggregation_matches_full_aggregation_for_every_order() {
        // 5,000 rows over 700 labels in scrambled first-seen order.
        let data = rows(
            5_000,
            |i| format!("k{:03}", (i * 7919) % 700),
            |i| ((i * 31) % 97) as f64 - 40.0,
        );
        for order in [
            ChartOrder::Source,
            ChartOrder::CategoryAscending,
            ChartOrder::ValueDescending,
        ] {
            for aggregate in [
                ChartAggregate::Sum,
                ChartAggregate::Average,
                ChartAggregate::Count,
            ] {
                let mut cfg = config(ChartKind::Bar, aggregate, order);
                cfg.top_n = 25;
                let got = extract_rows(&columns(), &data, &cfg).data.unwrap();
                let (labels, values) = reference_aggregate(&data, &cfg);
                assert_eq!(got.categories, labels, "{order:?} {aggregate:?}");
                assert_eq!(got.series[0].values, values, "{order:?} {aggregate:?}");
                assert!(got.categories_truncated);
            }
        }
    }

    #[test]
    fn category_rows_cover_each_kept_category() {
        let data = rows(300, |i| format!("g{}", i % 3), |i| i as f64);
        let cfg = config(
            ChartKind::Bar,
            ChartAggregate::Sum,
            ChartOrder::CategoryAscending,
        );
        let got = extract_rows(&columns(), &data, &cfg).data.unwrap();
        assert_eq!(got.categories, vec!["g0", "g1", "g2"]);
        assert_eq!(got.category_rows[1].len(), 100);
        assert!(got.category_rows[1].iter().all(|r| r % 3 == 1));
    }

    #[test]
    fn per_row_orders_keep_the_best_rows_stably() {
        let data = rows(1_000, |i| format!("r{:04}", 999 - i), |i| (i % 10) as f64);
        let mut cfg = config(
            ChartKind::Bar,
            ChartAggregate::None,
            ChartOrder::ValueDescending,
        );
        cfg.top_n = 10;
        let got = extract_rows(&columns(), &data, &cfg).data.unwrap();
        assert_eq!(got.series[0].values, vec![Some(9.0); 10]);
        // Ties keep source order: rows 9, 19, 29, …
        assert_eq!(got.category_rows[0], vec![9]);
        assert_eq!(got.category_rows[1], vec![19]);

        cfg.order = ChartOrder::CategoryAscending;
        let got = extract_rows(&columns(), &data, &cfg).data.unwrap();
        assert_eq!(got.categories[0], "r0000");
        assert_eq!(got.categories[9], "r0009");
        assert!(got.categories_truncated);
    }

    #[test]
    fn long_line_keeps_its_spikes_in_bounded_points() {
        let n = 100_000;
        let data = rows(
            n,
            |i| format!("r{i}"),
            |i| {
                if i == 73_123 {
                    1_000.0
                } else if i == 12_345 {
                    -1_000.0
                } else {
                    (i % 50) as f64
                }
            },
        );
        let cfg = config(ChartKind::Line, ChartAggregate::None, ChartOrder::Source);
        let got = extract_rows(&columns(), &data, &cfg).data.unwrap();
        assert!(got.categories.len() <= MAX_CATEGORIES);
        assert_eq!(got.downsampled_rows, Some(n));
        assert!(!got.categories_truncated);
        let values: Vec<f64> = got.series[0].values.iter().flatten().copied().collect();
        assert!(values.contains(&1_000.0), "the spike survives");
        assert!(values.contains(&-1_000.0), "the dip survives");
        // Points stay in row order.
        let order: Vec<usize> = got.category_rows.iter().map(|r| r[0]).collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn short_line_and_long_bar_are_not_downsampled() {
        let data = rows(150, |i| i.to_string(), |i| i as f64);
        let cfg = config(ChartKind::Line, ChartAggregate::None, ChartOrder::Source);
        let got = extract_rows(&columns(), &data, &cfg).data.unwrap();
        assert_eq!(got.categories.len(), 150);
        assert_eq!(got.downsampled_rows, None);

        let data = rows(1_000, |i| i.to_string(), |i| i as f64);
        let cfg = config(ChartKind::Bar, ChartAggregate::None, ChartOrder::Source);
        let got = extract_rows(&columns(), &data, &cfg).data.unwrap();
        assert_eq!(got.categories.len(), MAX_CATEGORIES);
        assert!(got.categories_truncated);
        assert_eq!(got.downsampled_rows, None);
    }

    #[test]
    fn histogram_bins_every_row() {
        let data = rows(50_000, |i| format!("r{i}"), |i| (i % 1_000) as f64);
        let cfg = config(
            ChartKind::Histogram,
            ChartAggregate::None,
            ChartOrder::Source,
        );
        let extraction = extract_rows(&columns(), &data, &cfg);
        let histogram = extraction.histogram.unwrap().unwrap();
        assert_eq!(histogram.bins.counts.iter().sum::<usize>(), 50_000);
        assert_eq!(histogram.name, "value");
        let rows = extraction.data.unwrap().category_rows;
        assert_eq!(rows.iter().map(Vec::len).sum::<usize>(), 50_000);
    }

    #[test]
    fn streamed_extraction_without_row_tracking_matches_in_memory() {
        let data = rows(20_000, |i| format!("g{}", i % 40), |i| (i % 13) as f64);
        let cfg = config(
            ChartKind::Bar,
            ChartAggregate::Average,
            ChartOrder::ValueDescending,
        );
        let in_memory = extract_rows(&columns(), &data, &cfg).data.unwrap();
        let mut passes_seen = Vec::new();
        let mut scan =
            |pass: usize, passes: usize, visit: &mut dyn FnMut(usize, &[CellValue]) -> bool| {
                passes_seen.push((pass, passes));
                for (i, row) in data.iter().enumerate() {
                    if !visit(i, row) {
                        break;
                    }
                }
                Ok::<bool, RowSourceError>(true)
            };
        let sample = &data[..MAX_SOURCE_ROWS.min(data.len())];
        let roles = classify_rows(2, sample);
        let streamed = extract(&columns(), &roles, data.len(), &cfg, false, &mut scan)
            .unwrap()
            .unwrap()
            .data
            .unwrap();
        assert_eq!(streamed.categories, in_memory.categories);
        assert_eq!(streamed.series, in_memory.series);
        assert!(streamed.category_rows.iter().all(Vec::is_empty));
        assert_eq!(passes_seen, vec![(0, 1)]);
    }

    #[test]
    fn cancelled_scan_yields_nothing() {
        let data = rows(10, |i| i.to_string(), |i| i as f64);
        let cfg = ChartConfig::default();
        let mut scan = |_: usize, _: usize, _: &mut dyn FnMut(usize, &[CellValue]) -> bool| {
            Ok::<bool, RowSourceError>(false)
        };
        let roles = classify_rows(2, &data);
        assert_eq!(
            extract(&columns(), &roles, data.len(), &cfg, false, &mut scan),
            Ok(None)
        );
    }

    #[test]
    fn failed_scan_is_an_error() {
        let data = rows(10, |i| i.to_string(), |i| i as f64);
        let cfg = ChartConfig::default();
        let mut scan = |_: usize, _: usize, _: &mut dyn FnMut(usize, &[CellValue]) -> bool| {
            Err::<bool, RowSourceError>(RowSourceError("disk gone".into()))
        };
        let roles = classify_rows(2, &data);
        assert!(extract(&columns(), &roles, data.len(), &cfg, false, &mut scan).is_err());
    }

    /// Visits how many rows an in-memory extraction reads.
    fn rows_read(
        data: &[Vec<CellValue>],
        cfg: &ChartConfig,
    ) -> (Extraction, Vec<(usize, usize)>, usize) {
        let mut passes = Vec::new();
        let mut read = 0usize;
        let mut scan =
            |pass: usize, total: usize, visit: &mut dyn FnMut(usize, &[CellValue]) -> bool| {
                passes.push((pass, total));
                for (i, row) in data.iter().enumerate() {
                    read += 1;
                    if !visit(i, row) {
                        break;
                    }
                }
                Ok::<bool, RowSourceError>(true)
            };
        let roles = classify_rows(2, data);
        let extraction = extract(&columns(), &roles, data.len(), cfg, true, &mut scan)
            .unwrap()
            .unwrap();
        (extraction, passes, read)
    }

    #[test]
    fn source_order_bars_stop_reading_after_the_drawn_rows() {
        let data = rows(10_000, |i| format!("r{i}"), |i| i as f64);
        let mut cfg = config(ChartKind::Bar, ChartAggregate::None, ChartOrder::Source);
        cfg.top_n = 25;
        let (extraction, _, read) = rows_read(&data, &cfg);
        let got = extraction.data.unwrap();
        assert_eq!(got.categories.len(), 25);
        assert!(got.categories_truncated, "one extra row proves truncation");
        assert_eq!(read, 26, "the read stops right after the kept rows");
    }

    #[test]
    fn histogram_reads_in_memory_rows_once() {
        let data = rows(5_000, |i| format!("r{i}"), |i| (i % 100) as f64);
        let cfg = config(
            ChartKind::Histogram,
            ChartAggregate::None,
            ChartOrder::Source,
        );
        let (extraction, passes, read) = rows_read(&data, &cfg);
        assert_eq!(passes, vec![(0, 1)], "values are binned from the buffer");
        assert_eq!(read, 5_000);
        let histogram = extraction.histogram.unwrap().unwrap();
        assert_eq!(histogram.bins.counts.iter().sum::<usize>(), 5_000);
        // The chart data mirrors the bins, not a bar extraction.
        let data = extraction.data.unwrap();
        assert_eq!(data.categories.len(), histogram.bins.counts.len());
        assert_eq!(data.series.len(), 1);
        assert!(!data.categories_truncated);
    }

    #[test]
    fn category_order_sorts_numbers_and_dates_by_value() {
        let columns = vec![
            Column::new("n", ColumnKind::Integer, 80.0),
            Column::new("v", ColumnKind::Decimal, 80.0),
        ];
        // Integer categories: "10" must follow "9".
        let data: Vec<Vec<CellValue>> = [10, 9, 2, 1, 11]
            .iter()
            .map(|&n| vec![CellValue::Integer(n), CellValue::Decimal(1.0)])
            .collect();
        let mut cfg = config(
            ChartKind::Bar,
            ChartAggregate::Sum,
            ChartOrder::CategoryAscending,
        );
        cfg.label_column = Some(0);
        cfg.value_columns = vec![1];
        let got = extract_rows(&columns, &data, &cfg).data.unwrap();
        assert_eq!(got.categories, vec!["1", "2", "9", "10", "11"]);
        // Per row too, and bounded to the smallest `top_n`.
        cfg.aggregate = ChartAggregate::None;
        cfg.top_n = 3;
        let got = extract_rows(&columns, &data, &cfg).data.unwrap();
        assert_eq!(got.categories, vec!["1", "2", "9"]);
        cfg.top_n = 2;
        cfg.aggregate = ChartAggregate::Sum;
        let got = extract_rows(&columns, &data, &cfg).data.unwrap();
        assert_eq!(got.categories, vec!["1", "2"]);
        assert!(got.categories_truncated);

        // Row-number categories sort numerically as well.
        let data = rows(12, |i| i.to_string(), |i| i as f64);
        let only_values = vec![Column::new("v", ColumnKind::Decimal, 80.0)];
        let data: Vec<Vec<CellValue>> = data.into_iter().map(|r| vec![r[1].clone()]).collect();
        let cfg = config(
            ChartKind::Bar,
            ChartAggregate::None,
            ChartOrder::CategoryAscending,
        );
        let got = extract_rows(&only_values, &data, &cfg).data.unwrap();
        assert_eq!(got.categories[..3], ["1", "2", "3"]);
        assert_eq!(got.categories[11], "12");
    }

    #[test]
    fn date_categories_use_the_date_format() {
        let columns = vec![
            Column::new("day", ColumnKind::Date, 80.0),
            Column::new("v", ColumnKind::Decimal, 80.0),
        ];
        // 2024-01-02 and 2024-01-01, at different times of day.
        let data = vec![
            vec![CellValue::Date(1_704_200_000), CellValue::Decimal(1.0)],
            vec![CellValue::Date(1_704_100_000), CellValue::Decimal(2.0)],
            vec![CellValue::Date(1_704_110_000), CellValue::Decimal(3.0)],
            vec![CellValue::None, CellValue::Decimal(4.0)],
        ];
        let mut cfg = config(
            ChartKind::Bar,
            ChartAggregate::Sum,
            ChartOrder::CategoryAscending,
        );
        cfg.label_column = Some(0);
        let got = extract_rows(&columns, &data, &cfg).data.unwrap();
        assert_eq!(got.categories, vec!["NULL", "2024-01-01", "2024-01-02"]);
        assert_eq!(got.series[0].values, vec![Some(4.0), Some(5.0), Some(1.0)]);
    }

    #[test]
    fn downsampling_keeps_every_series_extremes() {
        let columns = vec![
            Column::new("a", ColumnKind::Decimal, 80.0),
            Column::new("b", ColumnKind::Decimal, 80.0),
        ];
        let n = 50_000;
        // Series `a` is calm; series `b` spikes and dips on rows where `a`
        // is unremarkable, so keying on `a` alone would drop them.
        let data: Vec<Vec<CellValue>> = (0..n)
            .map(|i| {
                let b = match i {
                    31_337 => 9_000.0,
                    4_242 => -9_000.0,
                    _ => (i % 7) as f64,
                };
                vec![CellValue::Decimal((i % 10) as f64), CellValue::Decimal(b)]
            })
            .collect();
        let cfg = config(ChartKind::Line, ChartAggregate::None, ChartOrder::Source);
        let got = extract_rows(&columns, &data, &cfg).data.unwrap();
        assert!(got.categories.len() <= MAX_CATEGORIES);
        assert_eq!(got.downsampled_rows, Some(n));
        let b: Vec<f64> = got.series[1].values.iter().flatten().copied().collect();
        assert!(b.contains(&9_000.0), "series b's spike survives");
        assert!(b.contains(&-9_000.0), "series b's dip survives");
        let a: Vec<f64> = got.series[0].values.iter().flatten().copied().collect();
        assert!(
            a.contains(&0.0) && a.contains(&9.0),
            "series a keeps its range"
        );
        let order: Vec<usize> = got.category_rows.iter().map(|r| r[0]).collect();
        assert!(
            order.windows(2).all(|w| w[0] < w[1]),
            "points stay in row order"
        );
    }

    #[test]
    fn same_extraction_ignores_presentation_only_changes() {
        let base = ChartConfig::default();
        let with = |f: &dyn Fn(&mut ChartConfig)| {
            let mut c = base.clone();
            f(&mut c);
            c
        };
        let rows = 1_000;
        assert!(same_extraction(
            &base,
            &with(&|c| c.navigate_on_click = false),
            rows
        ));
        assert!(same_extraction(
            &base,
            &with(&|c| c.kind = ChartKind::Pie),
            rows
        ));
        assert!(same_extraction(
            &base,
            &with(&|c| c.kind = ChartKind::Donut),
            rows
        ));
        // Short sources draw lines from the same rows as bars.
        assert!(same_extraction(
            &base,
            &with(&|c| c.kind = ChartKind::Line),
            50
        ));
        // Long ones are downsampled.
        assert!(!same_extraction(
            &base,
            &with(&|c| c.kind = ChartKind::Line),
            rows
        ));
        assert!(!same_extraction(
            &base,
            &with(&|c| c.kind = ChartKind::Histogram),
            rows
        ));
        assert!(!same_extraction(&base, &with(&|c| c.top_n = 10), rows));
        assert!(!same_extraction(
            &base,
            &with(&|c| c.aggregate = ChartAggregate::Sum),
            rows
        ));
        let summed = with(&|c| c.aggregate = ChartAggregate::Sum);
        let mut line = summed.clone();
        line.kind = ChartKind::Area;
        assert!(
            same_extraction(&summed, &line, rows),
            "aggregates are never downsampled"
        );
    }
}
