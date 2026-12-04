//! Canvas painter for the chart tab, plus the click-to-navigate hit test
//! (both laid out by [`super::layout`]).
//!
//! The painter is a port of the chart renderer the host app shipped
//! in-tree: gridlines + right-aligned tick labels, grouped bars, gapped
//! polylines/areas, scatter dots, thinned category labels, and radial
//! pie/donut slices. Colors are derived from the host-supplied
//! [`GridTheme`] — no chart-specific theme fields exist; see
//! [`series_color`].

use gpui::{point, px, size, App, Bounds, Hsla, PaintQuad, Point, TextAlign, Window};

use crate::grid::paint::grid_font;
use crate::grid::theme::GridTheme;

use super::config::ChartKind;
use super::layout::{slices, Area, CartesianLayout, RadialLayout};
use super::model::{AxisScale, HistogramBins};

/// Hue step (golden ratio conjugate) between consecutive series colors —
/// maximally distant hues for any prefix of the series.
const SERIES_HUE_STEP: f32 = 0.618_034;

/// A single paintable series: name, resolved color, per-category values.
#[derive(Clone, Debug)]
pub(crate) struct PaintSeries {
    /// Display name (source column name).
    pub(crate) name: String,
    /// Series color.
    pub(crate) color: Hsla,
    /// One value per category; `None` is a gap.
    pub(crate) values: Vec<Option<f64>>,
}

/// Everything the paint closure needs, resolved once per data/theme change
/// (theme reads happen here; the closure is `'static`) and shared by
/// reference across frames. Also the input to [`super::svg::chart_svg`] —
/// legend-hidden entries are already excluded by the time a `ChartPaint`
/// exists — and to its hit testing. It holds only what is drawn:
/// the source rows behind each mark stay in the chart data.
#[derive(Clone)]
pub struct ChartPaint {
    /// Chart kind being painted.
    pub(crate) kind: ChartKind,
    /// Category labels in display order.
    pub(crate) categories: Vec<String>,
    /// Visible series in display order.
    pub(crate) series: Vec<PaintSeries>,
    /// Per-category slice colors for radial kinds (empty otherwise), keyed
    /// to the ORIGINAL category index so hiding a slice never recolors the
    /// rest.
    pub(crate) slice_colors: Vec<Hsla>,
    /// The data category each painted category came from, when hidden
    /// slices were left out (empty: the same index).
    pub(crate) category_index: Vec<usize>,
    /// Value axis (zero-floored for bar-like kinds).
    pub(crate) axis: AxisScale,
    /// Theme snapshot the derived colors came from (used by the radial
    /// slice-color fallback, and to tell when a cached paint is stale).
    pub(crate) theme: GridTheme,
    /// Plot background.
    pub(crate) background: Hsla,
    /// Tick/label text color.
    pub(crate) text_dim: Hsla,
    /// Gridline color.
    pub(crate) grid_line: Hsla,
    /// Base font size for tick and category labels.
    pub(crate) font_size: f32,
}

/// The value axis over the *visible* series under `kind` — bars, areas, and
/// histograms force a zero floor; the rest scale to the data range.
pub(crate) fn axis_for(series: &[PaintSeries], kind: ChartKind) -> AxisScale {
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    for series in series {
        for v in series.values.iter().flatten() {
            min = min.min(*v);
            max = max.max(*v);
        }
    }
    if !min.is_finite() || !max.is_finite() {
        // Every included point is a gap — chart an honest empty 0..1.
        return AxisScale::compute(0.0, 1.0, false);
    }
    AxisScale::compute(
        min,
        max,
        matches!(
            kind,
            ChartKind::Bar | ChartKind::Area | ChartKind::Histogram
        ),
    )
}

/// The color for series `index`, derived from the host theme's accent
/// (`sort_indicator`) by golden-ratio hue rotation. A grayscale accent
/// (where hue rotation would be invisible) falls back to a lightness ladder
/// so the series stay distinguishable anyway.
pub(crate) fn series_color(theme: &GridTheme, index: usize) -> Hsla {
    let accent = theme.sort_indicator;
    if accent.s >= 0.08 {
        let hue = (accent.h + SERIES_HUE_STEP * index as f32).fract();
        let lightness = (accent.l + (0.6 - accent.l) * 0.35).clamp(0.3, 0.72);
        Hsla {
            h: hue,
            s: accent.s.clamp(0.45, 0.85),
            l: lightness,
            a: accent.a,
        }
    } else {
        const LIGHTNESS: [f32; 4] = [0.72, 0.52, 0.34, 0.62];
        Hsla {
            h: accent.h,
            s: accent.s,
            l: LIGHTNESS[index % LIGHTNESS.len()],
            a: accent.a,
        }
    }
}

/// The slice color for radial category `index` — the series-color ladder at
/// decreasing opacity so a long tail of slices fades gracefully.
pub(crate) fn category_color(theme: &GridTheme, index: usize) -> Hsla {
    series_color(theme, index % 4).opacity((1.0 - (index / 4) as f32 * 0.12).max(0.52))
}

impl ChartPaint {
    pub(crate) fn new(
        kind: ChartKind,
        categories: Vec<String>,
        series: Vec<PaintSeries>,
        slice_colors: Vec<Hsla>,
        category_index: Vec<usize>,
        theme: &GridTheme,
        font_size: f32,
    ) -> Self {
        let axis = axis_for(&series, kind);
        Self {
            kind,
            categories,
            series,
            slice_colors,
            category_index,
            axis,
            theme: theme.clone(),
            background: theme.bg,
            text_dim: theme.muted_text,
            grid_line: theme.grid_line,
            font_size,
        }
    }

    /// Bins become the categories (labeled with their value ranges) and the
    /// counts a single bar series on a zero-floored axis.
    pub(crate) fn from_histogram(
        name: &str,
        bins: &HistogramBins,
        theme: &GridTheme,
        font_size: f32,
    ) -> Self {
        let categories = (0..bins.counts.len()).map(|i| bins.label(i)).collect();
        let series = vec![PaintSeries {
            name: name.to_string(),
            color: series_color(theme, 0),
            values: bins
                .counts
                .iter()
                .map(|count| Some(*count as f64))
                .collect(),
        }];
        Self::new(
            ChartKind::Histogram,
            categories,
            series,
            Vec::new(),
            Vec::new(),
            theme,
            font_size,
        )
    }

    /// Font size of tick and category labels.
    pub(crate) fn tick_font_size(&self) -> f32 {
        self.font_size * 0.85
    }

    /// Whether this is a pie or donut.
    pub(crate) fn is_radial(&self) -> bool {
        matches!(self.kind, ChartKind::Pie | ChartKind::Donut)
    }

    /// The data category behind painted category `category`.
    pub(crate) fn data_category(&self, category: usize) -> usize {
        self.category_index
            .get(category)
            .copied()
            .unwrap_or(category)
    }

    /// The color of radial slice `index`.
    pub(crate) fn slice_color(&self, index: usize) -> Hsla {
        self.slice_colors
            .get(index)
            .copied()
            .unwrap_or_else(|| category_color(&self.theme, index))
    }

    /// The mark a click at plot-relative `(x, y)` inside a `width` ×
    /// `height` plot lands on, as a painted `(category, series)` hit. Uses
    /// the same layout as the painter (see [`super::layout`]).
    pub(crate) fn hit_test(
        &self,
        width: f32,
        height: f32,
        x: f32,
        y: f32,
    ) -> Option<(usize, Option<usize>)> {
        let area = Area::new(0.0, 0.0, width, height);
        if self.is_radial() {
            let values = &self.series.first()?.values;
            return RadialLayout::new(self.kind, area)
                .hit(values, x, y)
                .map(|category| (category, None));
        }
        CartesianLayout::new(self, area)?.hit(self, x, y)
    }

    /// Paint the whole plot into `bounds`: gridlines + tick labels, marks
    /// (grouped bars or per-series polylines with gaps at NULLs), and
    /// thinned category labels. Radial kinds go through `paint_radial` and
    /// paint no axes.
    pub(crate) fn paint(&self, bounds: Bounds<gpui::Pixels>, window: &mut Window, cx: &mut App) {
        let area = Area::new(
            f32::from(bounds.origin.x),
            f32::from(bounds.origin.y),
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
        );
        if self.is_radial() {
            self.paint_radial(area, window);
            return;
        }
        let Some(layout) = CartesianLayout::new(self, area) else {
            return;
        };
        let n = self.categories.len();
        let text_system = window.text_system().clone();
        let font = grid_font();
        let tick_fs = self.tick_font_size();
        let line_height = |fs: f32| px(fs * 1.4);
        let shape = |text: &str, color: Hsla, fs: f32| {
            // Category labels come from data: one paintable line.
            let text: &str = &crate::grid::paint::single_line(text);
            let run = gpui::TextRun {
                len: text.len(),
                color,
                font: font.clone(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            text_system.shape_line(text.to_owned().into(), px(fs), &[run], None)
        };
        let (x0, plot_w) = (layout.x0, layout.plot_w);

        // Gridlines + right-aligned tick labels.
        for t in self.axis.ticks() {
            let y = layout.y_of(t);
            fill_quad(window, x0, y, plot_w, 1.0, self.grid_line);
            let line = shape(&self.axis.tick_label(t), self.text_dim, tick_fs);
            let lw = f32::from(line.width);
            let _ = line.paint(
                Point {
                    x: px((x0 - lw - 6.0).max(area.x)),
                    y: px(y - tick_fs * 0.7),
                },
                line_height(tick_fs),
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }

        match self.kind {
            ChartKind::Bar | ChartKind::Histogram => {
                for ci in 0..n {
                    for (si, series) in self.series.iter().enumerate() {
                        let Some(v) = series.values.get(ci).copied().flatten() else {
                            continue;
                        };
                        let (x, y, w, h) = layout.bar(ci, si, v);
                        fill_quad(window, x, y, w, h, series.color);
                    }
                }
            }
            ChartKind::Line | ChartKind::Area => {
                // One polyline per series, broken at NULL gaps. A run of a single
                // point (isolated between gaps) paints a small marker instead —
                // a stroke needs two points to exist.
                let baseline = layout.y_of(0.0);
                for series in &self.series {
                    let color = series.color;
                    let mut run: Vec<(f32, f32)> = Vec::new();
                    let flush = |run: &mut Vec<(f32, f32)>, window: &mut Window| {
                        if self.kind == ChartKind::Area && !run.is_empty() {
                            let mut area = gpui::PathBuilder::fill();
                            area.move_to(point(px(run[0].0), px(baseline)));
                            for &(x, y) in run.iter() {
                                area.line_to(point(px(x), px(y)));
                            }
                            area.line_to(point(px(run[run.len() - 1].0), px(baseline)));
                            area.close();
                            if let Ok(path) = area.build() {
                                window.paint_path(path, color.opacity(0.24));
                            }
                        }
                        if run.len() >= 2 {
                            let mut b = gpui::PathBuilder::stroke(px(2.0));
                            b.move_to(point(px(run[0].0), px(run[0].1)));
                            for &(x, y) in &run[1..] {
                                b.line_to(point(px(x), px(y)));
                            }
                            if let Ok(path) = b.build() {
                                window.paint_path(path, color);
                            }
                        } else if let Some(&(x, y)) = run.first() {
                            fill_quad(window, x - 2.0, y - 2.0, 4.0, 4.0, color);
                        }
                        run.clear();
                    };
                    for ci in 0..n {
                        match series.values.get(ci).copied().flatten() {
                            Some(v) => run.push((layout.x_center(ci), layout.y_of(v))),
                            None => flush(&mut run, window),
                        }
                    }
                    flush(&mut run, window);
                }
            }
            ChartKind::Scatter => {
                for series in &self.series {
                    for ci in 0..n {
                        if let Some(value) = series.values.get(ci).copied().flatten() {
                            fill_quad(
                                window,
                                layout.x_center(ci) - 3.0,
                                layout.y_of(value) - 3.0,
                                6.0,
                                6.0,
                                series.color,
                            );
                        }
                    }
                }
            }
            // Laid out radially above.
            ChartKind::Pie | ChartKind::Donut => {}
        }

        // Category labels: thinned so they never overlap, each truncated to
        // its slot the same way the grid truncates cell text.
        let label_y = layout.label_y();
        let slot_w = layout.label_slot_w();
        for ci in (0..n).step_by(layout.label_step()) {
            let text = &self.categories[ci];
            let mut line = shape(text, self.text_dim, tick_fs);
            if f32::from(line.width) > slot_w {
                let byte_idx = line.index_for_x(px(slot_w)).unwrap_or(0);
                let truncated = &text[..floor_char_boundary(text, byte_idx)];
                if truncated.is_empty() {
                    continue;
                }
                line = shape(truncated, self.text_dim, tick_fs);
            }
            let lw = f32::from(line.width);
            let x = (layout.x_center(ci) - lw / 2.0)
                .max(x0)
                .min(x0 + plot_w - lw);
            let _ = line.paint(
                Point {
                    x: px(x),
                    y: px(label_y),
                },
                line_height(tick_fs),
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
    }

    /// Paint a pie/donut: slices are swept clockwise from 12 o'clock, each
    /// a filled polygon sampled along its arc.
    fn paint_radial(&self, area: Area, window: &mut Window) {
        let Some(values) = self.series.first().map(|series| &series.values) else {
            return;
        };
        let layout = RadialLayout::new(self.kind, area);
        for slice in slices(values) {
            let points: Vec<Point<gpui::Pixels>> = layout
                .outline(slice)
                .into_iter()
                .map(|(x, y)| point(px(x), px(y)))
                .collect();
            let mut path = gpui::PathBuilder::fill();
            path.add_polygon(&points, true);
            if let Ok(path) = path.build() {
                window.paint_path(path, self.slice_color(slice.index));
            }
        }
    }
}

/// Fill an axis-aligned rectangle. Same shape as the grid painter's quad
/// helper: background only, no border.
fn fill_quad(window: &mut Window, x: f32, y: f32, w: f32, h: f32, color: Hsla) {
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    window.paint_quad(PaintQuad {
        bounds: Bounds {
            origin: point(px(x), px(y)),
            size: size(px(w), px(h)),
        },
        background: color.into(),
        border_color: gpui::transparent_black(),
        border_widths: Default::default(),
        corner_radii: Default::default(),
        border_style: Default::default(),
    });
}

/// Largest index `<= idx` on a UTF-8 char boundary — guards label truncation
/// against multi-byte input (mirrors the grid painter's helper).
fn floor_char_boundary(text: &str, idx: usize) -> usize {
    let mut idx = idx.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}
