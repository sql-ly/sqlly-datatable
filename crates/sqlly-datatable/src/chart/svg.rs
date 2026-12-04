//! SVG export: render a [`ChartPaint`] as a standalone SVG document laid
//! out exactly like the canvas (the chart layout module).

use gpui::Hsla;

use crate::grid::paint::default_char_width;

use super::config::ChartKind;
use super::layout::{slices, Area, CartesianLayout, RadialLayout};
use super::paint::ChartPaint;

/// `color` as an `#rrggbb` hex string (alpha is reported separately via the
/// `*-opacity` attributes).
fn hsla_hex(color: Hsla) -> String {
    let rgba: gpui::Rgba = color.into();
    format!(
        "#{:02x}{:02x}{:02x}",
        (rgba.r.clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgba.g.clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgba.b.clamp(0.0, 1.0) * 255.0).round() as u8
    )
}

fn svg_fill(color: Hsla) -> String {
    let rgba: gpui::Rgba = color.into();
    if rgba.a < 0.999 {
        format!(
            "fill=\"{}\" fill-opacity=\"{:.3}\"",
            hsla_hex(color),
            rgba.a
        )
    } else {
        format!("fill=\"{}\"", hsla_hex(color))
    }
}

fn svg_stroke(color: Hsla) -> String {
    let rgba: gpui::Rgba = color.into();
    if rgba.a < 0.999 {
        format!(
            "stroke=\"{}\" stroke-opacity=\"{:.3}\"",
            hsla_hex(color),
            rgba.a
        )
    } else {
        format!("stroke=\"{}\"", hsla_hex(color))
    }
}

/// `text` escaped for XML character data and attribute values. Characters
/// XML 1.0 cannot carry at all (control characters other than tab, newline
/// and carriage return, and the non-characters U+FFFE/U+FFFF) are dropped: one in a category label would
/// otherwise make the whole document unparseable.
fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' | '\n' | '\r' => out.push(c),
            c if c < ' ' || c == '\u{FFFE}' || c == '\u{FFFF}' => {}
            c => out.push(c),
        }
    }
    out
}

/// Render `paint` as a standalone SVG document with the canvas painter's
/// geometry (the chart layout module) — marks, gridlines, tick labels, thinned
/// category labels — plus the legend (rendered as UI above the canvas on
/// screen) as a top band. Colors come straight from the paint struct's
/// theme-resolved `Hsla`s.
///
/// Deliberate approximation: with no text shaper available, legend label
/// widths are estimated from the grid font's advance width; category labels
/// are thinned like the canvas but not truncated (SVG text may overhang its
/// slot slightly).
#[must_use]
pub fn chart_svg(paint: &ChartPaint, width: f32, height: f32) -> String {
    use std::fmt::Write as _;
    let p = paint;
    let fs = p.font_size;
    let tick_fs = p.tick_font_size();
    let char_w = default_char_width(tick_fs);
    let mut svg = String::new();
    let _ = write!(
        svg,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" \
         viewBox=\"0 0 {width} {height}\" font-family=\"sans-serif\">"
    );
    let _ = write!(
        svg,
        "<rect x=\"0\" y=\"0\" width=\"{width}\" height=\"{height}\" {}/>",
        svg_fill(p.background)
    );

    // Legend band: series swatches (category swatches for radial kinds).
    let radial = p.is_radial();
    let legend: Vec<(&str, Hsla)> = if radial {
        p.categories
            .iter()
            .enumerate()
            .map(|(i, category)| (category.as_str(), p.slice_color(i)))
            .collect()
    } else {
        p.series
            .iter()
            .map(|series| (series.name.as_str(), series.color))
            .collect()
    };
    let legend_h = fs * 1.6 + 6.0;
    let mut lx = 8.0f32;
    for (name, color) in &legend {
        let _ = write!(
            svg,
            "<rect x=\"{lx:.1}\" y=\"{:.1}\" width=\"10\" height=\"10\" rx=\"2\" {}/>",
            legend_h / 2.0 - 5.0,
            svg_fill(*color)
        );
        let _ = write!(
            svg,
            "<text x=\"{:.1}\" y=\"{:.1}\" font-size=\"{tick_fs:.1}\" {}>{}</text>",
            lx + 14.0,
            legend_h / 2.0 + tick_fs * 0.35,
            svg_fill(p.text_dim),
            xml_escape(name)
        );
        lx += 14.0 + name.chars().count() as f32 * char_w + 14.0;
    }

    // The plot fills the area below the legend band.
    let area = Area::new(0.0, legend_h, width, height - legend_h);
    if radial {
        svg_radial_marks(p, area, &mut svg);
        svg.push_str("</svg>");
        return svg;
    }
    let Some(layout) = CartesianLayout::new(p, area) else {
        svg.push_str("</svg>");
        return svg;
    };
    let n = p.categories.len();
    let (left, plot_w) = (layout.x0, layout.plot_w);

    // Gridlines + right-aligned tick labels.
    for t in p.axis.ticks() {
        let y = layout.y_of(t);
        let _ = write!(
            svg,
            "<line x1=\"{left:.1}\" y1=\"{y:.1}\" x2=\"{:.1}\" y2=\"{y:.1}\" {} stroke-width=\"1\"/>",
            left + plot_w,
            svg_stroke(p.grid_line)
        );
        let _ = write!(
            svg,
            "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"end\" font-size=\"{tick_fs:.1}\" {}>{}</text>",
            left - 6.0,
            y + tick_fs * 0.35,
            svg_fill(p.text_dim),
            xml_escape(&p.axis.tick_label(t))
        );
    }

    match p.kind {
        ChartKind::Bar | ChartKind::Histogram => {
            for ci in 0..n {
                for (si, series) in p.series.iter().enumerate() {
                    let Some(v) = series.values.get(ci).copied().flatten() else {
                        continue;
                    };
                    let (x, y, w, h) = layout.bar(ci, si, v);
                    let _ = write!(
                        svg,
                        "<rect x=\"{x:.1}\" y=\"{y:.1}\" width=\"{w:.1}\" height=\"{h:.1}\" {}/>",
                        svg_fill(series.color)
                    );
                }
            }
        }
        ChartKind::Line | ChartKind::Area => {
            let baseline = layout.y_of(0.0);
            for series in &p.series {
                let color = series.color;
                let mut run: Vec<(f32, f32)> = Vec::new();
                let flush = |run: &mut Vec<(f32, f32)>, svg: &mut String| {
                    if p.kind == ChartKind::Area && !run.is_empty() {
                        let mut d = format!("M{:.1} {baseline:.1}", run[0].0);
                        for &(x, y) in run.iter() {
                            let _ = write!(d, " L{x:.1} {y:.1}");
                        }
                        let _ = write!(d, " L{:.1} {baseline:.1} Z", run[run.len() - 1].0);
                        let _ = write!(svg, "<path d=\"{d}\" {}/>", svg_fill(color.opacity(0.24)));
                    }
                    if run.len() >= 2 {
                        let mut d = format!("M{:.1} {:.1}", run[0].0, run[0].1);
                        for &(x, y) in &run[1..] {
                            let _ = write!(d, " L{x:.1} {y:.1}");
                        }
                        let _ = write!(
                            svg,
                            "<path d=\"{d}\" fill=\"none\" {} stroke-width=\"2\"/>",
                            svg_stroke(color)
                        );
                    } else if let Some(&(x, y)) = run.first() {
                        let _ = write!(
                            svg,
                            "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"4\" height=\"4\" {}/>",
                            x - 2.0,
                            y - 2.0,
                            svg_fill(color)
                        );
                    }
                    run.clear();
                };
                for ci in 0..n {
                    match series.values.get(ci).copied().flatten() {
                        Some(v) => run.push((layout.x_center(ci), layout.y_of(v))),
                        None => flush(&mut run, &mut svg),
                    }
                }
                flush(&mut run, &mut svg);
            }
        }
        ChartKind::Scatter => {
            for series in &p.series {
                for ci in 0..n {
                    if let Some(value) = series.values.get(ci).copied().flatten() {
                        let _ = write!(
                            svg,
                            "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"6\" height=\"6\" {}/>",
                            layout.x_center(ci) - 3.0,
                            layout.y_of(value) - 3.0,
                            svg_fill(series.color)
                        );
                    }
                }
            }
        }
        // Laid out radially above.
        ChartKind::Pie | ChartKind::Donut => {}
    }

    // Category labels, thinned like the canvas.
    let label_y = layout.label_y() + tick_fs;
    for ci in (0..n).step_by(layout.label_step()) {
        let _ = write!(
            svg,
            "<text x=\"{:.1}\" y=\"{label_y:.1}\" text-anchor=\"middle\" font-size=\"{tick_fs:.1}\" {}>{}</text>",
            layout.x_center(ci),
            svg_fill(p.text_dim),
            xml_escape(&p.categories[ci])
        );
    }

    svg.push_str("</svg>");
    svg
}

/// Pie/donut wedges into `svg`, the same polygons the canvas fills.
fn svg_radial_marks(p: &ChartPaint, area: Area, svg: &mut String) {
    use std::fmt::Write as _;
    let Some(values) = p.series.first().map(|series| &series.values) else {
        return;
    };
    let layout = RadialLayout::new(p.kind, area);
    for slice in slices(values) {
        let mut d = String::new();
        for (i, (x, y)) in layout.outline(slice).into_iter().enumerate() {
            let _ = write!(d, "{}{x:.1} {y:.1}", if i == 0 { "M" } else { " L" });
        }
        d.push_str(" Z");
        let _ = write!(
            svg,
            "<path d=\"{d}\" {}/>",
            svg_fill(p.slice_color(slice.index))
        );
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    #[test]
    fn xml_escape_drops_characters_xml_cannot_hold() {
        assert_eq!(xml_escape("a<b>&\"c\""), "a&lt;b&gt;&amp;&quot;c&quot;");
        assert_eq!(xml_escape("bell\u{7}\u{0}nul\u{1b}"), "bellnul");
        assert_eq!(xml_escape("tab\tnl\ncr\r"), "tab\tnl\ncr\r");
        assert_eq!(xml_escape("x\u{FFFE}\u{FFFF}y"), "xy");
        assert_eq!(xml_escape("ünïcødé ✓"), "ünïcødé ✓");
    }

    #[test]
    fn export_hit_test_and_canvas_share_one_layout() {
        use crate::chart::paint::PaintSeries;
        let theme = crate::grid::theme::GridTheme::default();
        let series = |name: &str, values: Vec<Option<f64>>| PaintSeries {
            name: name.into(),
            color: theme.sort_indicator,
            values,
        };
        let paint = ChartPaint::new(
            ChartKind::Bar,
            vec!["a".into(), "b".into(), "c".into()],
            vec![
                series("x", vec![Some(1.0), Some(5.0), Some(3.0)]),
                series("y", vec![Some(2.0), Some(4.0), None]),
            ],
            Vec::new(),
            Vec::new(),
            &theme,
            14.0,
        );
        let (width, height) = (600.0, 400.0);
        let svg = chart_svg(&paint, width, height);
        let legend_h = paint.font_size * 1.6 + 6.0;
        let layout =
            CartesianLayout::new(&paint, Area::new(0.0, legend_h, width, height - legend_h))
                .expect("room to plot");
        let (x, y, w, h) = layout.bar(1, 1, 4.0);
        assert!(
            svg.contains(&format!(
                "<rect x=\"{x:.1}\" y=\"{y:.1}\" width=\"{w:.1}\" height=\"{h:.1}\""
            )),
            "the export draws the bar where the layout puts it"
        );
        // The canvas lays out (and hit tests) the same plot in its own
        // bounds; the bar's center answers with its category and series.
        let hit = paint.hit_test(
            width,
            height - legend_h,
            x + w / 2.0,
            y + h / 2.0 - legend_h,
        );
        assert_eq!(hit, Some((1, Some(1))));
    }

    #[test]
    fn inconsistent_public_histogram_bins_never_panic() {
        use crate::chart::model::HistogramBins;
        let theme = crate::grid::theme::GridTheme::default();
        for bins in [
            HistogramBins {
                edges: vec![0.0],
                counts: vec![3, 4, 5],
            },
            HistogramBins {
                edges: Vec::new(),
                counts: vec![1],
            },
            HistogramBins {
                edges: vec![0.0, 1.0, 2.0, 3.0],
                counts: Vec::new(),
            },
        ] {
            assert_eq!(bins.bin_for(2.5), 0);
            let paint = ChartPaint::from_histogram("v", &bins, &theme, 14.0);
            let svg = chart_svg(&paint, 300.0, 200.0);
            assert!(svg.ends_with("</svg>"));
            let _ = paint.hit_test(300.0, 200.0, 150.0, 100.0);
        }
    }
}
