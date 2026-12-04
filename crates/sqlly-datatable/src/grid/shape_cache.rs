//! Finished cell paint retained across frames.
//!
//! Each frame the painter needs, for every visible cell, its shaped text,
//! where that text sits in the cell, any value-label suffix, and the
//! conditional-formatting effect. Producing those means formatting the value,
//! resolving labels, styling spans, and shaping, which is far more work than
//! drawing. This cache keeps the finished result per `(source row, column)`
//! so a steady frame (scrolling, hovering, selecting) pays one map lookup per
//! visible cell and formats nothing.
//!
//! Validity comes from two keys rather than explicit invalidation:
//!
//! * a per-frame **stamp** over every input shared by all cells (theme,
//!   font, formats, conditional rules and statistics, text styler, the
//!   active translator, the grid's data generation): when it changes, every
//!   entry is dropped; and
//! * a per-entry **value fingerprint** plus the column width, so an edited
//!   cell or a resized column reshapes only what changed.

use std::hash::{Hash, Hasher};

use gpui::ShapedLine;

use crate::conditional::CellEffect;
use crate::data::CellValue;
use crate::fxhash::{FxHashMap, FxHasher};

/// Entries kept beyond what the last two frames touched. Past this the
/// cache drops everything not painted recently, so a long scroll through a
/// wide result set cannot grow memory without limit.
const MAX_CELLS: usize = 32_768;

/// Bytes of a text value fed to its fingerprint. The painter never shows
/// more than the visible prefix of a cell (a few thousand characters at
/// most), so a long document is fingerprinted by its length and leading
/// bytes rather than hashed in full every frame.
const FINGERPRINT_TEXT_BYTES: usize = 16 * 1024;

/// Everything the painter needs for one cell, minus its position.
#[derive(Clone)]
pub(crate) struct CellPaint {
    /// Conditional-formatting effect (fills, bar, text color, bold).
    pub(crate) effect: Option<CellEffect>,
    /// The cell holds no value (paints the null placeholder).
    pub(crate) is_null: bool,
    /// Shaped, width-fitted text; `None` when the column is too narrow.
    pub(crate) text: Option<ShapedLine>,
    /// Text x offset from the cell's left edge (alignment applied).
    pub(crate) text_x: f32,
    /// Value-label suffix and its x offset from the cell's left edge.
    pub(crate) suffix: Option<(ShapedLine, f32)>,
}

struct CellEntry {
    value: u64,
    width_bits: u32,
    last_frame: u64,
    paint: CellPaint,
}

struct HeaderEntry {
    name: u64,
    width_bits: u32,
    shaped: Option<ShapedLine>,
}

/// Per-grid cache of finished cell paint, row-number labels, and header
/// labels. Owned by [`crate::GridState`] and only touched during prepaint,
/// so it needs no locking.
#[derive(Default)]
pub(crate) struct PaintCache {
    stamp: u64,
    frame: u64,
    cells: FxHashMap<(usize, usize), CellEntry>,
    row_numbers: FxHashMap<usize, ShapedLine>,
    headers: FxHashMap<usize, HeaderEntry>,
}

impl std::fmt::Debug for PaintCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaintCache")
            .field("cells", &self.cells.len())
            .field("row_numbers", &self.row_numbers.len())
            .field("headers", &self.headers.len())
            .finish()
    }
}

impl PaintCache {
    /// Start a frame. A changed `stamp` (any shared paint input changed)
    /// empties the cache.
    pub(crate) fn begin_frame(&mut self, stamp: u64) {
        if stamp != self.stamp {
            self.stamp = stamp;
            self.cells.clear();
            self.row_numbers.clear();
            self.headers.clear();
        }
        self.frame += 1;
        if self.cells.len() > MAX_CELLS {
            let keep_from = self.frame.saturating_sub(2);
            self.cells.retain(|_, entry| entry.last_frame >= keep_from);
        }
        if self.row_numbers.len() > MAX_CELLS / 8 {
            self.row_numbers.clear();
        }
    }

    /// The finished paint for the cell at `key`, building it with `build`
    /// when missing or when the value or column width changed.
    pub(crate) fn cell(
        &mut self,
        key: (usize, usize),
        value: u64,
        width: f32,
        build: impl FnOnce() -> CellPaint,
    ) -> &CellPaint {
        let frame = self.frame;
        let width_bits = width.to_bits();
        let entry = self.cells.entry(key).or_insert_with(|| CellEntry {
            // Never matches a real fingerprint-and-width pair below, because
            // `paint` is rebuilt whenever this entry was freshly inserted.
            value: !value,
            width_bits,
            last_frame: frame,
            paint: CellPaint {
                effect: None,
                is_null: false,
                text: None,
                text_x: 0.0,
                suffix: None,
            },
        });
        if entry.value != value || entry.width_bits != width_bits {
            entry.paint = build();
            entry.value = value;
            entry.width_bits = width_bits;
        }
        entry.last_frame = frame;
        &entry.paint
    }

    /// The shaped row-number label for `number`.
    pub(crate) fn row_number(
        &mut self,
        number: usize,
        shape: impl FnOnce() -> ShapedLine,
    ) -> &ShapedLine {
        self.row_numbers.entry(number).or_insert_with(shape)
    }

    /// The shaped header label for column `col` named `name`, fitted to
    /// `width`.
    pub(crate) fn header(
        &mut self,
        col: usize,
        name: &str,
        width: f32,
        shape: impl FnOnce() -> Option<ShapedLine>,
    ) -> Option<&ShapedLine> {
        let name_hash = fingerprint_str(name);
        let width_bits = width.to_bits();
        let entry = self.headers.entry(col).or_insert_with(|| HeaderEntry {
            name: !name_hash,
            width_bits,
            shaped: None,
        });
        if entry.name != name_hash || entry.width_bits != width_bits {
            entry.shaped = shape();
            entry.name = name_hash;
            entry.width_bits = width_bits;
        }
        entry.shaped.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn cell_count(&self) -> usize {
        self.cells.len()
    }
}

/// Fingerprint of a cell value, bounded for long text (see
/// [`FINGERPRINT_TEXT_BYTES`]).
pub(crate) fn fingerprint_value(value: &CellValue) -> u64 {
    let mut h = FxHasher::default();
    match value {
        CellValue::None => 0u8.hash(&mut h),
        CellValue::Boolean(b) => {
            1u8.hash(&mut h);
            b.hash(&mut h);
        }
        CellValue::Integer(v) => {
            2u8.hash(&mut h);
            v.hash(&mut h);
        }
        CellValue::Decimal(v) => {
            3u8.hash(&mut h);
            v.to_bits().hash(&mut h);
        }
        CellValue::ExactDecimal(d) => {
            4u8.hash(&mut h);
            d.as_str().hash(&mut h);
        }
        CellValue::Text(s) => {
            5u8.hash(&mut h);
            s.len().hash(&mut h);
            let bytes = s.as_bytes();
            h.write(&bytes[..bytes.len().min(FINGERPRINT_TEXT_BYTES)]);
        }
        CellValue::Date(v) => {
            6u8.hash(&mut h);
            v.hash(&mut h);
        }
    }
    h.finish()
}

fn fingerprint_str(s: &str) -> u64 {
    let mut h = FxHasher::default();
    s.hash(&mut h);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paint() -> CellPaint {
        CellPaint {
            effect: None,
            is_null: false,
            text: Some(ShapedLine::default()),
            text_x: 8.0,
            suffix: None,
        }
    }

    #[test]
    fn steady_lookups_build_once() {
        let mut cache = PaintCache::default();
        let mut builds = 0;
        for _ in 0..3 {
            cache.begin_frame(7);
            cache.cell((3, 1), 42, 100.0, || {
                builds += 1;
                paint()
            });
        }
        assert_eq!(builds, 1);
    }

    #[test]
    fn value_width_or_stamp_changes_rebuild() {
        let mut cache = PaintCache::default();
        let mut builds = 0;
        let mut look = |cache: &mut PaintCache, stamp, value, width| {
            cache.begin_frame(stamp);
            cache.cell((0, 0), value, width, || {
                builds += 1;
                paint()
            });
        };
        look(&mut cache, 1, 10, 100.0);
        look(&mut cache, 1, 11, 100.0); // edited value
        look(&mut cache, 1, 11, 120.0); // resized column
        look(&mut cache, 2, 11, 120.0); // theme/format/data change
        look(&mut cache, 2, 11, 120.0); // steady
        assert_eq!(builds, 4);
        assert_eq!(cache.cell_count(), 1);
    }

    #[test]
    fn stale_entries_are_dropped_past_the_cap() {
        let mut cache = PaintCache::default();
        cache.begin_frame(1);
        for row in 0..MAX_CELLS + 10 {
            cache.cell((row, 0), 1, 10.0, paint);
        }
        // Three frames later, only what those frames touched survives.
        for _ in 0..3 {
            cache.begin_frame(1);
            cache.cell((0, 0), 1, 10.0, paint);
        }
        assert!(cache.cell_count() <= 2);
    }

    #[test]
    fn long_text_fingerprint_is_bounded_but_sees_length_and_prefix() {
        let long = "x".repeat(FINGERPRINT_TEXT_BYTES * 4);
        let a = fingerprint_value(&CellValue::Text(long.clone()));
        let mut longer = long.clone();
        longer.push('y');
        assert_ne!(a, fingerprint_value(&CellValue::Text(longer)));
        let mut changed_prefix = long;
        changed_prefix.replace_range(0..1, "z");
        assert_ne!(a, fingerprint_value(&CellValue::Text(changed_prefix)));
        assert_ne!(
            fingerprint_value(&CellValue::Integer(1)),
            fingerprint_value(&CellValue::Date(1))
        );
    }
}
