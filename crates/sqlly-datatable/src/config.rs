//! Grid-wide configuration: per-kind formatting rules, per-column overrides,
//! and key bindings.
//!
//! [`GridConfig::resolve`] and
//! [`GridConfig::resolve_all`] turn a column index into a fully-merged
//! [`ResolvedColumnFormat`]; the grid caches the resolved list on its state
//! so this work does not repeat on every paint.

use std::collections::HashMap;
use std::sync::Arc;

use crate::conditional::ConditionalRule;
use crate::data::ColumnKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextAlignment {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextCase {
    Upper,
    Lower,
    Title,
    None,
}

/// What [`StringFormat::max_length`] does to longer text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TruncationBehavior {
    /// Keep `max_length - 3` characters and append `...`.
    Ellipsis,
    /// Keep the first `max_length` characters.
    CutOff,
    /// Keep the whole text. Grid cells paint a single line and clip what
    /// does not fit; copy and export keep every character.
    Wrap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RelativeUnit {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Year,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum LabelMode {
    /// Raw key with the label in muted text beside it (`4821  Acme Ltd`).
    #[default]
    Beside,
    /// Label replaces the visible text; copy/sort/filter still use the raw key.
    Replace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum ReplacementTiming {
    BeforeFormat,
    #[default]
    AfterFormat,
}

/// Formatting for numeric (integer / decimal) columns.
///
/// **Negatives and color-blind safety.** `show_negative_red` is a *decorative*
/// channel — a red fill that a red/green-color-blind reader cannot rely on.
/// The accessible channel is always the sign glyph in the formatted text: a
/// leading `-`, or wrapping `( … )` when `negative_parentheses` is set. That
/// glyph is emitted independently of `show_negative_red`, so a negative value
/// is never distinguished by color alone (WCAG 1.4.1). For financial columns,
/// prefer `negative_parentheses` — parentheses wrap the whole number and read
/// far faster than a thin minus when scanning a dense column; the default
/// keeps the leading minus because it is the correct general-purpose sign for
/// non-monetary integers (IDs, counts, deltas).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NumberFormat {
    /// Digits after the decimal point.
    pub decimals: usize,
    /// Paint negative values in the theme's `negative_fg`. Decorative only —
    /// never the sole cue (see the type-level note on color-blind safety).
    pub show_negative_red: bool,
    /// Render negatives as `(123)` instead of `-123`. The stronger,
    /// accounting-standard sign channel for money columns.
    pub negative_parentheses: bool,
    /// Group the integer part with thousands separators (`1,234,567`).
    pub thousands_separator: bool,
    /// Horizontal alignment of the value within its cell.
    pub alignment: TextAlignment,
    /// Character placed between digit groups when `thousands_separator` is
    /// on (`,` → `1,234,567`; `.` → `1.234.567`; `'` → `1'234'567`).
    pub thousands_char: char,
    /// Character between the integer and fractional digits (`.` → `3.14`;
    /// `,` → `3,14`). Also used inside a metric-reduced value (`1,50K`).
    pub decimal_char: char,
    /// Reduce large magnitudes to a metric suffix (`1.50K`, `2.3M`). `None`
    /// (the default) always renders the full number. Display-only: sorting,
    /// numeric filters, and the cell value keep the exact number.
    pub metric: Option<MetricReduction>,
}

impl Default for NumberFormat {
    fn default() -> Self {
        Self {
            decimals: 2,
            show_negative_red: true,
            negative_parentheses: false,
            thousands_separator: true,
            alignment: TextAlignment::Right,
            thousands_char: ',',
            decimal_char: '.',
            metric: None,
        }
    }
}

/// A short metric suffix (`K`, `M`, `Mn`, …) for [`MetricReduction`].
///
/// Stored inline (up to [`MetricLabel::MAX_BYTES`] bytes of UTF-8) so
/// [`NumberFormat`] stays `Copy`. Longer input is cut at the last char
/// boundary that fits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MetricLabel {
    bytes: [u8; MetricLabel::MAX_BYTES],
    len: u8,
}

impl MetricLabel {
    /// Longest label kept, in UTF-8 bytes.
    pub const MAX_BYTES: usize = 15;

    /// Build a label from `text`, truncating at a char boundary when it is
    /// longer than [`Self::MAX_BYTES`].
    #[must_use]
    pub fn new(text: &str) -> Self {
        let mut end = text.len().min(Self::MAX_BYTES);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let mut bytes = [0u8; Self::MAX_BYTES];
        bytes[..end].copy_from_slice(&text.as_bytes()[..end]);
        Self {
            bytes,
            len: end as u8,
        }
    }

    /// The label text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        // `new` only ever stores a whole-char prefix of a `&str`.
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or_default()
    }
}

impl std::fmt::Debug for MetricLabel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), f)
    }
}

impl From<&str> for MetricLabel {
    fn from(text: &str) -> Self {
        Self::new(text)
    }
}

/// Metric reduction for [`NumberFormat::metric`]: a magnitude at or above
/// `threshold` is divided by 1000 until it drops below 1000 (at most five
/// times, through `P`) and shown with the matching suffix — `1234567` →
/// `1.23M` at two decimals. A value that is over the threshold but under
/// 1000 (a threshold below 1000) has no suffix to take and renders in full.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MetricReduction {
    /// Smallest magnitude that is reduced; smaller values render in full.
    pub threshold: u64,
    /// Fraction digits on a reduced value (`1.50K` at 2, `1.5K` at 1).
    pub decimals: usize,
    /// With `decimals == 0`, the fractional remainder (in thousandths) at
    /// which the reduced value rounds up instead of down: `500` rounds
    /// `1.5K` to `2K`, `1000` always rounds down.
    pub step_up_permille: u16,
    /// Suffixes for thousands, millions, billions, trillions, quadrillions.
    pub labels: [MetricLabel; 5],
}

impl Default for MetricReduction {
    fn default() -> Self {
        Self {
            threshold: 1000,
            decimals: 2,
            step_up_permille: 500,
            labels: [
                MetricLabel::new("K"),
                MetricLabel::new("M"),
                MetricLabel::new("G"),
                MetricLabel::new("T"),
                MetricLabel::new("P"),
            ],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelativeDateFormat {
    pub units: Vec<RelativeUnit>,
    pub max_components: usize,
}

impl Default for RelativeDateFormat {
    fn default() -> Self {
        Self {
            units: vec![RelativeUnit::Year, RelativeUnit::Month, RelativeUnit::Day],
            max_components: 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DateFormat {
    pub format: String,
    pub timezone_offset_minutes: i32,
    pub relative: Option<RelativeDateFormat>,
    pub alignment: TextAlignment,
}

impl Default for DateFormat {
    fn default() -> Self {
        Self {
            format: "%Y-%m-%d".into(),
            timezone_offset_minutes: 0,
            relative: None,
            alignment: TextAlignment::Center,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BooleanFormat {
    pub true_text: String,
    pub false_text: String,
    pub alignment: TextAlignment,
}

impl Default for BooleanFormat {
    fn default() -> Self {
        Self {
            true_text: "true".into(),
            false_text: "false".into(),
            alignment: TextAlignment::Center,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StringFormat {
    pub case: TextCase,
    pub max_length: Option<usize>,
    pub truncation: TruncationBehavior,
    pub alignment: TextAlignment,
}

impl Default for StringFormat {
    fn default() -> Self {
        Self {
            case: TextCase::None,
            max_length: None,
            truncation: TruncationBehavior::Ellipsis,
            alignment: TextAlignment::Left,
        }
    }
}

/// How a cell with no value ([`crate::data::CellValue::None`]) is displayed.
/// The grid-wide default is set via [`GridConfig::default_null`]; individual
/// columns can override it through [`ColumnOverride::null`]. Columns without
/// an override use the grid default, and callers that never set
/// `default_null` get the built-in default: italic `NULL` over a distinctive
/// background (`GridTheme::null_bg` / `null_fg`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NullFormat {
    /// Placeholder text shown in the cell.
    pub text: String,
    /// Render the placeholder in italics.
    pub italic: bool,
    /// Fill the cell with the theme's `null_bg` behind the placeholder.
    pub background: bool,
}

impl Default for NullFormat {
    fn default() -> Self {
        Self {
            text: "NULL".into(),
            italic: true,
            background: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplacementRule {
    pub find: String,
    pub replace: String,
}

impl ReplacementRule {
    /// Convenience constructor.
    #[must_use]
    pub fn new(find: impl Into<String>, replace: impl Into<String>) -> Self {
        Self {
            find: find.into(),
            replace: replace.into(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ColumnOverride {
    pub number: Option<NumberFormat>,
    pub date: Option<DateFormat>,
    pub boolean: Option<BooleanFormat>,
    pub string: Option<StringFormat>,
    pub null: Option<NullFormat>,
    pub replacements: Option<Vec<ReplacementRule>>,
    pub replacement_timing: Option<ReplacementTiming>,
    /// Optional per-cell display labels keyed by the formatted raw cell text.
    pub value_labels: Option<Arc<HashMap<String, String>>>,
    pub label_mode: Option<LabelMode>,
    /// Optional tooltip shown after the pointer rests on this column's
    /// header for the process-wide tooltip delay (see
    /// [`crate::tooltip::set_tooltip_show_delay`]). Hosts use it for
    /// column-level facts the header itself cannot carry — e.g. which source
    /// column produced a result column.
    pub header_tooltip: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedColumnFormat {
    pub kind: ColumnKind,
    pub number: NumberFormat,
    pub date: DateFormat,
    pub boolean: BooleanFormat,
    pub string: StringFormat,
    pub null: NullFormat,
    pub replacements: Vec<ReplacementRule>,
    pub replacement_timing: ReplacementTiming,
    pub value_labels: Option<Arc<HashMap<String, String>>>,
    pub label_mode: LabelMode,
}

impl ResolvedColumnFormat {
    #[must_use]
    pub fn alignment(&self) -> TextAlignment {
        match self.kind {
            ColumnKind::Integer | ColumnKind::Decimal => self.number.alignment,
            ColumnKind::Date => self.date.alignment,
            ColumnKind::Boolean => self.boolean.alignment,
            ColumnKind::Text => self.string.alignment,
            ColumnKind::None => TextAlignment::Left,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyBinding {
    pub key: String,
    pub platform: bool,
    pub shift: bool,
    pub alt: bool,
    pub control: bool,
}

impl KeyBinding {
    /// `true` iff `ks` matches this binding and carries no extra modifiers we
    /// did not declare.
    ///
    /// For example, `Cmd+C` matches `copy`; `Cmd+Alt+C` does not unless `alt`
    /// is `true` on the binding. This avoids the previous footgun where
    /// `Cmd+Alt+C` would still satisfy a binding that only declared `Cmd+C`.
    pub fn matches(&self, ks: &gpui::Keystroke) -> bool {
        let required = self.platform || self.shift || self.alt || self.control;
        let actual =
            ks.modifiers.platform || ks.modifiers.shift || ks.modifiers.alt || ks.modifiers.control;
        // If the binding requires nothing at all, only match when the user
        // pressed exactly that key with no modifiers.
        if !required {
            return self.key == ks.key && !actual;
        }
        self.key == ks.key
            && self.platform == ks.modifiers.platform
            && self.shift == ks.modifiers.shift
            && self.alt == ks.modifiers.alt
            && self.control == ks.modifiers.control
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyBindings {
    pub select_all: KeyBinding,
    pub copy: KeyBinding,
    pub copy_with_headers: KeyBinding,
    pub page_up: KeyBinding,
    pub page_down: KeyBinding,
    pub context_menu_modifier_control: bool,
    pub context_menu_modifier_alt: bool,
}

impl Default for KeyBindings {
    fn default() -> Self {
        Self {
            select_all: KeyBinding {
                key: "a".into(),
                platform: true,
                shift: false,
                alt: false,
                control: false,
            },
            copy: KeyBinding {
                key: "c".into(),
                platform: true,
                shift: false,
                alt: false,
                control: false,
            },
            copy_with_headers: KeyBinding {
                key: "c".into(),
                platform: true,
                shift: true,
                alt: false,
                control: false,
            },
            page_up: KeyBinding {
                key: "pageup".into(),
                platform: false,
                shift: false,
                alt: false,
                control: false,
            },
            page_down: KeyBinding {
                key: "pagedown".into(),
                platform: false,
                shift: false,
                alt: false,
                control: false,
            },
            context_menu_modifier_control: true,
            context_menu_modifier_alt: false,
        }
    }
}

// `Eq` is deliberately absent: `conditional_rules` carries `f64` operands and
// `f32` colors, which are only `PartialEq`.
#[derive(Clone, Debug, PartialEq)]
pub struct GridConfig {
    pub key_bindings: KeyBindings,
    pub default_number: NumberFormat,
    pub default_date: DateFormat,
    pub default_boolean: BooleanFormat,
    pub default_string: StringFormat,
    /// Grid-wide display for cells with no value; per-column override via
    /// [`ColumnOverride::null`].
    pub default_null: NullFormat,
    pub default_replacements: Vec<ReplacementRule>,
    pub replacement_timing: ReplacementTiming,
    pub column_overrides: Vec<ColumnOverride>,
    /// Hint painted centered in the data area when the grid has zero rows
    /// (e.g. an empty result set). Host-supplied so it can be localized;
    /// set to an empty string to paint nothing.
    pub empty_text: String,
    /// Whether transient surfaces (context menus, filter panels, popovers,
    /// dialogs, the busy scrim, the pivot drag ghost) fade in on appear.
    /// `true` by default — a fast, native entrance. GPUI exposes no OS
    /// reduce-motion signal, so set this to `false` to honor a system "reduce
    /// motion" preference: every surface then appears instantly. The data
    /// surface (cells, selection, sort) is always instant regardless.
    pub animations: bool,
    /// Minimum interval between repaints driven by wheel and trackpad
    /// scrolling. `None` repaints at the display's refresh rate. A host can
    /// set this (for example to one sixtieth of a second) to roughly halve
    /// the CPU a scroll costs on 120 Hz displays, at a slight loss of
    /// smoothness; scroll input is still applied per event, only the paint
    /// is paced. No effect on displays at or below the paced rate.
    pub scroll_repaint_interval: Option<std::time::Duration>,
    /// Conditional-formatting rules (per-cell colors, color scales, data
    /// bars), each targeting a column by name. Empty by default — with no
    /// rules the feature costs a single check per paint. See
    /// [`crate::conditional`] for semantics.
    pub conditional_rules: Vec<ConditionalRule>,
    /// Host hook that colors runs of cell text (e.g. JSON/XML syntax
    /// coloring). `None` by default — cells paint in one color. See
    /// [`crate::text_style`].
    pub cell_text_styler: Option<crate::text_style::CellStyler>,
}

impl Default for GridConfig {
    fn default() -> Self {
        Self {
            key_bindings: KeyBindings::default(),
            default_number: NumberFormat::default(),
            default_date: DateFormat::default(),
            default_boolean: BooleanFormat::default(),
            default_string: StringFormat::default(),
            default_null: NullFormat::default(),
            default_replacements: vec![],
            replacement_timing: ReplacementTiming::AfterFormat,
            column_overrides: vec![],
            empty_text: "No rows".into(),
            animations: true,
            scroll_repaint_interval: None,
            conditional_rules: vec![],
            cell_text_styler: None,
        }
    }
}

impl GridConfig {
    /// Resolve the format for a single column. Returns a freshly-merged
    /// [`ResolvedColumnFormat`] every call; the grid state caches the result.
    #[must_use]
    pub fn resolve(&self, col_idx: usize, kind: ColumnKind) -> ResolvedColumnFormat {
        let o = self.column_overrides.get(col_idx);
        ResolvedColumnFormat {
            kind,
            number: o.and_then(|o| o.number).unwrap_or(self.default_number),
            date: o
                .and_then(|o| o.date.clone())
                .unwrap_or_else(|| self.default_date.clone()),
            boolean: o
                .and_then(|o| o.boolean.clone())
                .unwrap_or_else(|| self.default_boolean.clone()),
            string: o
                .and_then(|o| o.string.clone())
                .unwrap_or_else(|| self.default_string.clone()),
            null: o
                .and_then(|o| o.null.clone())
                .unwrap_or_else(|| self.default_null.clone()),
            replacements: o
                .and_then(|o| o.replacements.clone())
                .unwrap_or_else(|| self.default_replacements.clone()),
            replacement_timing: o
                .and_then(|o| o.replacement_timing)
                .unwrap_or(self.replacement_timing),
            value_labels: o.and_then(|o| o.value_labels.clone()),
            label_mode: o.and_then(|o| o.label_mode).unwrap_or(LabelMode::Beside),
        }
    }

    /// Resolve formats for every column. Used during state initialization and
    /// when the config changes.
    #[must_use]
    pub fn resolve_all(&self, columns: &[crate::data::Column]) -> Vec<ResolvedColumnFormat> {
        columns
            .iter()
            .enumerate()
            .map(|(i, c)| self.resolve(i, c.kind))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::Keystroke;

    fn ks(key: &str, platform: bool, shift: bool, alt: bool, control: bool) -> Keystroke {
        Keystroke {
            key: key.into(),
            modifiers: gpui::Modifiers {
                platform,
                shift,
                alt,
                control,
                function: false,
            },
            ..Default::default()
        }
    }

    #[test]
    fn animations_default_on() {
        // The datatable ships motion enabled by default; hosts opt out for a
        // reduce-motion preference. Locking the default guards against a silent
        // flip that would ship the crate mute.
        assert!(GridConfig::default().animations);
    }

    #[test]
    fn conditional_rules_default_empty() {
        // Conditional formatting must be opt-in: the empty default is what
        // lets paint skip the feature behind a single check.
        assert!(GridConfig::default().conditional_rules.is_empty());
    }

    #[test]
    fn resolve_uses_defaults_without_override() {
        let cfg = GridConfig::default();
        let cols = vec![
            crate::data::Column::new("a", ColumnKind::Text, 80.0),
            crate::data::Column::new("b", ColumnKind::Integer, 80.0),
        ];
        let resolved = cfg.resolve_all(&cols);
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].kind, ColumnKind::Text);
        assert_eq!(resolved[1].kind, ColumnKind::Integer);
        assert_eq!(resolved[0].number.alignment, TextAlignment::Right);
        assert_eq!(resolved[0].string.alignment, TextAlignment::Left);
    }

    #[test]
    fn resolve_uses_per_column_override() {
        let cfg = GridConfig {
            column_overrides: vec![
                ColumnOverride {
                    number: Some(NumberFormat {
                        decimals: 4,
                        ..NumberFormat::default()
                    }),
                    ..Default::default()
                },
                ColumnOverride::default(),
            ],
            ..GridConfig::default()
        };
        let cols = vec![
            crate::data::Column::new("a", ColumnKind::Decimal, 80.0),
            crate::data::Column::new("b", ColumnKind::Decimal, 80.0),
        ];
        let resolved = cfg.resolve_all(&cols);
        assert_eq!(resolved[0].number.decimals, 4);
        assert_eq!(resolved[1].number.decimals, 2);
    }

    #[test]
    fn key_binding_matches_exact_modifier_set() {
        let binding = KeyBinding {
            key: "c".into(),
            platform: true,
            shift: false,
            alt: false,
            control: false,
        };
        assert!(binding.matches(&ks("c", true, false, false, false)));
        // Adding extra modifiers (Alt) should NOT match a binding that didn't request it.
        assert!(!binding.matches(&ks("c", true, false, true, false)));
        assert!(!binding.matches(&ks("c", true, false, false, true)));
        // Wrong key never matches.
        assert!(!binding.matches(&ks("x", true, false, false, false)));
    }

    #[test]
    fn key_binding_with_no_required_modifier_only_matches_bare_key() {
        let binding = KeyBinding {
            key: "pagedown".into(),
            platform: false,
            shift: false,
            alt: false,
            control: false,
        };
        assert!(binding.matches(&ks("pagedown", false, false, false, false)));
        assert!(!binding.matches(&ks("pagedown", true, false, false, false)));
    }

    #[test]
    fn key_binding_with_alt_true_accepts_alt_modifier() {
        let binding = KeyBinding {
            key: "c".into(),
            platform: true,
            shift: false,
            alt: true,
            control: false,
        };
        assert!(binding.matches(&ks("c", true, false, true, false)));
        assert!(!binding.matches(&ks("c", true, false, false, false)));
    }
}
