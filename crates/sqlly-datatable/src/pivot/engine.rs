//! Pure pivot computation: source rows in, [`PivotResult`] out.
//!
//! No GPUI types and **no mutation of the source data** — the engine borrows
//! the rows, buckets them into hierarchical row/column group trees, and
//! streams every value into an aggregation slot at every rollup level:
//! leaf × leaf intersections, group subtotals, axis totals, and the grand
//! total. Aggregating once per level (instead of aggregating aggregates)
//! keeps `Avg`/`Count` correct at every level and keeps floating-point sums
//! rounding exactly as a straight pass over each group's rows would.
//!
//! The per-row work is kept small: each axis field's distinct raw values
//! are dictionary-encoded (formatted once, on first sight), group nodes are
//! keyed by `(parent, label id)` in FxHash maps, a row's crossed rollup
//! slots are resolved once per leaf × leaf pair and then reused, and the
//! slots hold only what their aggregation function needs.

use crate::config::ResolvedColumnFormat;
use crate::data::{compare_cells, CellValue, Column};
use crate::format::format_cell;
use crate::fxhash::{FxHashMap, FxHasher};
use crate::pivot::aggregation::{replace_extreme, AggregationFn, NumericSum};
use crate::pivot::config::PivotConfig;
use std::cmp::Ordering;
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

/// Sentinel node key meaning "the total across this whole axis". Used as a
/// key into [`PivotResult::values`] alongside real node ids.
pub const TOTAL_KEY: usize = usize::MAX;

/// One group node on the row or column axis.
#[derive(Clone, Debug, PartialEq)]
pub struct PivotNode {
    /// Formatted grouping value (or the configured blank label).
    pub label: String,
    /// The raw grouping value, kept for ordering with
    /// [`crate::data::compare_cells`].
    pub sort_key: CellValue,
    /// 0 = outermost field on this axis.
    pub depth: usize,
    /// Parent node id; `None` for roots.
    pub parent: Option<usize>,
    /// Child node ids (empty at the innermost depth).
    pub children: Vec<usize>,
    /// This node's subtotal across the entire opposite axis.
    pub total: CellValue,
}

impl PivotNode {
    /// `true` when this node is at the innermost depth of its axis.
    #[must_use]
    pub fn is_leaf(&self) -> bool {
        self.children.is_empty()
    }
}

/// The complete computed pivot. Cheap to share behind an `Arc`; the paint
/// path never touches the source rows again.
#[derive(Clone, Debug, Default)]
pub struct PivotResult {
    /// Arena of row-axis nodes; tree edges via `parent`/`children`.
    pub row_nodes: Vec<PivotNode>,
    /// Arena of column-axis nodes.
    pub col_nodes: Vec<PivotNode>,
    /// Row-axis roots (depth 0), in canonical ascending order.
    pub row_roots: Vec<usize>,
    /// Column-axis roots (depth 0), in canonical ascending order.
    pub col_roots: Vec<usize>,
    /// Aggregated value for every `(row key, col key)` pair where a key is a
    /// node id or [`TOTAL_KEY`]. Contains every rollup level, so collapsed
    /// groups and subtotal rows/columns read straight from this map.
    pub values: HashMap<(usize, usize), CellValue>,
    /// The value across all rows and columns.
    pub grand_total: CellValue,
    /// Number of row fields (row tree depth).
    pub row_depth: usize,
    /// Number of column fields (column tree depth).
    pub col_depth: usize,
    /// Display names of the row fields, outermost first.
    pub row_field_names: Vec<String>,
    /// Display names of the column fields, outermost first.
    pub col_field_names: Vec<String>,
    /// Header caption for the value area, e.g. `"Sum of Amount"`.
    pub value_caption: String,
    /// How many source rows were included (after source filters).
    pub source_row_count: usize,
}

impl PivotResult {
    /// Aggregated value for `(row_key, col_key)` where either key may be
    /// [`TOTAL_KEY`]. Missing intersections (no source rows) are `None`.
    #[must_use]
    pub fn value(&self, row_key: usize, col_key: usize) -> &CellValue {
        self.values.get(&(row_key, col_key)).unwrap_or(&NONE_CELL)
    }

    /// Ids of row-axis leaves in canonical depth-first order.
    #[must_use]
    pub fn row_leaves(&self) -> Vec<usize> {
        collect_leaves(&self.row_nodes, &self.row_roots)
    }

    /// Ids of column-axis leaves in canonical depth-first order.
    #[must_use]
    pub fn col_leaves(&self) -> Vec<usize> {
        collect_leaves(&self.col_nodes, &self.col_roots)
    }
}

/// A shared `CellValue::None` for lookups that miss.
pub(crate) static NONE_CELL: CellValue = CellValue::None;

fn collect_leaves(nodes: &[PivotNode], roots: &[usize]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut stack: Vec<usize> = roots.iter().rev().copied().collect();
    while let Some(id) = stack.pop() {
        let node = &nodes[id];
        if node.is_leaf() {
            out.push(id);
        } else {
            for &child in node.children.iter().rev() {
                stack.push(child);
            }
        }
    }
    out
}

/// Stable-sort `roots` and every node's children with `cmp`, which compares
/// two node ids and may read the node arena (children are detached while
/// sorting, so `cmp` must not rely on them).
pub(crate) fn sort_tree(
    nodes: &mut [PivotNode],
    roots: &mut [usize],
    cmp: impl Fn(&[PivotNode], usize, usize) -> Ordering,
) {
    let mut children: Vec<Vec<usize>> = nodes
        .iter_mut()
        .map(|n| std::mem::take(&mut n.children))
        .collect();
    {
        let view: &[PivotNode] = nodes;
        roots.sort_by(|a, b| cmp(view, *a, *b));
        for list in &mut children {
            if list.len() > 1 {
                list.sort_by(|a, b| cmp(view, *a, *b));
            }
        }
    }
    for (node, list) in nodes.iter_mut().zip(children) {
        node.children = list;
    }
}

/// Sort an axis into canonical order: ascending by raw grouping value.
pub(crate) fn sort_canonical(nodes: &mut [PivotNode], roots: &mut [usize]) {
    sort_tree(nodes, roots, |n, a, b| {
        compare_cells(&n[a].sort_key, &n[b].sort_key)
    });
}

/// The label the engine files `cell` under: the blank label for nulls, the
/// cell formatted with its field's label format otherwise.
pub(crate) fn group_label(
    cell: &CellValue,
    fmt: Option<&ResolvedColumnFormat>,
    blank_label: &str,
) -> String {
    if matches!(cell, CellValue::None) {
        blank_label.to_owned()
    } else {
        fmt.map(|f| format_cell(cell, f).0).unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// Raw-value dictionary
// ---------------------------------------------------------------------------

const NO_ENTRY: usize = usize::MAX;

/// A small memo keyed by raw cell values: equal raw values (bit-for-bit, so
/// they are guaranteed to format identically) share one entry. Lets the
/// engine and the filter tests format each distinct value once instead of
/// once per row.
pub(crate) struct RawValueMap<V> {
    /// Fingerprint → first entry with that fingerprint.
    heads: FxHashMap<u64, usize>,
    entries: Vec<RawEntry<V>>,
}

struct RawEntry<V> {
    raw: CellValue,
    value: V,
    /// Next entry sharing the fingerprint, or [`NO_ENTRY`].
    next: usize,
}

impl<V: Copy> RawValueMap<V> {
    pub(crate) fn new() -> Self {
        Self {
            heads: FxHashMap::default(),
            entries: Vec::new(),
        }
    }

    /// The value memoized for `raw`, computing it with `make` on first
    /// sight.
    #[inline]
    pub(crate) fn get_or_insert_with(&mut self, raw: &CellValue, make: impl FnOnce() -> V) -> V {
        let hash = raw_fingerprint(raw);
        let index = self.entries.len();
        let next = match self.heads.entry(hash) {
            Entry::Occupied(mut head) => {
                let mut cursor = *head.get();
                while cursor != NO_ENTRY {
                    let entry = &self.entries[cursor];
                    if same_raw(&entry.raw, raw) {
                        return entry.value;
                    }
                    cursor = entry.next;
                }
                std::mem::replace(head.get_mut(), index)
            }
            Entry::Vacant(slot) => {
                slot.insert(index);
                NO_ENTRY
            }
        };
        let value = make();
        self.entries.push(RawEntry {
            raw: raw.clone(),
            value,
            next,
        });
        value
    }
}

fn raw_fingerprint(value: &CellValue) -> u64 {
    let mut h = FxHasher::default();
    match value {
        CellValue::None => 0u8.hash(&mut h),
        CellValue::Boolean(b) => (1u8, b).hash(&mut h),
        CellValue::Integer(v) => (2u8, v).hash(&mut h),
        CellValue::Decimal(v) => (3u8, v.to_bits()).hash(&mut h),
        CellValue::ExactDecimal(d) => (4u8, d.as_str()).hash(&mut h),
        CellValue::Date(v) => (5u8, v).hash(&mut h),
        CellValue::Text(s) => (6u8, s.as_str()).hash(&mut h),
    }
    h.finish()
}

/// Bit-for-bit equality of two raw values (`Decimal` by bits, so `-0.0`
/// and `0.0` stay apart; both still land in one group when they format
/// alike).
fn same_raw(a: &CellValue, b: &CellValue) -> bool {
    match (a, b) {
        (CellValue::None, CellValue::None) => true,
        (CellValue::Boolean(x), CellValue::Boolean(y)) => x == y,
        (CellValue::Integer(x), CellValue::Integer(y))
        | (CellValue::Date(x), CellValue::Date(y)) => x == y,
        (CellValue::Decimal(x), CellValue::Decimal(y)) => x.to_bits() == y.to_bits(),
        (CellValue::ExactDecimal(x), CellValue::ExactDecimal(y)) => x.as_str() == y.as_str(),
        (CellValue::Text(x), CellValue::Text(y)) => x == y,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Axis trees
// ---------------------------------------------------------------------------

/// One axis field's label dictionary.
struct FieldLabels {
    /// Raw grouping value → label id.
    by_raw: RawValueMap<usize>,
    /// Label text → label id. Two raw values that format alike share an id,
    /// so they share a group exactly as if grouped by the formatted text.
    by_text: FxHashMap<String, usize>,
    /// Label id → label text.
    texts: Vec<String>,
}

impl FieldLabels {
    fn new() -> Self {
        Self {
            by_raw: RawValueMap::new(),
            by_text: FxHashMap::default(),
            texts: Vec::new(),
        }
    }

    #[inline]
    fn label_id(
        &mut self,
        cell: &CellValue,
        fmt: Option<&ResolvedColumnFormat>,
        blank_label: &str,
    ) -> usize {
        let Self {
            by_raw,
            by_text,
            texts,
        } = self;
        by_raw.get_or_insert_with(cell, || {
            let label = group_label(cell, fmt, blank_label);
            match by_text.entry(label) {
                Entry::Occupied(id) => *id.get(),
                Entry::Vacant(slot) => {
                    let id = texts.len();
                    texts.push(slot.key().clone());
                    slot.insert(id);
                    id
                }
            }
        })
    }
}

/// Incrementally builds one axis' group tree while source rows stream by.
struct AxisBuilder {
    nodes: Vec<PivotNode>,
    roots: Vec<usize>,
    /// `(parent id or TOTAL_KEY for roots, label id) -> node id`.
    index: FxHashMap<(usize, usize), usize>,
    /// Per depth: the field's label dictionary.
    fields: Vec<FieldLabels>,
    /// Node id at every depth for the row being ingested (reused buffer).
    path: Vec<usize>,
}

impl AxisBuilder {
    fn new(depth: usize) -> Self {
        Self {
            nodes: Vec::new(),
            roots: Vec::new(),
            index: FxHashMap::default(),
            fields: (0..depth).map(|_| FieldLabels::new()).collect(),
            path: Vec::with_capacity(depth),
        }
    }

    /// Resolve the node path for one source row down this axis into
    /// [`Self::path`] (outermost first; empty when the axis has no fields),
    /// creating nodes on first sight.
    fn resolve_path(
        &mut self,
        row: &[CellValue],
        fields: &[usize],
        formats: &[ResolvedColumnFormat],
        blank_label: &str,
    ) {
        self.path.clear();
        let mut parent_key = TOTAL_KEY;
        for (depth, (&field, labels)) in fields.iter().zip(&mut self.fields).enumerate() {
            let cell = row.get(field).unwrap_or(&NONE_CELL);
            let label_id = labels.label_id(cell, formats.get(field), blank_label);
            let id = match self.index.entry((parent_key, label_id)) {
                Entry::Occupied(id) => *id.get(),
                Entry::Vacant(slot) => {
                    let id = self.nodes.len();
                    slot.insert(id);
                    self.nodes.push(PivotNode {
                        label: labels.texts[label_id].clone(),
                        sort_key: cell.clone(),
                        depth,
                        parent: (parent_key != TOTAL_KEY).then_some(parent_key),
                        children: Vec::new(),
                        total: CellValue::None,
                    });
                    if parent_key == TOTAL_KEY {
                        self.roots.push(id);
                    } else {
                        self.nodes[parent_key].children.push(id);
                    }
                    id
                }
            };
            self.path.push(id);
            parent_key = id;
        }
    }
}

// ---------------------------------------------------------------------------
// Aggregation slots
// ---------------------------------------------------------------------------

/// Aggregation state for every intersection, one vector per function so a
/// slot is only as wide as its function needs (8 bytes for `Count`, 32 for
/// `Sum`/`Avg`, one cell for `Min`/`Max`/`First`). Ingest and finish follow
/// [`crate::pivot::Accumulator`] exactly.
enum Slots {
    Count(Vec<u64>),
    /// `(count of numeric values, running sum)`; `avg` picks the finish.
    Numeric {
        avg: bool,
        slots: Vec<(u64, NumericSum)>,
    },
    /// Running `Min` (`wins == Less`) or `Max` (`wins == Greater`).
    Extreme {
        wins: Ordering,
        slots: Vec<Option<CellValue>>,
    },
    First(Vec<Option<CellValue>>),
}

impl Slots {
    fn new(func: AggregationFn) -> Self {
        match func {
            AggregationFn::Count => Self::Count(Vec::new()),
            AggregationFn::Sum => Self::Numeric {
                avg: false,
                slots: Vec::new(),
            },
            AggregationFn::Avg => Self::Numeric {
                avg: true,
                slots: Vec::new(),
            },
            AggregationFn::Min => Self::Extreme {
                wins: Ordering::Less,
                slots: Vec::new(),
            },
            AggregationFn::Max => Self::Extreme {
                wins: Ordering::Greater,
                slots: Vec::new(),
            },
            AggregationFn::First => Self::First(Vec::new()),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Count(v) => v.len(),
            Self::Numeric { slots, .. } => slots.len(),
            Self::Extreme { slots, .. } => slots.len(),
            Self::First(v) => v.len(),
        }
    }

    /// Allocate an empty slot.
    fn push(&mut self) -> usize {
        let id = self.len();
        match self {
            Self::Count(v) => v.push(0),
            Self::Numeric { slots, .. } => slots.push((0, NumericSum::default())),
            Self::Extreme { slots, .. } => slots.push(None),
            Self::First(v) => v.push(None),
        }
        id
    }

    /// Feed one source cell into every slot in `ids`.
    #[inline]
    fn ingest(&mut self, ids: &[usize], value: &CellValue) {
        if matches!(value, CellValue::None) {
            return;
        }
        match self {
            Self::Count(v) => {
                for &id in ids {
                    if let Some(count) = v.get_mut(id) {
                        *count += 1;
                    }
                }
            }
            Self::Numeric { slots, .. } => {
                for &id in ids {
                    if let Some((count, sum)) = slots.get_mut(id) {
                        if sum.add(value) {
                            *count += 1;
                        }
                    }
                }
            }
            Self::Extreme { wins, slots } => {
                for &id in ids {
                    if let Some(extreme) = slots.get_mut(id) {
                        replace_extreme(extreme, value, *wins);
                    }
                }
            }
            Self::First(v) => {
                for &id in ids {
                    if let Some(first @ None) = v.get_mut(id) {
                        *first = Some(value.clone());
                    }
                }
            }
        }
    }

    /// Finish slot `id`, moving its value out (each slot is finished once).
    fn take(&mut self, id: usize) -> CellValue {
        match self {
            Self::Count(v) => CellValue::Integer(v.get(id).map_or(0, |&count| count as i64)),
            Self::Numeric { avg, slots } => match slots.get(id) {
                Some(&(count, sum)) if count > 0 => {
                    if *avg {
                        sum.mean(count)
                    } else {
                        sum.sum()
                    }
                }
                _ => CellValue::None,
            },
            Self::Extreme { slots, .. } => slots
                .get_mut(id)
                .and_then(Option::take)
                .unwrap_or(CellValue::None),
            Self::First(v) => v
                .get_mut(id)
                .and_then(Option::take)
                .unwrap_or(CellValue::None),
        }
    }
}

// ---------------------------------------------------------------------------
// Builder
// ---------------------------------------------------------------------------

/// Compute a pivot over `rows[source_rows...]`.
///
/// * `columns` / `formats` describe the source schema (formats drive group
///   labels, so date grouping follows the column's display format).
/// * `source_rows` selects which rows participate — the caller applies any
///   source filters first. Pass `0..rows.len()` for everything.
///
/// The source slices are only read; nothing is cloned except the small
/// grouping values that become node labels/sort keys.
#[must_use]
pub fn compute_pivot(
    columns: &[Column],
    rows: &[Vec<CellValue>],
    source_rows: &[usize],
    config: &PivotConfig,
    formats: &[ResolvedColumnFormat],
) -> PivotResult {
    let mut builder = PivotBuilder::new(config, formats);
    for &row_idx in source_rows {
        if let Some(row) = rows.get(row_idx) {
            builder.ingest(row);
        }
    }
    builder.finish(columns)
}

/// [`compute_pivot`] one row at a time, for sources that are streamed
/// rather than held in memory. Memory grows with the number of distinct
/// groups and their rollup intersections, never with the number of rows.
///
/// Feed every row that passes the pivot's source filters to
/// [`Self::ingest`], then call [`Self::finish`]. The result is identical to
/// [`compute_pivot`] over the same rows in the same order.
pub struct PivotBuilder<'a> {
    config: &'a PivotConfig,
    formats: &'a [ResolvedColumnFormat],
    row_axis: AxisBuilder,
    col_axis: AxisBuilder,
    /// `None` while no value field is assigned (nothing to aggregate).
    slots: Option<Slots>,
    /// Slot of `(TOTAL_KEY, TOTAL_KEY)`, once a row arrived.
    grand_slot: Option<usize>,
    /// Slot of `(node, TOTAL_KEY)` per row node id.
    row_total_slots: Vec<usize>,
    /// Slot of `(TOTAL_KEY, node)` per column node id.
    col_total_slots: Vec<usize>,
    /// Slot of every crossed `(row node, column node)` rollup level.
    cross_slots: FxHashMap<(usize, usize), usize>,
    /// `(row leaf, column leaf)` → offset into [`Self::leaf_pair_slots`] of
    /// the `row depth × column depth` crossed slots a row in that pair
    /// feeds. Resolved once per pair, so a row costs one probe here instead
    /// of one per crossed level.
    leaf_pairs: FxHashMap<(usize, usize), usize>,
    leaf_pair_slots: Vec<usize>,
    /// Slots the current row feeds (reused buffer).
    row_slots: Vec<usize>,
    ingested: usize,
}

impl<'a> PivotBuilder<'a> {
    /// Start an empty pivot for `config`; `formats` are the per-column label
    /// formats (they decide how values group, e.g. dates by display format).
    #[must_use]
    pub fn new(config: &'a PivotConfig, formats: &'a [ResolvedColumnFormat]) -> Self {
        Self {
            config,
            formats,
            row_axis: AxisBuilder::new(config.row_fields.len()),
            col_axis: AxisBuilder::new(config.column_fields.len()),
            slots: config.value_field.map(|_| Slots::new(config.aggregation)),
            grand_slot: None,
            row_total_slots: Vec::new(),
            col_total_slots: Vec::new(),
            cross_slots: FxHashMap::default(),
            leaf_pairs: FxHashMap::default(),
            leaf_pair_slots: Vec::new(),
            row_slots: Vec::new(),
            ingested: 0,
        }
    }

    /// Add one source row.
    pub fn ingest(&mut self, row: &[CellValue]) {
        let config = self.config;
        self.ingested += 1;
        self.row_axis
            .resolve_path(row, &config.row_fields, self.formats, &config.blank_label);
        self.col_axis.resolve_path(
            row,
            &config.column_fields,
            self.formats,
            &config.blank_label,
        );
        let (Some(vf), Some(slots)) = (config.value_field, self.slots.as_mut()) else {
            return;
        };
        // Every node owns an axis-total slot from the row that created it,
        // so a group whose values are all blank still reports its total.
        while self.row_total_slots.len() < self.row_axis.nodes.len() {
            self.row_total_slots.push(slots.push());
        }
        while self.col_total_slots.len() < self.col_axis.nodes.len() {
            self.col_total_slots.push(slots.push());
        }
        let grand = match self.grand_slot {
            Some(slot) => slot,
            None => *self.grand_slot.insert(slots.push()),
        };

        // Every rollup level this row feeds: each ancestor (incl. leaf) on
        // the row path plus the axis total, crossed with the same on the
        // column path.
        let row_path = &self.row_axis.path;
        let col_path = &self.col_axis.path;
        self.row_slots.clear();
        self.row_slots.push(grand);
        self.row_slots
            .extend(row_path.iter().map(|&r| self.row_total_slots[r]));
        self.row_slots
            .extend(col_path.iter().map(|&c| self.col_total_slots[c]));
        if let (Some(&row_leaf), Some(&col_leaf)) = (row_path.last(), col_path.last()) {
            let crossed = row_path.len() * col_path.len();
            let offset = match self.leaf_pairs.entry((row_leaf, col_leaf)) {
                Entry::Occupied(offset) => *offset.get(),
                Entry::Vacant(entry) => {
                    let offset = self.leaf_pair_slots.len();
                    for &r in row_path {
                        for &c in col_path {
                            let slot = *self
                                .cross_slots
                                .entry((r, c))
                                .or_insert_with(|| slots.push());
                            self.leaf_pair_slots.push(slot);
                        }
                    }
                    *entry.insert(offset)
                }
            };
            self.row_slots
                .extend_from_slice(&self.leaf_pair_slots[offset..offset + crossed]);
        }
        let value = row.get(vf).unwrap_or(&NONE_CELL);
        slots.ingest(&self.row_slots, value);
    }

    /// Number of rows ingested so far.
    #[must_use]
    pub fn ingested(&self) -> usize {
        self.ingested
    }

    /// Finish the pivot. `columns` names the fields in captions.
    #[must_use]
    pub fn finish(self, columns: &[Column]) -> PivotResult {
        let Self {
            config,
            mut row_axis,
            mut col_axis,
            slots,
            grand_slot,
            row_total_slots,
            col_total_slots,
            cross_slots,
            leaf_pairs,
            leaf_pair_slots,
            ingested,
            ..
        } = self;
        // The per-pair lookup tables are only needed while ingesting.
        drop(leaf_pairs);
        drop(leaf_pair_slots);

        sort_canonical(&mut row_axis.nodes, &mut row_axis.roots);
        sort_canonical(&mut col_axis.nodes, &mut col_axis.roots);

        // Finish each slot straight into the result map, moving values out
        // of the slots as they go: no second map of accumulators is built.
        let mut values: HashMap<(usize, usize), CellValue> = HashMap::new();
        let mut grand_total = CellValue::None;
        if let Some(mut slots) = slots {
            values.reserve(slots.len());
            for (id, &slot) in row_total_slots.iter().enumerate() {
                let value = slots.take(slot);
                if let Some(node) = row_axis.nodes.get_mut(id) {
                    node.total = value.clone();
                }
                values.insert((id, TOTAL_KEY), value);
            }
            for (id, &slot) in col_total_slots.iter().enumerate() {
                let value = slots.take(slot);
                if let Some(node) = col_axis.nodes.get_mut(id) {
                    node.total = value.clone();
                }
                values.insert((TOTAL_KEY, id), value);
            }
            if let Some(slot) = grand_slot {
                grand_total = slots.take(slot);
                values.insert((TOTAL_KEY, TOTAL_KEY), grand_total.clone());
            }
            for (key, slot) in cross_slots {
                values.insert(key, slots.take(slot));
            }
        }

        let field_name = |idx: usize| {
            columns.get(idx).map(|c| c.name.clone()).unwrap_or_else(|| {
                crate::localization::format(
                    "datatable.pivot.values.fallback_field_name",
                    &[("column_index", &idx.to_string())],
                )
            })
        };
        let value_caption = match config.value_field {
            Some(vf) => config.aggregation.caption(&field_name(vf)),
            None => crate::localization::text("datatable.pivot.values.caption"),
        };

        PivotResult {
            row_roots: row_axis.roots,
            col_roots: col_axis.roots,
            row_nodes: row_axis.nodes,
            col_nodes: col_axis.nodes,
            values,
            grand_total,
            row_depth: config.row_fields.len(),
            col_depth: config.column_fields.len(),
            row_field_names: config.row_fields.iter().map(|&f| field_name(f)).collect(),
            col_field_names: config
                .column_fields
                .iter()
                .map(|&f| field_name(f))
                .collect(),
            value_caption,
            source_row_count: ingested,
        }
    }
}

/// The engine as it was before dictionary encoding and slim slots, kept to
/// prove the rewrite produces identical results (see the randomized
/// equivalence test below).
#[cfg(test)]
#[allow(dead_code)]
mod reference {
    use super::{PivotNode, PivotResult, TOTAL_KEY};
    use crate::config::ResolvedColumnFormat;
    use crate::data::{compare_cells, CellValue, Column};
    use crate::format::format_cell;
    use crate::pivot::aggregation::Accumulator;
    use crate::pivot::config::PivotConfig;
    use std::collections::HashMap;

    struct AxisBuilder {
        nodes: Vec<PivotNode>,
        roots: Vec<usize>,
        /// `(parent id or TOTAL_KEY for roots, label) -> node id`.
        index: HashMap<(usize, String), usize>,
    }

    impl AxisBuilder {
        fn new() -> Self {
            Self {
                nodes: Vec::new(),
                roots: Vec::new(),
                index: HashMap::new(),
            }
        }

        /// Resolve the node path for one source row down this axis. Returns the
        /// node id at every depth (outermost first). Empty when the axis has no
        /// fields.
        fn path_for_row(
            &mut self,
            row: &[CellValue],
            fields: &[usize],
            formats: &[ResolvedColumnFormat],
            blank_label: &str,
        ) -> Vec<usize> {
            let mut path = Vec::with_capacity(fields.len());
            let mut parent_key = TOTAL_KEY;
            for (depth, &field) in fields.iter().enumerate() {
                let cell = row.get(field).unwrap_or(&CellValue::None);
                let label = if matches!(cell, CellValue::None) {
                    blank_label.to_owned()
                } else {
                    format_cell(cell, &formats[field]).0
                };
                let id = match self.index.get(&(parent_key, label.clone())) {
                    Some(&id) => id,
                    None => {
                        let id = self.nodes.len();
                        self.nodes.push(PivotNode {
                            label: label.clone(),
                            sort_key: cell.clone(),
                            depth,
                            parent: (parent_key != TOTAL_KEY).then_some(parent_key),
                            children: Vec::new(),
                            total: CellValue::None,
                        });
                        self.index.insert((parent_key, label), id);
                        if parent_key == TOTAL_KEY {
                            self.roots.push(id);
                        } else {
                            self.nodes[parent_key].children.push(id);
                        }
                        id
                    }
                };
                path.push(id);
                parent_key = id;
            }
            path
        }

        /// Sort every sibling list by the raw grouping value (ascending) so the
        /// initial presentation is deterministic and natural.
        fn sort_canonical(&mut self) {
            let keys: Vec<CellValue> = self.nodes.iter().map(|n| n.sort_key.clone()).collect();
            let by_key = |a: &usize, b: &usize| compare_cells(&keys[*a], &keys[*b]);
            self.roots.sort_by(by_key);
            for node in &mut self.nodes {
                node.children.sort_by(by_key);
            }
        }
    }

    /// Compute a pivot over `rows[source_rows...]`.
    ///
    /// * `columns` / `formats` describe the source schema (formats drive group
    ///   labels, so date grouping follows the column's display format).
    /// * `source_rows` selects which rows participate — the caller applies any
    ///   source filters first. Pass `0..rows.len()` for everything.
    ///
    /// The source slices are only read; nothing is cloned except the small
    /// grouping values that become node labels/sort keys.
    pub(super) fn compute_pivot_reference(
        columns: &[Column],
        rows: &[Vec<CellValue>],
        source_rows: &[usize],
        config: &PivotConfig,
        formats: &[ResolvedColumnFormat],
    ) -> PivotResult {
        let mut builder = PivotBuilder::new(config, formats);
        for &row_idx in source_rows {
            if let Some(row) = rows.get(row_idx) {
                builder.ingest(row);
            }
        }
        builder.finish(columns)
    }

    /// [`compute_pivot`] one row at a time, for sources that are streamed
    /// rather than held in memory. Memory grows with the number of distinct
    /// groups and their rollup intersections, never with the number of rows.
    ///
    /// Feed every row that passes the pivot's source filters to
    /// [`Self::ingest`], then call [`Self::finish`]. The result is identical to
    /// [`compute_pivot`] over the same rows in the same order.
    pub(super) struct PivotBuilder<'a> {
        config: &'a PivotConfig,
        formats: &'a [ResolvedColumnFormat],
        row_axis: AxisBuilder,
        col_axis: AxisBuilder,
        accs: HashMap<(usize, usize), Accumulator>,
        ingested: usize,
    }

    impl<'a> PivotBuilder<'a> {
        /// Start an empty pivot for `config`; `formats` are the per-column label
        /// formats (they decide how values group, e.g. dates by display format).
        #[must_use]
        pub(super) fn new(config: &'a PivotConfig, formats: &'a [ResolvedColumnFormat]) -> Self {
            Self {
                config,
                formats,
                row_axis: AxisBuilder::new(),
                col_axis: AxisBuilder::new(),
                accs: HashMap::new(),
                ingested: 0,
            }
        }

        /// Add one source row.
        pub(super) fn ingest(&mut self, row: &[CellValue]) {
            let config = self.config;
            self.ingested += 1;
            let row_path = self.row_axis.path_for_row(
                row,
                &config.row_fields,
                self.formats,
                &config.blank_label,
            );
            let col_path = self.col_axis.path_for_row(
                row,
                &config.column_fields,
                self.formats,
                &config.blank_label,
            );
            let Some(vf) = config.value_field else {
                return;
            };
            let value = row.get(vf).unwrap_or(&CellValue::None);
            let agg = config.aggregation;
            // Ingest at every rollup level: each ancestor (incl. leaf) on the row
            // path plus the axis total, crossed with the same on the column path.
            for &rk in row_path.iter().chain(std::iter::once(&TOTAL_KEY)) {
                for &ck in col_path.iter().chain(std::iter::once(&TOTAL_KEY)) {
                    self.accs
                        .entry((rk, ck))
                        .or_insert_with(|| Accumulator::new(agg))
                        .ingest(value);
                }
            }
        }

        /// Number of rows ingested so far.
        #[must_use]
        pub(super) fn ingested(&self) -> usize {
            self.ingested
        }

        /// Finish the pivot. `columns` names the fields in captions.
        #[must_use]
        pub(super) fn finish(self, columns: &[Column]) -> PivotResult {
            finish_pivot(
                columns,
                self.config,
                self.row_axis,
                self.col_axis,
                &self.accs,
                self.ingested,
            )
        }
    }

    fn finish_pivot(
        columns: &[Column],
        config: &PivotConfig,
        mut row_axis: AxisBuilder,
        mut col_axis: AxisBuilder,
        accs: &HashMap<(usize, usize), Accumulator>,
        source_row_count: usize,
    ) -> PivotResult {
        let value_field = config.value_field;
        let agg = config.aggregation;

        row_axis.sort_canonical();
        col_axis.sort_canonical();

        let values: HashMap<(usize, usize), CellValue> =
            accs.iter().map(|(k, acc)| (*k, acc.finish())).collect();

        let mut row_nodes = row_axis.nodes;
        let mut col_nodes = col_axis.nodes;
        for (id, node) in row_nodes.iter_mut().enumerate() {
            node.total = values
                .get(&(id, TOTAL_KEY))
                .cloned()
                .unwrap_or(CellValue::None);
        }
        for (id, node) in col_nodes.iter_mut().enumerate() {
            node.total = values
                .get(&(TOTAL_KEY, id))
                .cloned()
                .unwrap_or(CellValue::None);
        }
        let grand_total = values
            .get(&(TOTAL_KEY, TOTAL_KEY))
            .cloned()
            .unwrap_or(CellValue::None);

        let field_name = |idx: usize| {
            columns.get(idx).map(|c| c.name.clone()).unwrap_or_else(|| {
                crate::localization::format(
                    "datatable.pivot.values.fallback_field_name",
                    &[("column_index", &idx.to_string())],
                )
            })
        };
        let value_caption = match value_field {
            Some(vf) => agg.caption(&field_name(vf)),
            None => crate::localization::text("datatable.pivot.values.caption"),
        };

        PivotResult {
            row_roots: row_axis.roots,
            col_roots: col_axis.roots,
            row_nodes,
            col_nodes,
            values,
            grand_total,
            row_depth: config.row_fields.len(),
            col_depth: config.column_fields.len(),
            row_field_names: config.row_fields.iter().map(|&f| field_name(f)).collect(),
            col_field_names: config
                .column_fields
                .iter()
                .map(|&f| field_name(f))
                .collect(),
            value_caption,
            source_row_count,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::config::GridConfig;
    use crate::data::ColumnKind;
    use crate::pivot::aggregation::AggregationFn;
    use CellValue::{Decimal, Integer, None as Null, Text};

    /// region / product / year / amount ledger used across tests.
    fn fixture() -> (Vec<Column>, Vec<Vec<CellValue>>, Vec<ResolvedColumnFormat>) {
        let columns = vec![
            Column::new("region", ColumnKind::Text, 100.0),
            Column::new("product", ColumnKind::Text, 100.0),
            Column::new("year", ColumnKind::Integer, 80.0),
            Column::new("amount", ColumnKind::Decimal, 100.0),
        ];
        let r = |region: &str, product: &str, year: i64, amount: f64| {
            vec![
                Text(region.into()),
                Text(product.into()),
                Integer(year),
                Decimal(amount),
            ]
        };
        let rows = vec![
            r("Europe", "Widget", 2023, 10.0),
            r("Europe", "Widget", 2024, 20.0),
            r("Europe", "Gadget", 2023, 5.0),
            r("Asia", "Widget", 2023, 7.0),
            r("Asia", "Gadget", 2024, 3.0),
            r("Asia", "Gadget", 2024, 4.0),
        ];
        let formats = GridConfig::default().resolve_all(&columns);
        (columns, rows, formats)
    }

    fn all_rows(rows: &[Vec<CellValue>]) -> Vec<usize> {
        (0..rows.len()).collect()
    }

    fn config(rows: &[usize], cols: &[usize], value: usize, agg: AggregationFn) -> PivotConfig {
        PivotConfig {
            row_fields: rows.to_vec(),
            column_fields: cols.to_vec(),
            value_field: Some(value),
            aggregation: agg,
            ..PivotConfig::default()
        }
    }

    fn node_by_label<'a>(result: &'a PivotResult, label: &str) -> (usize, &'a PivotNode) {
        result
            .row_nodes
            .iter()
            .enumerate()
            .find(|(_, n)| n.label == label)
            .unwrap()
    }

    #[test]
    fn single_row_and_column_field_sum() {
        let (columns, rows, formats) = fixture();
        let cfg = config(&[0], &[2], 3, AggregationFn::Sum);
        let result = compute_pivot(&columns, &rows, &all_rows(&rows), &cfg, &formats);

        assert_eq!(result.row_roots.len(), 2); // Asia, Europe
        assert_eq!(result.col_roots.len(), 2); // 2023, 2024
                                               // Canonical order is ascending by raw value.
        assert_eq!(result.row_nodes[result.row_roots[0]].label, "Asia");
        assert_eq!(result.row_nodes[result.row_roots[1]].label, "Europe");

        let (europe, europe_node) = node_by_label(&result, "Europe");
        let y2023 = result.col_roots[0];
        let y2024 = result.col_roots[1];
        assert_eq!(result.value(europe, y2023), &Decimal(15.0));
        assert_eq!(result.value(europe, y2024), &Decimal(20.0));
        assert_eq!(europe_node.total, Decimal(35.0));

        let (asia, asia_node) = node_by_label(&result, "Asia");
        assert_eq!(result.value(asia, y2023), &Decimal(7.0));
        assert_eq!(result.value(asia, y2024), &Decimal(7.0));
        assert_eq!(asia_node.total, Decimal(14.0));

        // Column totals and grand total.
        assert_eq!(result.col_nodes[y2023].total, Decimal(22.0));
        assert_eq!(result.col_nodes[y2024].total, Decimal(27.0));
        assert_eq!(result.grand_total, Decimal(49.0));
    }

    #[test]
    fn two_row_fields_build_two_level_tree_with_subtotals() {
        let (columns, rows, formats) = fixture();
        let cfg = config(&[0, 1], &[], 3, AggregationFn::Sum);
        let result = compute_pivot(&columns, &rows, &all_rows(&rows), &cfg, &formats);

        assert_eq!(result.row_depth, 2);
        let (europe, europe_node) = node_by_label(&result, "Europe");
        assert_eq!(europe_node.depth, 0);
        assert_eq!(europe_node.children.len(), 2); // Gadget, Widget
        let child_labels: Vec<&str> = europe_node
            .children
            .iter()
            .map(|&c| result.row_nodes[c].label.as_str())
            .collect();
        assert_eq!(child_labels, vec!["Gadget", "Widget"]);
        // Group subtotal at the parent level.
        assert_eq!(europe_node.total, Decimal(35.0));
        // Leaf value: Europe->Widget across (no column fields => TOTAL col).
        let widget = europe_node
            .children
            .iter()
            .copied()
            .find(|&c| result.row_nodes[c].label == "Widget")
            .unwrap();
        assert_eq!(result.value(widget, TOTAL_KEY), &Decimal(30.0));
        assert_eq!(result.row_nodes[widget].parent, Some(europe));
        // Leaves enumerate depth-first: Asia(Gadget,Widget), Europe(Gadget,Widget).
        let leaves = result.row_leaves();
        let leaf_labels: Vec<&str> = leaves
            .iter()
            .map(|&l| result.row_nodes[l].label.as_str())
            .collect();
        assert_eq!(leaf_labels, vec!["Gadget", "Widget", "Gadget", "Widget"]);
    }

    #[test]
    fn count_and_avg_levels_are_computed_from_source_not_from_child_aggregates() {
        let (columns, rows, formats) = fixture();
        let cfg = config(&[0], &[], 3, AggregationFn::Avg);
        let result = compute_pivot(&columns, &rows, &all_rows(&rows), &cfg, &formats);
        let (_, europe) = node_by_label(&result, "Europe");
        // Europe rows: 10, 20, 5 -> avg 35/3, NOT avg of per-product avgs.
        match &europe.total {
            Decimal(v) => assert!((v - 35.0 / 3.0).abs() < 1e-9),
            other => panic!("expected Decimal, got {other:?}"),
        }
        match &result.grand_total {
            Decimal(v) => assert!((v - 49.0 / 6.0).abs() < 1e-9),
            other => panic!("expected Decimal, got {other:?}"),
        }
    }

    #[test]
    fn count_aggregation_reports_integers() {
        let (columns, rows, formats) = fixture();
        let cfg = config(&[0], &[2], 3, AggregationFn::Count);
        let result = compute_pivot(&columns, &rows, &all_rows(&rows), &cfg, &formats);
        let (asia, _) = node_by_label(&result, "Asia");
        let y2024 = result.col_roots[1];
        assert_eq!(result.value(asia, y2024), &Integer(2));
        assert_eq!(result.grand_total, Integer(6));
    }

    #[test]
    fn min_max_aggregation_on_decimal_values() {
        let (columns, rows, formats) = fixture();

        let cfg = config(&[0], &[2], 3, AggregationFn::Min);
        let result = compute_pivot(&columns, &rows, &all_rows(&rows), &cfg, &formats);
        let (europe, europe_node) = node_by_label(&result, "Europe");
        let y2023 = result.col_roots[0];
        // Europe 2023 rows: 10.0 and 5.0.
        assert_eq!(result.value(europe, y2023), &Decimal(5.0));
        assert_eq!(europe_node.total, Decimal(5.0));
        assert_eq!(result.grand_total, Decimal(3.0));

        let cfg = config(&[0], &[2], 3, AggregationFn::Max);
        let result = compute_pivot(&columns, &rows, &all_rows(&rows), &cfg, &formats);
        let (europe, europe_node) = node_by_label(&result, "Europe");
        assert_eq!(result.value(europe, y2023), &Decimal(10.0));
        assert_eq!(europe_node.total, Decimal(20.0));
        assert_eq!(result.grand_total, Decimal(20.0));
    }

    #[test]
    fn empty_source_produces_empty_result_without_panic() {
        let (columns, _, formats) = fixture();
        let rows: Vec<Vec<CellValue>> = vec![];
        let cfg = config(&[0], &[2], 3, AggregationFn::Sum);
        let result = compute_pivot(&columns, &rows, &[], &cfg, &formats);
        assert!(result.row_roots.is_empty());
        assert!(result.col_roots.is_empty());
        assert_eq!(result.grand_total, Null);
        assert_eq!(result.source_row_count, 0);
    }

    #[test]
    fn null_grouping_values_bucket_under_blank_label() {
        let (columns, mut rows, formats) = fixture();
        rows.push(vec![
            Null,
            Text("Widget".into()),
            Integer(2023),
            Decimal(2.0),
        ]);
        rows.push(vec![
            Null,
            Text("Gadget".into()),
            Integer(2023),
            Decimal(3.0),
        ]);
        let cfg = config(&[0], &[], 3, AggregationFn::Sum);
        let result = compute_pivot(&columns, &rows, &all_rows(&rows), &cfg, &formats);
        let (blank, blank_node) = node_by_label(&result, "(blank)");
        assert_eq!(blank_node.sort_key, Null);
        assert_eq!(result.value(blank, TOTAL_KEY), &Decimal(5.0));
        // Null sorts first, so (blank) is the first root.
        assert_eq!(result.row_roots[0], blank);
    }

    #[test]
    fn source_row_subset_excludes_filtered_rows() {
        let (columns, rows, formats) = fixture();
        let cfg = config(&[0], &[], 3, AggregationFn::Sum);
        // Only the Asia rows (indices 3..6).
        let result = compute_pivot(&columns, &rows, &[3, 4, 5], &cfg, &formats);
        assert_eq!(result.row_roots.len(), 1);
        assert_eq!(result.row_nodes[result.row_roots[0]].label, "Asia");
        assert_eq!(result.grand_total, Decimal(14.0));
        assert_eq!(result.source_row_count, 3);
    }

    #[test]
    fn missing_intersections_read_as_none() {
        let (columns, rows, formats) = fixture();
        let cfg = config(&[0, 1], &[2], 3, AggregationFn::Sum);
        let result = compute_pivot(&columns, &rows, &all_rows(&rows), &cfg, &formats);
        // Asia -> Widget has no 2024 rows.
        let (asia, asia_node) = node_by_label(&result, "Asia");
        let widget = asia_node
            .children
            .iter()
            .copied()
            .find(|&c| result.row_nodes[c].label == "Widget")
            .unwrap();
        let y2024 = result.col_roots[1];
        assert_eq!(result.value(widget, y2024), &Null);
        assert_eq!(result.row_nodes[widget].parent, Some(asia));
    }

    #[test]
    fn value_caption_reflects_aggregation_and_field() {
        let (columns, rows, formats) = fixture();
        let cfg = config(&[0], &[], 3, AggregationFn::Sum);
        let result = compute_pivot(&columns, &rows, &all_rows(&rows), &cfg, &formats);
        assert_eq!(result.value_caption, "Sum of amount");
        assert_eq!(result.row_field_names, vec!["region".to_owned()]);
    }

    #[test]
    fn source_rows_are_not_mutated() {
        let (columns, rows, formats) = fixture();
        let snapshot = rows.clone();
        let cfg = config(&[0, 1], &[2], 3, AggregationFn::Avg);
        let _ = compute_pivot(&columns, &rows, &all_rows(&rows), &cfg, &formats);
        assert_eq!(rows, snapshot);
    }

    #[test]
    fn boolean_and_date_grouping_fields_work() {
        let columns = vec![
            Column::new("flag", ColumnKind::Boolean, 80.0),
            Column::new("when", ColumnKind::Date, 120.0),
            Column::new("n", ColumnKind::Integer, 80.0),
        ];
        let rows = vec![
            vec![CellValue::Boolean(true), CellValue::Date(0), Integer(1)],
            vec![CellValue::Boolean(false), CellValue::Date(0), Integer(2)],
            vec![
                CellValue::Boolean(true),
                CellValue::Date(86_400),
                Integer(3),
            ],
        ];
        let formats = GridConfig::default().resolve_all(&columns);
        let cfg = config(&[0], &[1], 2, AggregationFn::Sum);
        let result = compute_pivot(&columns, &rows, &all_rows(&rows), &cfg, &formats);
        assert_eq!(result.row_roots.len(), 2);
        assert_eq!(result.col_roots.len(), 2);
        // Labels come from the resolved formats (default date is %Y-%m-%d).
        assert_eq!(result.col_nodes[result.col_roots[0]].label, "1970-01-01");
        let t = result
            .row_roots
            .iter()
            .copied()
            .find(|&r| result.row_nodes[r].label == "true")
            .unwrap();
        assert_eq!(result.row_nodes[t].total, Integer(4));
    }

    /// Deterministic xorshift so the randomized tests need no dependency.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> i64 {
            i64::try_from(self.next() % n).unwrap()
        }
    }

    /// Random rows exercising every grouping and aggregation edge: nulls,
    /// distinct raw values that may format alike (several timestamps per
    /// day, `Integer` / `Decimal` in an integer column, `-0.0` / `0.0`,
    /// `Text("(blank)")` next to nulls), mixed numeric kinds, non-numeric values, and integer sums
    /// that overflow `i64` part-way through.
    fn random_data(
        seed: u64,
        n: usize,
    ) -> (Vec<Column>, Vec<Vec<CellValue>>, Vec<ResolvedColumnFormat>) {
        let columns = vec![
            Column::new("text", ColumnKind::Text, 100.0),
            Column::new("int", ColumnKind::Integer, 100.0),
            Column::new("date", ColumnKind::Date, 100.0),
            Column::new("dec", ColumnKind::Decimal, 100.0),
            Column::new("mixed", ColumnKind::Decimal, 100.0),
        ];
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let rows = (0..n)
            .map(|_| {
                let text = match rng.below(9) {
                    0 => Null,
                    1 => Text("(blank)".into()),
                    k => Text(format!("t{}", k % 5)),
                };
                let int = match rng.below(6) {
                    0 => Null,
                    1 => Decimal(rng.below(4) as f64 + 0.4),
                    _ => Integer(rng.below(4)),
                };
                let date = match rng.below(5) {
                    0 => Null,
                    // Several timestamps per day: one group per formatted day.
                    _ => CellValue::Date(rng.below(3) * 86_400 + rng.below(3) * 3_600),
                };
                let dec = match rng.below(7) {
                    0 => Null,
                    1 => Decimal(-0.0),
                    2 => Decimal(0.0),
                    _ => Decimal(rng.below(10_000) as f64 / 7.0),
                };
                let mixed = match rng.below(10) {
                    0 => Null,
                    1 => Text(format!("x{}", rng.below(3))),
                    2 => CellValue::Boolean(rng.below(2) == 0),
                    3 => Integer(i64::MAX - rng.below(3)),
                    4 => Integer(-i64::MAX + rng.below(3)),
                    5 => CellValue::from_decimal_text("12345678901234567890.5").unwrap(),
                    6 => Decimal(rng.below(1_000) as f64 / 3.0),
                    _ => Integer(rng.below(1_000) - 500),
                };
                vec![text, int, date, dec, mixed]
            })
            .collect();
        let formats = GridConfig::default().resolve_all(&columns);
        (columns, rows, formats)
    }

    fn same_cell(a: &CellValue, b: &CellValue) -> bool {
        match (a, b) {
            (Decimal(x), Decimal(y)) => x.to_bits() == y.to_bits(),
            _ => a == b,
        }
    }

    fn assert_same_nodes(a: &[PivotNode], b: &[PivotNode], ctx: &str) {
        assert_eq!(a.len(), b.len(), "{ctx}: node count");
        for (x, y) in a.iter().zip(b) {
            assert_eq!(x.label, y.label, "{ctx}");
            assert!(same_cell(&x.sort_key, &y.sort_key), "{ctx}: sort key");
            assert_eq!(x.depth, y.depth, "{ctx}");
            assert_eq!(x.parent, y.parent, "{ctx}");
            assert_eq!(x.children, y.children, "{ctx}");
            assert!(
                same_cell(&x.total, &y.total),
                "{ctx}: total {:?} vs {:?}",
                x.total,
                y.total
            );
        }
    }

    fn assert_same_result(new: &PivotResult, old: &PivotResult, ctx: &str) {
        assert_same_nodes(&new.row_nodes, &old.row_nodes, ctx);
        assert_same_nodes(&new.col_nodes, &old.col_nodes, ctx);
        assert_eq!(new.row_roots, old.row_roots, "{ctx}");
        assert_eq!(new.col_roots, old.col_roots, "{ctx}");
        assert_eq!(new.values.len(), old.values.len(), "{ctx}: value count");
        for (key, value) in &old.values {
            let got = new.values.get(key).unwrap();
            assert!(same_cell(got, value), "{ctx}: {key:?} {got:?} vs {value:?}");
        }
        assert!(same_cell(&new.grand_total, &old.grand_total), "{ctx}");
        assert_eq!(new.row_depth, old.row_depth, "{ctx}");
        assert_eq!(new.col_depth, old.col_depth, "{ctx}");
        assert_eq!(new.row_field_names, old.row_field_names, "{ctx}");
        assert_eq!(new.col_field_names, old.col_field_names, "{ctx}");
        assert_eq!(new.value_caption, old.value_caption, "{ctx}");
        assert_eq!(new.source_row_count, old.source_row_count, "{ctx}");
    }

    #[test]
    fn rewrite_matches_reference_engine_on_random_data() {
        let layouts: [(&[usize], &[usize]); 7] = [
            (&[0], &[]),
            (&[], &[1]),
            (&[0], &[1]),
            (&[0, 1], &[2]),
            (&[2], &[0, 1]),
            (&[0, 1, 2], &[3]),
            (&[1, 2], &[0, 3]),
        ];
        for seed in 1..=6 {
            let (columns, rows, formats) = random_data(seed, 600);
            // Every other row, to exercise the source-row subset too.
            let subset: Vec<usize> = (0..rows.len()).filter(|r| r % 2 == 0).collect();
            for (row_fields, col_fields) in layouts {
                for agg in AggregationFn::all() {
                    for value_field in [Some(3), Some(4), None] {
                        let cfg = PivotConfig {
                            row_fields: row_fields.to_vec(),
                            column_fields: col_fields.to_vec(),
                            value_field,
                            aggregation: agg,
                            ..PivotConfig::default()
                        };
                        for included in [&all_rows(&rows), &subset] {
                            let new = compute_pivot(&columns, &rows, included, &cfg, &formats);
                            let old = reference::compute_pivot_reference(
                                &columns, &rows, included, &cfg, &formats,
                            );
                            let ctx = format!(
                                "seed {seed} rows {row_fields:?} cols {col_fields:?} {agg:?} value {value_field:?}"
                            );
                            assert_same_result(&new, &old, &ctx);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn raw_values_that_format_alike_share_one_group() {
        let columns = vec![
            Column::new("when", ColumnKind::Date, 120.0),
            Column::new("v", ColumnKind::Integer, 80.0),
        ];
        // The default date format has no time: both timestamps read
        // "1970-01-01" and must land in one group.
        let rows = vec![
            vec![CellValue::Date(3_600), Integer(1)],
            vec![CellValue::Date(0), Integer(10)],
            vec![CellValue::Date(86_400), Integer(100)],
        ];
        let formats = GridConfig::default().resolve_all(&columns);
        let cfg = config(&[0], &[], 1, AggregationFn::Sum);
        let result = compute_pivot(&columns, &rows, &all_rows(&rows), &cfg, &formats);
        assert_eq!(result.row_nodes.len(), 2);
        let (day, node) = node_by_label(&result, "1970-01-01");
        // The first raw value seen stays the group's sort key.
        assert_eq!(node.sort_key, CellValue::Date(3_600));
        assert_eq!(result.value(day, TOTAL_KEY), &Integer(11));
    }

    #[test]
    fn literal_blank_text_merges_with_null_group() {
        let (columns, mut rows, formats) = fixture();
        rows.push(vec![
            Null,
            Text("Widget".into()),
            Integer(2023),
            Decimal(2.0),
        ]);
        rows.push(vec![
            Text("(blank)".into()),
            Text("Widget".into()),
            Integer(2023),
            Decimal(3.0),
        ]);
        let cfg = config(&[0], &[], 3, AggregationFn::Sum);
        let result = compute_pivot(&columns, &rows, &all_rows(&rows), &cfg, &formats);
        let (blank, blank_node) = node_by_label(&result, "(blank)");
        assert_eq!(blank_node.sort_key, Null);
        assert_eq!(result.value(blank, TOTAL_KEY), &Decimal(5.0));
    }

    #[test]
    fn integer_sums_stay_exact_past_f64_precision() {
        // 2^53 + 1 is not representable as f64; an all-integer group must
        // still sum exactly at every rollup level.
        let columns = vec![
            Column::new("g", ColumnKind::Text, 80.0),
            Column::new("v", ColumnKind::Integer, 80.0),
        ];
        let big = 1_i64 << 53;
        let rows = vec![
            vec![Text("a".into()), Integer(big)],
            vec![Text("a".into()), Integer(1)],
            vec![Text("b".into()), Integer(big)],
            vec![Text("b".into()), Integer(3)],
        ];
        let formats = GridConfig::default().resolve_all(&columns);
        let cfg = config(&[0], &[], 1, AggregationFn::Sum);
        let result = compute_pivot(&columns, &rows, &all_rows(&rows), &cfg, &formats);
        let (a, _) = node_by_label(&result, "a");
        assert_eq!(result.value(a, TOTAL_KEY), &Integer(big + 1));
        assert_eq!(result.grand_total, Integer(2 * big + 4));
    }

    #[test]
    fn pivot_without_value_field_still_builds_axes() {
        let (columns, rows, formats) = fixture();
        let cfg = PivotConfig {
            row_fields: vec![0],
            column_fields: vec![2],
            ..PivotConfig::default()
        };
        let result = compute_pivot(&columns, &rows, &all_rows(&rows), &cfg, &formats);
        assert_eq!(result.row_roots.len(), 2);
        assert_eq!(result.col_roots.len(), 2);
        assert!(result.values.is_empty());
        assert_eq!(result.grand_total, Null);
    }
}
