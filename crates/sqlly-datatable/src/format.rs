//! Pure cell formatting: numbers, dates, strings, booleans, filter matching.
//!
//! All functions here are intentionally GPUI-free so they can be reused for
//! exports, server-side previews, and tests. The widget layer calls
//! [`format_cell`] on every visible cell during paint and on every
//! clipboard-copy; tests below document the public behavior.

use crate::config::{
    DateFormat, LabelMode, MetricReduction, NumberFormat, RelativeDateFormat, RelativeUnit,
    ReplacementRule, ReplacementTiming, ResolvedColumnFormat, StringFormat, TextAlignment,
    TextCase, TruncationBehavior,
};
use crate::data::{CellValue, ColumnKind};
use crate::decimal::ExactDecimal;
use std::borrow::Cow;
use std::fmt::Write as _;

// `std::time::SystemTime::now()` is unimplemented on wasm32-unknown-unknown
// (it panics), so the web build reads the clock through `web-time`, which has
// an identical API backed by the JS `Date`.
#[cfg(not(target_arch = "wasm32"))]
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(target_arch = "wasm32")]
use web_time::{SystemTime, UNIX_EPOCH};

/// Format any cell into the user-visible text plus a "is negative" flag that
/// lets paint code color it red without re-parsing the text.
#[must_use]
pub fn format_cell(value: &CellValue, fmt: &ResolvedColumnFormat) -> (String, bool) {
    let mut out = String::new();
    let negative = format_cell_into(value, fmt, &mut out);
    (out, negative)
}

/// [`format_cell`] into a caller-owned buffer, which is cleared first.
/// Returns the "is negative" flag. Reusing one buffer across many cells (a
/// paint pass, an export, a filter scan) avoids an allocation per cell.
pub fn format_cell_into(value: &CellValue, fmt: &ResolvedColumnFormat, out: &mut String) -> bool {
    out.clear();
    let negative = match (value, &fmt.kind) {
        (CellValue::Text(s), ColumnKind::Text) => {
            if fmt.replacement_timing == ReplacementTiming::BeforeFormat
                && !fmt.replacements.is_empty()
            {
                let replaced = apply_replacements(s, &fmt.replacements);
                write_string(out, &replaced, &fmt.string);
            } else {
                write_string(out, s, &fmt.string);
            }
            false
        }
        (CellValue::Integer(v), ColumnKind::Integer) => {
            write_integer(out, *v, &fmt.number);
            *v < 0
        }
        (CellValue::Decimal(v), ColumnKind::Decimal | ColumnKind::Integer) => {
            write_number(out, *v, &fmt.number);
            *v < 0.0
        }
        (CellValue::Integer(v), ColumnKind::Decimal) => {
            if fmt.number.decimals == 0 {
                write_integer(out, *v, &fmt.number);
            } else {
                write_number(out, *v as f64, &fmt.number);
            }
            *v < 0
        }
        (CellValue::ExactDecimal(d), ColumnKind::Decimal | ColumnKind::Integer) => {
            out.push_str(&format_exact_decimal(d, &fmt.number));
            d.is_negative()
        }
        (CellValue::Date(ts), _) => {
            write_date(out, *ts, &fmt.date);
            false
        }
        (CellValue::Boolean(b), ColumnKind::Boolean) => {
            write_boolean(out, *b, &fmt.boolean);
            false
        }
        (CellValue::None, _) => false,
        (CellValue::Text(s), _) => {
            out.push_str(s);
            false
        }
        (CellValue::Integer(v), _) => {
            let _ = write!(out, "{v}");
            *v < 0
        }
        (CellValue::Decimal(v), _) => {
            let _ = write!(out, "{v}");
            *v < 0.0
        }
        (CellValue::ExactDecimal(d), _) => {
            out.push_str(d.as_str());
            d.is_negative()
        }
        (CellValue::Boolean(b), _) => {
            write_boolean(out, *b, &fmt.boolean);
            false
        }
    };

    if fmt.replacement_timing == ReplacementTiming::AfterFormat && !fmt.replacements.is_empty() {
        if let Cow::Owned(replaced) = apply_replacements(out, &fmt.replacements) {
            *out = replaced;
        }
    }
    negative
}

/// Format a `CellValue::Integer` against a [`NumberFormat`] without first
/// casting through `f64`. This preserves full `i64` precision for values
/// larger than `2^53`.
#[must_use]
pub fn format_integer(value: i64, fmt: &NumberFormat) -> String {
    let mut out = String::new();
    write_integer(&mut out, value, fmt);
    out
}

fn write_integer(out: &mut String, value: i64, fmt: &NumberFormat) {
    if fmt.decimals != 0 {
        // Decimals require a fractional part; route through the f64 path.
        // We accept the f64 round-trip because the user explicitly asked for
        // fractional display.
        write_number(out, value as f64, fmt);
        return;
    }
    let magnitude = value.unsigned_abs();
    if let Some(body) = fmt
        .metric
        .as_ref()
        .filter(|metric| magnitude >= metric.threshold)
        .and_then(|metric| metric_body(magnitude as f64, metric, fmt))
    {
        write_signed(out, value < 0, fmt, |out| out.push_str(&body));
        return;
    }
    let mut digits = [0u8; 20];
    let plain = u64_digits(magnitude, &mut digits);
    write_signed(out, value < 0, fmt, |out| {
        push_localized_digits(out, plain, fmt);
    });
}

/// The decimal digits of `n`, written into the end of `buf`.
fn u64_digits(mut n: u64, buf: &mut [u8; 20]) -> &str {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    // Only ASCII digits were written.
    std::str::from_utf8(&buf[i..]).unwrap_or("0")
}

/// Format a `f64` against a [`NumberFormat`]. Negative formatting
/// (parentheses vs leading minus), thousands grouping and its character, the
/// decimal character, and metric reduction are driven by the format options.
#[must_use]
pub fn format_number(value: f64, fmt: &NumberFormat) -> String {
    let mut out = String::new();
    write_number(&mut out, value, fmt);
    out
}

fn write_number(out: &mut String, value: f64, fmt: &NumberFormat) {
    let abs = value.abs();
    if let Some(body) = fmt
        .metric
        .as_ref()
        .filter(|metric| abs.is_finite() && abs >= metric.threshold as f64)
        .and_then(|metric| metric_body(abs, metric, fmt))
    {
        write_signed(out, value < 0.0, fmt, |out| out.push_str(&body));
        return;
    }
    with_scratch(|plain| {
        plain_fixed_into(plain, abs, fmt.decimals);
        write_signed(out, value < 0.0, fmt, |out| {
            push_localized_digits(out, plain, fmt);
        });
    });
}

/// Run `f` with an empty thread-local scratch buffer, so intermediate digit
/// strings on the paint path do not allocate per cell.
fn with_scratch<R>(f: impl FnOnce(&mut String) -> R) -> R {
    thread_local! {
        static SCRATCH: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    }
    SCRATCH.with(|cell| match cell.try_borrow_mut() {
        Ok(mut buf) => {
            buf.clear();
            f(&mut buf)
        }
        // Re-entered (cannot happen today); fall back to a fresh buffer.
        Err(_) => f(&mut String::new()),
    })
}

/// Magnitudes from here up have integer digits that `{:.N}` would print
/// from the binary expansion rather than the value the source meant: `1e23`
/// prints as `99999999999999991611392`.
const F64_EXACT_INT_LIMIT: f64 = 9_007_199_254_740_992.0; // 2^53

/// `abs` (non-negative) as plain digits with exactly `decimals` fraction
/// digits. Below 2^53 this is the standard fixed formatting; above it the
/// shortest round-trip digits are rounded instead, so a large `f64` paints as
/// the decimal it was parsed from (`12345678901234500000`, not
/// `12345678901234499584`).
fn plain_fixed_into(out: &mut String, abs: f64, decimals: usize) {
    if abs.is_finite() && abs >= F64_EXACT_INT_LIMIT {
        // `Display` for f64 is the shortest round-trip form, never exponential.
        if let Some(exact) = ExactDecimal::parse(&abs.to_string()) {
            out.push_str(&exact.rounded_magnitude(decimals));
            return;
        }
    }
    let _ = write!(out, "{abs:.decimals$}");
}

/// Format a [`CellValue::ExactDecimal`] against a [`NumberFormat`] from its
/// digits, so a value wider than `f64` paints exactly. Rounds half away from
/// zero. Metric reduction is approximate by design and uses the nearest `f64`.
#[must_use]
pub fn format_exact_decimal(value: &ExactDecimal, fmt: &NumberFormat) -> String {
    let abs = value.to_f64().abs();
    let reduced = fmt
        .metric
        .as_ref()
        .filter(|metric| abs.is_finite() && abs >= metric.threshold as f64)
        .and_then(|metric| metric_body(abs, metric, fmt));
    let body =
        reduced.unwrap_or_else(|| localize_digits(&value.rounded_magnitude(fmt.decimals), fmt));
    let mut out = String::with_capacity(body.len() + 2);
    write_signed(&mut out, value.is_negative(), fmt, |out| {
        out.push_str(&body)
    });
    out
}

/// Write `body` (via `write_body`) with the format's negative-sign channel.
fn write_signed(
    out: &mut String,
    negative: bool,
    fmt: &NumberFormat,
    write_body: impl FnOnce(&mut String),
) {
    if !negative {
        write_body(out);
    } else if fmt.negative_parentheses {
        out.push('(');
        write_body(out);
        out.push(')');
    } else {
        out.push('-');
        write_body(out);
    }
}

/// Re-spell a plain `1234567.89` digit string with the format's grouping and
/// decimal characters.
fn localize_digits(plain: &str, fmt: &NumberFormat) -> String {
    let mut out = String::with_capacity(plain.len() + plain.len() / 3);
    push_localized_digits(&mut out, plain, fmt);
    out
}

fn push_localized_digits(out: &mut String, plain: &str, fmt: &NumberFormat) {
    let (int_part, frac_part) = match plain.split_once('.') {
        Some((i, d)) => (i, Some(d)),
        None => (plain, None),
    };
    if fmt.thousands_separator {
        push_grouped(out, int_part, fmt.thousands_char);
    } else {
        out.push_str(int_part);
    }
    if let Some(frac) = frac_part {
        out.push(fmt.decimal_char);
        out.push_str(frac);
    }
}

/// The unsigned body of a metric-reduced magnitude (`1.50K`), or `None`
/// when the magnitude is under 1000 and so has no suffix to take.
fn metric_body(abs: f64, metric: &MetricReduction, fmt: &NumberFormat) -> Option<String> {
    let mut scaled = abs;
    let mut unit = 0usize;
    while scaled >= 1000.0 && unit < metric.labels.len() {
        scaled /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        return None;
    }
    let label = metric.labels[unit - 1].as_str();
    let digits = if metric.decimals > 0 {
        format!("{scaled:.*}", metric.decimals)
    } else {
        let whole = scaled.floor();
        let step_up = f64::from(metric.step_up_permille) / 1000.0;
        let rounded = if scaled - whole >= step_up {
            whole + 1.0
        } else {
            whole
        };
        format!("{rounded:.0}")
    };
    let digits = localize_digits(&digits, fmt);
    if metric.labels == MetricReduction::default().labels {
        let key = match unit {
            1 => "datatable.format.metric.thousands",
            2 => "datatable.format.metric.millions",
            3 => "datatable.format.metric.billions",
            4 => "datatable.format.metric.trillions",
            _ => "datatable.format.metric.quadrillions",
        };
        Some(crate::localization::format(key, &[("value", &digits)]))
    } else {
        Some(format!("{digits}{label}"))
    }
}

fn push_grouped(out: &mut String, int_part: &str, sep: char) {
    let len = int_part.chars().count();
    out.reserve(int_part.len() + len / 3);
    for (i, c) in int_part.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(sep);
        }
        out.push(c);
    }
}

/// Format a Unix timestamp (seconds). When `fmt.relative` is set, the result
/// is a "2 days ago" / "in 3 weeks" string relative to `SystemTime::now()`;
/// use [`format_date_at`] to inject a frozen clock for tests.
#[must_use]
pub fn format_date(ts: i64, fmt: &DateFormat) -> String {
    let mut out = String::new();
    write_date(&mut out, ts, fmt);
    out
}

fn write_date(out: &mut String, ts: i64, fmt: &DateFormat) {
    let adjusted_ts = ts.saturating_add(i64::from(fmt.timezone_offset_minutes) * 60);
    if let Some(relative) = &fmt.relative {
        // Only relative dates need the clock.
        let adjusted_now =
            current_unix_seconds().saturating_add(i64::from(fmt.timezone_offset_minutes) * 60);
        out.push_str(&format_relative_date(adjusted_ts, adjusted_now, relative));
    } else {
        write_date_pattern(out, adjusted_ts, &fmt.format);
    }
}

/// Same as [`format_date`] but with an explicit `now` timestamp so tests can
/// pin the relative-date output to a known clock.
#[must_use]
pub fn format_date_at(ts: i64, now: i64, fmt: &DateFormat) -> String {
    let offset = i64::from(fmt.timezone_offset_minutes) * 60;
    let adjusted_ts = ts.saturating_add(offset);
    if let Some(relative) = &fmt.relative {
        return format_relative_date(adjusted_ts, now.saturating_add(offset), relative);
    }
    let mut out = String::new();
    write_date_pattern(&mut out, adjusted_ts, &fmt.format);
    out
}

fn current_unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Expand a strftime-style pattern in one pass. Supported: `%Y %y %m %d %H
/// %M %S %B %b %A %a`, and `%%` for a literal percent sign. Anything else is
/// copied through unchanged. Substituted text is never re-scanned, so a
/// localized month name containing `%` cannot be expanded again.
fn write_date_pattern(out: &mut String, ts: i64, format: &str) {
    let (year, month, day, hour, min, sec) = timestamp_to_components(ts);
    let mut rest = format;
    while let Some(pos) = rest.find('%') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        let mut chars = after.chars();
        let Some(spec) = chars.next() else {
            out.push('%');
            rest = after;
            break;
        };
        match spec {
            'Y' => {
                let _ = write!(out, "{year:04}");
            }
            'y' => {
                let _ = write!(out, "{:02}", year.rem_euclid(100));
            }
            'm' => {
                let _ = write!(out, "{month:02}");
            }
            'd' => {
                let _ = write!(out, "{day:02}");
            }
            'H' => {
                let _ = write!(out, "{hour:02}");
            }
            'M' => {
                let _ = write!(out, "{min:02}");
            }
            'S' => {
                let _ = write!(out, "{sec:02}");
            }
            'B' => out.push_str(&month_name(month, false)),
            'b' => out.push_str(&month_name(month, true)),
            'A' => out.push_str(&day_name(ts, false)),
            'a' => out.push_str(&day_name(ts, true)),
            '%' => out.push('%'),
            other => {
                out.push('%');
                out.push(other);
            }
        }
        rest = chars.as_str();
    }
    out.push_str(rest);
}

#[must_use]
pub fn format_relative_date(ts: i64, now: i64, relative: &RelativeDateFormat) -> String {
    let diff = ts - now;
    if diff == 0 {
        return crate::localization::text("datatable.format.relative.now");
    }
    let abs_diff = diff.unsigned_abs();
    let components = break_down_duration(abs_diff, &relative.units);
    let parts: Vec<String> = components
        .iter()
        .take(relative.max_components)
        .map(|(unit, count)| format!("{} {}", count, unit_name(unit, *count)))
        .collect();
    if parts.is_empty() {
        return crate::localization::text("datatable.format.relative.now");
    }
    let joined = parts.join(&crate::localization::text(
        "datatable.format.relative.component_separator",
    ));
    let key = if diff > 0 {
        "datatable.format.relative.future"
    } else {
        "datatable.format.relative.past"
    };
    crate::localization::format(key, &[("duration", &joined)])
}

fn break_down_duration(seconds: u64, units: &[RelativeUnit]) -> Vec<(RelativeUnit, u64)> {
    let mut remaining = seconds;
    let mut result = vec![];
    let ordered = order_units_desc(units);
    for unit in ordered {
        let size = unit_seconds(unit);
        if size > 0 && remaining >= size {
            let count = remaining / size;
            remaining %= size;
            result.push((unit, count));
        }
    }
    result
}

fn order_units_desc(units: &[RelativeUnit]) -> Vec<RelativeUnit> {
    let all = [
        RelativeUnit::Year,
        RelativeUnit::Month,
        RelativeUnit::Week,
        RelativeUnit::Day,
        RelativeUnit::Hour,
        RelativeUnit::Minute,
        RelativeUnit::Second,
    ];
    all.iter().copied().filter(|u| units.contains(u)).collect()
}

fn unit_seconds(unit: RelativeUnit) -> u64 {
    match unit {
        RelativeUnit::Year => 31_557_600,
        RelativeUnit::Month => 2_630_016,
        RelativeUnit::Week => 604_800,
        RelativeUnit::Day => 86_400,
        RelativeUnit::Hour => 3_600,
        RelativeUnit::Minute => 60,
        RelativeUnit::Second => 1,
    }
}

fn unit_name(unit: &RelativeUnit, count: u64) -> String {
    let stem = match unit {
        RelativeUnit::Year => "year",
        RelativeUnit::Month => "month",
        RelativeUnit::Week => "week",
        RelativeUnit::Day => "day",
        RelativeUnit::Hour => "hour",
        RelativeUnit::Minute => "minute",
        RelativeUnit::Second => "second",
    };
    let number = if count == 1 { "singular" } else { "plural" };
    crate::localization::text(&format!("datatable.format.relative.{stem}_{number}"))
}

fn write_boolean(out: &mut String, b: bool, fmt: &crate::config::BooleanFormat) {
    // The stock texts follow the active locale; custom texts are verbatim.
    if b {
        if fmt.true_text == "true" {
            out.push_str(&crate::localization::text("datatable.format.boolean.true"));
        } else {
            out.push_str(&fmt.true_text);
        }
    } else if fmt.false_text == "false" {
        out.push_str(&crate::localization::text("datatable.format.boolean.false"));
    } else {
        out.push_str(&fmt.false_text);
    }
}

/// Format text according to a [`StringFormat`]: case, length, truncation.
#[must_use]
pub fn format_string(s: &str, fmt: &StringFormat) -> String {
    let mut out = String::with_capacity(s.len());
    write_string(&mut out, s, fmt);
    out
}

fn write_string(out: &mut String, s: &str, fmt: &StringFormat) {
    let cased: Cow<'_, str> = match fmt.case {
        TextCase::Upper => Cow::Owned(s.to_uppercase()),
        TextCase::Lower => Cow::Owned(s.to_lowercase()),
        TextCase::Title => Cow::Owned(title_case(s)),
        TextCase::None => Cow::Borrowed(s),
    };
    match fmt.max_length {
        // `Wrap` never shortens the text: the cell clips what does not fit,
        // and copy/export keep every character.
        Some(max) if fmt.truncation != TruncationBehavior::Wrap => {
            push_truncated(out, &cased, max, fmt.truncation);
        }
        _ => out.push_str(&cased),
    }
}

fn push_truncated(out: &mut String, s: &str, max: usize, mode: TruncationBehavior) {
    // Byte index of the char boundary after `n` chars, if the text is longer.
    let cut_at = |n: usize| s.char_indices().nth(n).map(|(i, _)| i);
    let Some(limit) = cut_at(max) else {
        out.push_str(s);
        return;
    };
    match mode {
        TruncationBehavior::Ellipsis if max >= 3 => {
            out.push_str(&s[..cut_at(max - 3).unwrap_or(limit)]);
            out.push_str("...");
        }
        _ => out.push_str(&s[..limit]),
    }
}

/// Upper-case the first letter of every word, keeping the original
/// whitespace (runs of spaces, tabs, line breaks) intact.
fn title_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut at_word_start = true;
    for c in s.chars() {
        if c.is_whitespace() {
            out.push(c);
            at_word_start = true;
        } else if at_word_start {
            out.extend(c.to_uppercase());
            at_word_start = false;
        } else {
            out.push(c);
        }
    }
    out
}

fn apply_replacements<'a>(s: &'a str, rules: &[ReplacementRule]) -> Cow<'a, str> {
    let mut result = Cow::Borrowed(s);
    for rule in rules {
        if !rule.find.is_empty() && result.contains(rule.find.as_str()) {
            result = Cow::Owned(result.replace(&rule.find, &rule.replace));
        }
    }
    result
}

/// Days either side of the epoch beyond which years no longer fit `i32`
/// (about ±1.9 billion years); timestamps past it clamp to the limit.
const MAX_ABS_DAYS: i64 = 700_000_000_000;

fn timestamp_to_components(ts: i64) -> (i32, u32, u32, u32, u32, u32) {
    let days = ts.div_euclid(86_400).clamp(-MAX_ABS_DAYS, MAX_ABS_DAYS);
    let secs = ts.rem_euclid(86_400) as u32;
    let hour = secs / 3600;
    let min = (secs % 3600) / 60;
    let sec = secs % 60;
    let (year, month, day) = days_to_ymd(days);
    (year, month, day, hour, min, sec)
}

fn days_to_ymd(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = i64::from(yoe) + era * 400;
    let y = i32::try_from(y).unwrap_or(if y < 0 { i32::MIN } else { i32::MAX });
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y.saturating_add(1) } else { y };
    (year, m, d)
}

fn month_name(month: u32, abbreviated: bool) -> String {
    const MONTHS: &[&str] = &[
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    let Some(month) = month
        .checked_sub(1)
        .and_then(|index| MONTHS.get(index as usize))
    else {
        return crate::localization::text("datatable.format.date.unknown_month");
    };
    let suffix = if abbreviated { "_abbreviated" } else { "" };
    crate::localization::text(&format!("datatable.format.date.month_{month}{suffix}"))
}

fn day_name(ts: i64, abbreviated: bool) -> String {
    const DAYS: &[&str] = &[
        "sunday",
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
    ];
    let day_of_week = (ts.div_euclid(86_400) + 4).rem_euclid(7) as usize;
    let Some(day) = DAYS.get(day_of_week) else {
        return crate::localization::text("datatable.format.date.unknown_day");
    };
    let suffix = if abbreviated { "_abbreviated" } else { "" };
    crate::localization::text(&format!("datatable.format.date.day_{day}{suffix}"))
}

/// Case-insensitive substring filter against the user-visible rendered text.
/// Empty filter always matches.
#[must_use]
pub fn cell_matches_filter(value: &CellValue, fmt: &ResolvedColumnFormat, filter: &str) -> bool {
    if filter.is_empty() {
        return true;
    }
    let (formatted, _) = format_cell(value, fmt);
    formatted.to_lowercase().contains(&filter.to_lowercase())
}

#[must_use]
pub fn alignment_for(fmt: &ResolvedColumnFormat) -> TextAlignment {
    fmt.alignment()
}

/// Paint-only FK label shaping. Copy, sort, and filter continue to use
/// [`format_cell`] on the raw value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueLabelPaint {
    pub primary: String,
    pub suffix: Option<String>,
    pub tooltip: Option<String>,
}

#[must_use]
pub fn value_label_paint(raw: &str, fmt: &ResolvedColumnFormat) -> ValueLabelPaint {
    let Some(labels) = fmt.value_labels.as_ref() else {
        return ValueLabelPaint {
            primary: raw.to_string(),
            suffix: None,
            tooltip: None,
        };
    };
    let Some(label) = labels.get(raw) else {
        return ValueLabelPaint {
            primary: raw.to_string(),
            suffix: None,
            tooltip: None,
        };
    };
    match fmt.label_mode {
        LabelMode::Replace => ValueLabelPaint {
            primary: label.clone(),
            suffix: None,
            tooltip: Some(raw.to_string()),
        },
        LabelMode::Beside => ValueLabelPaint {
            primary: raw.to_string(),
            suffix: Some(format!("  {label}")),
            tooltip: None,
        },
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::config::{BooleanFormat, MetricLabel, StringFormat};
    use crate::data::{Column, ColumnKind};

    fn plain_resolved(kind: ColumnKind) -> ResolvedColumnFormat {
        ResolvedColumnFormat {
            kind,
            number: NumberFormat::default(),
            date: DateFormat::default(),
            boolean: BooleanFormat::default(),
            string: StringFormat::default(),
            null: crate::config::NullFormat::default(),
            replacements: vec![],
            replacement_timing: ReplacementTiming::AfterFormat,
            value_labels: None,
            label_mode: LabelMode::Beside,
        }
    }

    #[test]
    fn format_integer_preserves_precision_above_2_pow_53() {
        // Value that loses exactness through f64; format_integer must keep it.
        let big = 9_007_199_254_740_993_i64;
        let fmt = NumberFormat {
            decimals: 0,
            thousands_separator: false,
            ..NumberFormat::default()
        };
        let s = format_integer(big, &fmt);
        assert_eq!(s, "9007199254740993");
    }

    #[test]
    fn format_integer_with_separators() {
        let fmt = NumberFormat {
            decimals: 0,
            thousands_separator: true,
            ..NumberFormat::default()
        };
        assert_eq!(format_integer(1_234_567, &fmt), "1,234,567");
        assert_eq!(format_integer(-1_234_567, &fmt), "-1,234,567");
    }

    #[test]
    fn format_integer_with_parentheses() {
        let fmt = NumberFormat {
            decimals: 0,
            negative_parentheses: true,
            ..NumberFormat::default()
        };
        assert_eq!(format_integer(-42, &fmt), "(42)");
    }

    /// Color-blind safety invariant: a negative value must always carry a
    /// non-color sign channel in its text (leading `-` or `( … )`), whether or
    /// not the decorative red fill is enabled. A red/green-color-blind reader
    /// relies entirely on this glyph, so it can never be gated behind
    /// `show_negative_red`. Guards WCAG 1.4.1 (use of color) for every
    /// negative-styling combination, across integer and decimal paths.
    #[test]
    fn negatives_always_carry_a_non_color_sign_channel() {
        for red in [false, true] {
            for parens in [false, true] {
                let fmt = NumberFormat {
                    decimals: 2,
                    show_negative_red: red,
                    negative_parentheses: parens,
                    ..NumberFormat::default()
                };
                let signed =
                    |s: &str| s.starts_with('-') || (s.starts_with('(') && s.ends_with(')'));
                for dec in [format_number(-1_493.17, &fmt), format_number(-0.01, &fmt)] {
                    assert!(
                        signed(&dec),
                        "decimal negative lacks sign channel: {dec:?} (red={red}, parens={parens})"
                    );
                }
                let int = format_integer(
                    -42,
                    &NumberFormat {
                        decimals: 0,
                        show_negative_red: red,
                        negative_parentheses: parens,
                        ..NumberFormat::default()
                    },
                );
                assert!(
                    signed(&int),
                    "integer negative lacks sign channel: {int:?} (red={red}, parens={parens})"
                );
            }
        }
    }

    fn chars_fmt(decimals: usize, thousands_char: char, decimal_char: char) -> NumberFormat {
        NumberFormat {
            decimals,
            thousands_char,
            decimal_char,
            ..NumberFormat::default()
        }
    }

    #[test]
    fn format_number_uses_configured_grouping_and_decimal_chars() {
        assert_eq!(
            format_number(1_234_567.891, &chars_fmt(2, '.', ',')),
            "1.234.567,89"
        );
        assert_eq!(
            format_number(1_234_567.891, &chars_fmt(2, ' ', ',')),
            "1 234 567,89"
        );
        assert_eq!(
            format_number(-1_234_567.891, &chars_fmt(3, '\'', '.')),
            "-1'234'567.891"
        );
        let ungrouped = NumberFormat {
            thousands_separator: false,
            ..chars_fmt(2, '.', ',')
        };
        assert_eq!(format_number(1_234_567.891, &ungrouped), "1234567,89");
        // No fraction digits: the decimal character never appears.
        assert_eq!(format_number(1_234.5, &chars_fmt(0, '.', ',')), "1.234");
    }

    #[test]
    fn format_integer_uses_configured_grouping_char() {
        let fmt = NumberFormat {
            decimals: 0,
            thousands_char: '.',
            ..NumberFormat::default()
        };
        assert_eq!(format_integer(1_234_567, &fmt), "1.234.567");
        assert_eq!(format_integer(-1_234_567, &fmt), "-1.234.567");
    }

    fn metric_fmt(decimals: usize, metric: MetricReduction) -> NumberFormat {
        NumberFormat {
            decimals,
            metric: Some(metric),
            ..NumberFormat::default()
        }
    }

    #[test]
    fn format_integer_metric_reduction() {
        let fmt = metric_fmt(0, MetricReduction::default());
        assert_eq!(format_integer(999, &fmt), "999");
        assert_eq!(format_integer(1_000, &fmt), "1.00K");
        assert_eq!(format_integer(1_500, &fmt), "1.50K");
        assert_eq!(format_integer(1_234_567, &fmt), "1.23M");
        assert_eq!(format_integer(1_500_000_000, &fmt), "1.50G");
        assert_eq!(format_integer(2_000_000_000_000, &fmt), "2.00T");
        assert_eq!(format_integer(3_000_000_000_000_000, &fmt), "3.00P");
        // Past P there is no larger suffix: the P value keeps growing.
        assert_eq!(format_integer(i64::MAX, &fmt), "9,223.37P");
        assert_eq!(format_integer(-1_500, &fmt), "-1.50K");
        let parens = NumberFormat {
            negative_parentheses: true,
            ..fmt
        };
        assert_eq!(format_integer(-1_500, &parens), "(1.50K)");
        assert_eq!(format_integer(i64::MIN, &parens), "(9,223.37P)");
    }

    #[test]
    fn metric_reduction_rounds_whole_units_at_the_step_up_ratio() {
        let half = metric_fmt(
            0,
            MetricReduction {
                decimals: 0,
                ..MetricReduction::default()
            },
        );
        assert_eq!(format_integer(1_499, &half), "1K");
        assert_eq!(format_integer(1_500, &half), "2K");
        let never = metric_fmt(
            0,
            MetricReduction {
                decimals: 0,
                step_up_permille: 1000,
                ..MetricReduction::default()
            },
        );
        assert_eq!(format_integer(1_999, &never), "1K");
    }

    #[test]
    fn metric_threshold_is_the_trigger_not_the_divisor() {
        let fmt = metric_fmt(
            0,
            MetricReduction {
                threshold: 10_000,
                ..MetricReduction::default()
            },
        );
        assert_eq!(format_integer(5_000, &fmt), "5,000");
        assert_eq!(format_integer(15_000, &fmt), "15.00K");
        // A threshold under 1000 cannot reduce a value that has no suffix.
        let low = metric_fmt(
            0,
            MetricReduction {
                threshold: 5,
                ..MetricReduction::default()
            },
        );
        assert_eq!(format_integer(7, &low), "7");
        assert_eq!(format_integer(7_000, &low), "7.00K");
        let zero = metric_fmt(
            0,
            MetricReduction {
                threshold: 0,
                ..MetricReduction::default()
            },
        );
        assert_eq!(format_integer(0, &zero), "0");
    }

    #[test]
    fn metric_reduction_uses_custom_labels_and_decimal_char() {
        let fmt = NumberFormat {
            decimal_char: ',',
            thousands_char: '.',
            ..metric_fmt(
                2,
                MetricReduction {
                    decimals: 1,
                    labels: [
                        "k".into(),
                        " Mn".into(),
                        " Bn".into(),
                        "T".into(),
                        "P".into(),
                    ],
                    ..MetricReduction::default()
                },
            )
        };
        assert_eq!(format_number(1_500.0, &fmt), "1,5k");
        assert_eq!(format_number(2_340_000.0, &fmt), "2,3 Mn");
        assert_eq!(format_number(-7_800_000_000.0, &fmt), "-7,8 Bn");
        // Under the threshold: full number with the configured characters.
        assert_eq!(format_number(999.5, &fmt), "999,50");
    }

    #[test]
    fn format_number_metric_reduction_leaves_non_finite_values_alone() {
        let fmt = metric_fmt(2, MetricReduction::default());
        assert_eq!(format_number(1_234_567.89, &fmt), "1.23M");
        assert_eq!(format_number(f64::NAN, &fmt), "NaN");
        assert_eq!(format_number(f64::INFINITY, &fmt), "inf");
    }

    #[test]
    fn metric_label_truncates_on_a_char_boundary() {
        assert_eq!(MetricLabel::new("Mn").as_str(), "Mn");
        // 8 two-byte chars = 16 bytes; only 7 whole chars fit in 15.
        assert_eq!(MetricLabel::new("éééééééé").as_str(), "ééééééé");
        assert_eq!(MetricLabel::default().as_str(), "");
    }

    #[test]
    fn metric_display_is_filterable_but_sort_uses_the_raw_number() {
        let mut fmt = plain_resolved(ColumnKind::Integer);
        fmt.number = metric_fmt(0, MetricReduction::default());
        let big = CellValue::Integer(1_500);
        assert_eq!(format_cell(&big, &fmt).0, "1.50K");
        assert!(cell_matches_filter(&big, &fmt, "1.50k"));
        assert_eq!(
            crate::data::compare_cells(&CellValue::Integer(2_000), &CellValue::Integer(10_000)),
            std::cmp::Ordering::Less
        );
    }

    #[test]
    fn format_number_negative_zero_path_does_not_panic() {
        let fmt = NumberFormat::default();
        assert_eq!(format_number(-0.0, &fmt), "0.00");
    }

    /// Hostile numeric input must never panic the formatter — `NaN` and the
    /// infinities flow straight from SQL sources (0.0/0.0 aggregates, etc.).
    #[test]
    fn format_number_nan_and_infinity_do_not_panic() {
        for sep in [false, true] {
            for parens in [false, true] {
                let fmt = NumberFormat {
                    decimals: 2,
                    thousands_separator: sep,
                    negative_parentheses: parens,
                    ..NumberFormat::default()
                };
                assert_eq!(format_number(f64::NAN, &fmt), "NaN");
                assert_eq!(format_number(f64::INFINITY, &fmt), "inf");
                let neg_inf = format_number(f64::NEG_INFINITY, &fmt);
                assert!(
                    neg_inf == "-inf" || neg_inf == "(inf)",
                    "negative infinity renders with its sign channel: {neg_inf}"
                );
            }
        }
    }

    #[test]
    fn format_number_thousands_separator_with_decimals() {
        let fmt = NumberFormat {
            decimals: 2,
            thousands_separator: true,
            ..NumberFormat::default()
        };
        assert_eq!(format_number(1_234_567.89, &fmt), "1,234,567.89");
    }

    #[test]
    fn format_string_truncates_on_chars_not_bytes() {
        // Emoji is 4 bytes but 1 char. Truncation at char boundary must not panic.
        let fmt = StringFormat {
            max_length: Some(3),
            truncation: TruncationBehavior::Ellipsis,
            ..StringFormat::default()
        };
        // Six emoji => 6 chars; truncation must keep the budget.
        let out = format_string(
            "\u{1F600}\u{1F600}\u{1F600}\u{1F600}\u{1F600}\u{1F600}",
            &fmt,
        );
        assert_eq!(out, "...");
        assert_eq!(out.chars().count(), 3);

        // Longer budget keeps content + ellipsis.
        let fmt = StringFormat {
            max_length: Some(5),
            truncation: TruncationBehavior::Ellipsis,
            ..StringFormat::default()
        };
        let out = format_string(
            "\u{1F600}\u{1F600}\u{1F600}\u{1F600}\u{1F600}\u{1F600}",
            &fmt,
        );
        assert_eq!(out, "\u{1F600}\u{1F600}...");
    }

    #[test]
    fn format_string_truncation_modes() {
        let cases = [
            (TruncationBehavior::Ellipsis, "ab..."),
            (TruncationBehavior::CutOff, "abcde"),
            // Wrap never shortens: the cell clips, copy/export keep it all.
            (TruncationBehavior::Wrap, "abcdefgh"),
        ];
        for (mode, expected) in cases {
            let fmt = StringFormat {
                max_length: Some(5),
                truncation: mode,
                ..StringFormat::default()
            };
            assert_eq!(format_string("abcdefgh", &fmt), expected);
        }
    }

    #[test]
    fn format_string_case() {
        let fmt = StringFormat {
            case: TextCase::Upper,
            ..StringFormat::default()
        };
        assert_eq!(format_string("hello", &fmt), "HELLO");
        let fmt = StringFormat {
            case: TextCase::Lower,
            ..StringFormat::default()
        };
        assert_eq!(format_string("HELLO", &fmt), "hello");
        let fmt = StringFormat {
            case: TextCase::Title,
            ..StringFormat::default()
        };
        assert_eq!(format_string("hello world", &fmt), "Hello World");
    }

    #[test]
    fn format_relative_date_with_frozen_clock() {
        // `format_date_at` takes the clock as a parameter, so relative dates
        // are deterministic: the same timestamp reads differently only as
        // `now` moves. The timezone offset shifts both sides equally.
        let fmt = DateFormat {
            relative: Some(RelativeDateFormat {
                units: vec![RelativeUnit::Hour, RelativeUnit::Minute],
                max_components: 2,
            }),
            timezone_offset_minutes: 300,
            ..DateFormat::default()
        };
        let ts = 1_700_000_000;
        assert_eq!(
            format_date_at(ts, ts + 90 * 60, &fmt),
            "1 hour and 30 minutes ago"
        );
        assert_eq!(format_date_at(ts, ts - 5 * 60, &fmt), "in 5 minutes");
        assert_eq!(format_date_at(ts, ts, &fmt), "now");
    }

    #[test]
    fn format_relative_date_past_and_future() {
        let relative = RelativeDateFormat {
            units: vec![RelativeUnit::Day, RelativeUnit::Hour, RelativeUnit::Second],
            max_components: 2,
        };
        let now = 1_700_000_000;
        assert_eq!(
            format_relative_date(now - 86_400, now, &relative),
            "1 day ago",
        );
        assert_eq!(
            format_relative_date(now - (86_400 + 3600), now, &relative),
            "1 day and 1 hour ago",
        );
        assert_eq!(format_relative_date(now, now, &relative), "now");
        assert_eq!(
            format_relative_date(now + 86_400, now, &relative),
            "in 1 day",
        );
    }

    #[test]
    fn format_date_supports_all_documented_tokens() {
        let fmt = DateFormat {
            format: "%Y-%m-%d %H:%M:%S %y %B %b %A %a".into(),
            ..DateFormat::default()
        };
        // 2024-01-01 00:00:00 UTC == 1_704_067_200
        let out = format_date_at(1_704_067_200, 1_704_067_200, &fmt);
        assert!(out.contains("2024"), "{out}");
        assert!(out.contains("January"), "{out}");
        assert!(out.contains("Jan"), "{out}");
        assert!(out.contains("Monday"), "{out}");
        assert!(out.contains("Mon"), "{out}");
    }

    #[test]
    fn format_date_2_digit_year_handles_centuries() {
        let fmt = DateFormat {
            format: "%y".into(),
            ..DateFormat::default()
        };
        assert_eq!(format_date_at(1_704_067_200, 0, &fmt), "24");
    }

    #[test]
    fn cell_matches_filter_is_case_insensitive() {
        let fmt = plain_resolved(ColumnKind::Text);
        assert!(cell_matches_filter(
            &CellValue::Text("Hello".into()),
            &fmt,
            "ELL"
        ));
        assert!(cell_matches_filter(
            &CellValue::Text("Hello".into()),
            &fmt,
            ""
        ));
        assert!(!cell_matches_filter(
            &CellValue::Text("Hello".into()),
            &fmt,
            "zzz"
        ));
    }

    #[test]
    fn cell_matches_filter_uses_formatted_value_for_numbers() {
        let fmt = plain_resolved(ColumnKind::Decimal);
        assert!(cell_matches_filter(
            &CellValue::Decimal(1234.5),
            &fmt,
            "1,234"
        ));
        // Default decimal formatting emits a leading minus, not parentheses.
        assert!(cell_matches_filter(
            &CellValue::Decimal(-5.0),
            &fmt,
            "-5.00"
        ));
    }

    #[test]
    fn resolve_resolves_for_columns() {
        let cols = vec![
            Column::new("a", ColumnKind::Text, 80.0),
            Column::new("b", ColumnKind::Decimal, 100.0),
        ];
        let cfg = crate::config::GridConfig::default();
        let resolved = cfg.resolve_all(&cols);
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].kind, ColumnKind::Text);
        assert_eq!(resolved[1].kind, ColumnKind::Decimal);
    }

    #[test]
    fn value_label_is_painted_beside_raw_text() {
        use std::collections::HashMap;
        use std::sync::Arc;

        let mut labels = HashMap::new();
        labels.insert("4821".into(), "Acme Ltd".into());
        let mut fmt = plain_resolved(ColumnKind::Text);
        fmt.value_labels = Some(Arc::new(labels));
        fmt.label_mode = LabelMode::Beside;
        let paint = value_label_paint("4821", &fmt);
        assert_eq!(paint.primary, "4821");
        assert_eq!(paint.suffix.as_deref(), Some("  Acme Ltd"));
        assert!(paint.tooltip.is_none());
    }

    #[test]
    fn value_labels_never_affect_cell_text_or_sort() {
        use std::collections::HashMap;
        use std::sync::Arc;

        let mut labels = HashMap::new();
        labels.insert("4821".into(), "Acme Ltd".into());
        let mut fmt = plain_resolved(ColumnKind::Text);
        fmt.value_labels = Some(Arc::new(labels));
        fmt.label_mode = LabelMode::Replace;
        let cell = CellValue::Text("4821".into());
        assert_eq!(format_cell(&cell, &fmt).0, "4821");
        assert_eq!(
            crate::data::compare_cells(
                &CellValue::Text("4821".into()),
                &CellValue::Text("4822".into())
            ),
            std::cmp::Ordering::Less
        );
        let paint = value_label_paint("4821", &fmt);
        assert_eq!(paint.primary, "Acme Ltd");
        assert_eq!(paint.tooltip.as_deref(), Some("4821"));
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn exact_decimal_formats_from_its_digits() {
        let wide = CellValue::from_decimal_text("-12345678901234567890123.455").expect("decimal");
        assert!(matches!(wide, CellValue::ExactDecimal(_)));
        let (text, negative) = format_cell(&wide, &plain_resolved(ColumnKind::Decimal));
        assert_eq!(text, "-12,345,678,901,234,567,890,123.46");
        assert!(negative);
        let mut accounting = plain_resolved(ColumnKind::Decimal);
        accounting.number.negative_parentheses = true;
        accounting.number.thousands_char = '.';
        accounting.number.decimal_char = ',';
        accounting.number.decimals = 4;
        assert_eq!(
            format_cell(&wide, &accounting).0,
            "(12.345.678.901.234.567.890.123,4550)"
        );
        // Outside a number column the canonical digits show as-is.
        assert_eq!(
            format_cell(&wide, &plain_resolved(ColumnKind::None)).0,
            "-12345678901234567890123.455"
        );
    }

    #[test]
    fn large_f64_formats_from_its_shortest_digits() {
        let fmt = NumberFormat {
            decimals: 0,
            thousands_separator: false,
            ..NumberFormat::default()
        };
        assert_eq!(format_number(1e23, &fmt), "100000000000000000000000");
        assert_eq!(
            format_number(12_345_678_901_234_500_000.0, &fmt),
            "12345678901234500000"
        );
        let two = NumberFormat {
            decimals: 2,
            ..NumberFormat::default()
        };
        assert_eq!(
            format_number(-1e23, &two),
            "-100,000,000,000,000,000,000,000.00"
        );
        // Below 2^53 the usual fixed formatting is unchanged.
        assert_eq!(format_number(1234.5, &two), "1,234.50");
        let cell = CellValue::from_decimal_text("12345678901234500000").expect("decimal");
        let mut fmt = plain_resolved(ColumnKind::Decimal);
        fmt.number = NumberFormat {
            decimals: 0,
            thousands_separator: false,
            ..NumberFormat::default()
        };
        assert_eq!(format_cell(&cell, &fmt).0, "12345678901234500000");
    }

    #[test]
    fn date_pattern_supports_percent_escape_and_is_single_pass() {
        let fmt = DateFormat {
            format: "%%Y=%Y 100%% %q".into(),
            ..DateFormat::default()
        };
        assert_eq!(format_date_at(0, 0, &fmt), "%Y=1970 100% %q");
        let trailing = DateFormat {
            format: "%Y%".into(),
            ..DateFormat::default()
        };
        assert_eq!(format_date_at(0, 0, &trailing), "1970%");
    }

    #[test]
    fn extreme_timestamps_and_offsets_do_not_overflow() {
        let fmt = DateFormat {
            timezone_offset_minutes: i32::MAX,
            ..DateFormat::default()
        };
        for ts in [i64::MIN, i64::MAX, 0] {
            let _ = format_date_at(ts, ts, &fmt);
            let _ = format_date_at(ts, 0, &DateFormat::default());
        }
    }

    #[test]
    fn title_case_keeps_whitespace() {
        let fmt = StringFormat {
            case: TextCase::Title,
            ..StringFormat::default()
        };
        assert_eq!(
            format_string("hello  big\tworld", &fmt),
            "Hello  Big\tWorld"
        );
    }

    #[test]
    fn empty_replacement_find_is_ignored() {
        let mut fmt = plain_resolved(ColumnKind::Text);
        fmt.replacements = vec![ReplacementRule {
            find: String::new(),
            replace: "x".into(),
        }];
        assert_eq!(format_cell(&CellValue::Text("ab".into()), &fmt).0, "ab");
    }

    #[test]
    fn format_cell_into_reuses_and_clears_the_buffer() {
        let fmt = plain_resolved(ColumnKind::Integer);
        let mut buf = String::from("stale text");
        let negative = format_cell_into(&CellValue::Integer(-1_234), &fmt, &mut buf);
        assert!(negative);
        assert_eq!(buf, "-1,234.00");
        format_cell_into(&CellValue::None, &fmt, &mut buf);
        assert_eq!(buf, "");
    }
}
