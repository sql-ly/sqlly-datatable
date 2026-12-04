//! Chart geometry shared by the canvas painter, the SVG exporter, and
//! click-to-navigate hit testing, so all three agree on where every mark
//! sits.
//!
//! Text widths come from the grid font's advance width (the same estimate
//! everywhere) rather than from shaped text, which only the canvas has: the
//! gutters the painter draws are exactly the ones the hit test assumes.

use std::f32::consts::{FRAC_PI_2, TAU};

use crate::grid::paint::default_char_width;

use super::config::ChartKind;
use super::model::AxisScale;
use super::paint::ChartPaint;

/// Narrowest slot a category label gets; denser categories are labelled
/// every few slots.
const MIN_LABEL_WIDTH: f32 = 56.0;
/// Space right of the plot.
const RIGHT_MARGIN: f32 = 10.0;
/// Space above the plot.
const TOP_MARGIN: f32 = 8.0;
/// Gap between the tick labels and the plot, on top of the widest label.
const TICK_GUTTER: f32 = 14.0;
/// Most polygon segments a full circle is sampled into.
const RADIAL_STEPS: f32 = 96.0;

/// A rectangle to lay a chart out in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Area {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) w: f32,
    pub(crate) h: f32,
}

impl Area {
    pub(crate) fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
}

/// Where the plot, its marks, and its labels sit for an axis chart (every
/// kind but pie and donut).
#[derive(Debug, Clone)]
pub(crate) struct CartesianLayout {
    /// Left edge of the plot.
    pub(crate) x0: f32,
    /// Top edge of the plot.
    pub(crate) y0: f32,
    pub(crate) plot_w: f32,
    pub(crate) plot_h: f32,
    /// Width of one category slot.
    pub(crate) cat_w: f32,
    categories: usize,
    series: usize,
    histogram: bool,
    axis: AxisScale,
}

impl CartesianLayout {
    /// The layout of `paint` in `area`, or `None` when there is nothing to
    /// draw or no room to draw it.
    pub(crate) fn new(paint: &ChartPaint, area: Area) -> Option<Self> {
        let categories = paint.categories.len();
        let series = paint.series.len();
        if categories == 0 || series == 0 {
            return None;
        }
        // The left gutter fits the widest tick label; the bottom band holds
        // one row of category labels.
        let widest_tick = paint
            .axis
            .ticks()
            .iter()
            .map(|t| paint.axis.tick_label(*t).chars().count())
            .max()
            .unwrap_or(1) as f32;
        let left = default_char_width(paint.tick_font_size()) * widest_tick + TICK_GUTTER;
        let bottom = paint.font_size * 1.4 + 8.0;
        let plot_w = area.w - left - RIGHT_MARGIN;
        let plot_h = area.h - TOP_MARGIN - bottom;
        if !(plot_w >= 20.0 && plot_h >= 20.0) {
            return None;
        }
        Some(Self {
            x0: area.x + left,
            y0: area.y + TOP_MARGIN,
            plot_w,
            plot_h,
            cat_w: plot_w / categories as f32,
            categories,
            series,
            histogram: paint.kind == ChartKind::Histogram,
            axis: paint.axis.clone(),
        })
    }

    /// The y coordinate of value `v`.
    pub(crate) fn y_of(&self, v: f64) -> f32 {
        self.y0 + self.plot_h * (1.0 - self.axis.fraction(v) as f32)
    }

    /// The x coordinate of category `ci`'s center.
    pub(crate) fn x_center(&self, ci: usize) -> f32 {
        self.x0 + (ci as f32 + 0.5) * self.cat_w
    }

    /// Width of one category's bar group. Histogram bins are contiguous: the
    /// band is the whole slot (bars touch, minus a 1px hairline) instead of
    /// the grouped 72% band.
    fn band(&self) -> f32 {
        if self.histogram {
            self.cat_w.max(1.0)
        } else {
            (self.cat_w * 0.72).max(1.0)
        }
    }

    fn bar_w(&self) -> f32 {
        (self.band() / self.series as f32).max(1.0)
    }

    /// Left edge of category `ci`'s bar group.
    fn group_x(&self, ci: usize) -> f32 {
        self.x0 + ci as f32 * self.cat_w + (self.cat_w - self.band()) / 2.0
    }

    /// The bar of series `si` at category `ci` with value `v`, as
    /// `(x, y, width, height)`. Bars grow from the zero baseline (the axis
    /// includes zero by construction); a zero value is a 1px sliver — an
    /// honest "zero", visually distinct from a NULL gap's nothing.
    pub(crate) fn bar(&self, ci: usize, si: usize, v: f64) -> (f32, f32, f32, f32) {
        let baseline = self.y_of(0.0);
        let yv = self.y_of(v);
        let (bar_y, bar_h) = if yv <= baseline {
            (yv, baseline - yv)
        } else {
            (baseline, yv - baseline)
        };
        let bar_w = self.bar_w();
        (
            self.group_x(ci) + si as f32 * bar_w,
            bar_y,
            (bar_w - 1.0).max(1.0),
            bar_h.max(1.0),
        )
    }

    /// Label every `label_step()`-th category so labels never overlap.
    pub(crate) fn label_step(&self) -> usize {
        ((MIN_LABEL_WIDTH / self.cat_w).ceil() as usize).max(1)
    }

    /// Width a category label may take before it is truncated.
    pub(crate) fn label_slot_w(&self) -> f32 {
        self.cat_w * self.label_step() as f32 - 6.0
    }

    /// Top of the category label row.
    pub(crate) fn label_y(&self) -> f32 {
        self.y0 + self.plot_h + 5.0
    }

    /// The `(category, series)` under `(x, y)`: any point inside the plot
    /// resolves to the category slot it falls in; on grouped bars the series
    /// whose bar occupies that column is reported when it has a value there
    /// (line, area and scatter marks overlap slots, so they report the whole
    /// category).
    pub(crate) fn hit(&self, paint: &ChartPaint, x: f32, y: f32) -> Option<(usize, Option<usize>)> {
        if x < self.x0 || x > self.x0 + self.plot_w || y < self.y0 || y > self.y0 + self.plot_h {
            return None;
        }
        let category = (((x - self.x0) / self.cat_w).floor() as usize).min(self.categories - 1);
        if paint.kind == ChartKind::Bar && self.series > 1 {
            let into = x - self.group_x(category);
            if (0.0..=self.band()).contains(&into) {
                let series = (into / self.bar_w()).floor() as usize;
                let has_value = paint
                    .series
                    .get(series)
                    .and_then(|s| s.values.get(category))
                    .is_some_and(Option::is_some);
                if has_value {
                    return Some((category, Some(series)));
                }
            }
        }
        Some((category, None))
    }
}

/// One pie/donut slice: category `index`, starting `start` radians
/// clockwise from 12 o'clock and spanning `sweep` radians.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Slice {
    pub(crate) index: usize,
    pub(crate) start: f32,
    pub(crate) sweep: f32,
}

/// The slices of `values`: each positive value's share of the positive
/// total, in order. Gaps, zeros, and negatives get no slice; nothing
/// positive means no slices.
pub(crate) fn slices(values: &[Option<f64>]) -> Vec<Slice> {
    let positive = |value: &Option<f64>| value.filter(|v| v.is_finite() && *v > 0.0);
    let total: f64 = values.iter().filter_map(positive).sum();
    if !(total.is_finite() && total > 0.0) {
        return Vec::new();
    }
    let mut start = 0f32;
    let mut out = Vec::new();
    for (index, value) in values.iter().enumerate() {
        let Some(value) = positive(value) else {
            continue;
        };
        let sweep = (value / total) as f32 * TAU;
        out.push(Slice {
            index,
            start,
            sweep,
        });
        start += sweep;
    }
    out
}

/// Where a pie or donut sits in its area.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RadialLayout {
    pub(crate) center_x: f32,
    pub(crate) center_y: f32,
    pub(crate) outer: f32,
    /// Zero for a pie.
    pub(crate) inner: f32,
}

impl RadialLayout {
    pub(crate) fn new(kind: ChartKind, area: Area) -> Self {
        let outer = (area.w.min(area.h) * 0.4).max(1.0);
        Self {
            center_x: area.x + area.w / 2.0,
            center_y: area.y + area.h / 2.0,
            outer,
            inner: if kind == ChartKind::Donut {
                outer * 0.56
            } else {
                0.0
            },
        }
    }

    /// The polygon outlining `slice`, sampled along its arc (a donut slice
    /// also returns along the inner radius).
    pub(crate) fn outline(&self, slice: Slice) -> Vec<(f32, f32)> {
        let start = slice.start - FRAC_PI_2;
        let sweep = slice.sweep;
        let steps = ((sweep / TAU * RADIAL_STEPS).ceil() as usize).clamp(2, RADIAL_STEPS as usize);
        let at = |radius: f32, angle: f32| {
            (
                self.center_x + radius * angle.cos(),
                self.center_y + radius * angle.sin(),
            )
        };
        let mut points = Vec::with_capacity(steps * 2 + 3);
        if self.inner == 0.0 {
            points.push((self.center_x, self.center_y));
        } else {
            points.push(at(self.inner, start));
        }
        for step in 0..=steps {
            points.push(at(self.outer, start + sweep * step as f32 / steps as f32));
        }
        if self.inner > 0.0 {
            for step in (0..=steps).rev() {
                points.push(at(self.inner, start + sweep * step as f32 / steps as f32));
            }
        }
        points
    }

    /// The category whose slice contains `(x, y)` (the donut hole is a
    /// miss).
    pub(crate) fn hit(&self, values: &[Option<f64>], x: f32, y: f32) -> Option<usize> {
        let dx = x - self.center_x;
        let dy = y - self.center_y;
        let r = dx.hypot(dy);
        if r > self.outer || r < self.inner {
            return None;
        }
        let angle = (dy.atan2(dx) + FRAC_PI_2).rem_euclid(TAU);
        let slices = slices(values);
        slices
            .iter()
            .find(|slice| angle <= slice.start + slice.sweep)
            .or(slices.last())
            .map(|slice| slice.index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slices_skip_gaps_and_cover_the_circle() {
        let slices = slices(&[Some(1.0), None, Some(0.0), Some(3.0), Some(-2.0)]);
        assert_eq!(slices.len(), 2);
        assert_eq!(slices[0].index, 0);
        assert_eq!(slices[1].index, 3);
        assert!((slices[0].sweep - TAU / 4.0).abs() < 1e-5);
        assert!((slices[1].start + slices[1].sweep - TAU).abs() < 1e-4);
    }

    #[test]
    fn nothing_positive_has_no_slices() {
        assert!(slices(&[]).is_empty());
        assert!(slices(&[Some(0.0), None]).is_empty());
        assert!(slices(&[Some(f64::NAN)]).is_empty());
    }

    #[test]
    fn radial_hit_follows_the_sweep() {
        let layout = RadialLayout::new(ChartKind::Donut, Area::new(0.0, 0.0, 200.0, 200.0));
        let values = [Some(1.0), Some(1.0)];
        // Right of center: the first (clockwise from 12) half.
        assert_eq!(layout.hit(&values, 170.0, 100.0), Some(0));
        assert_eq!(layout.hit(&values, 30.0, 100.0), Some(1));
        assert_eq!(layout.hit(&values, 100.0, 100.0), None, "the hole misses");
    }
}
