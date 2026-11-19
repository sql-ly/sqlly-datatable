//! The `ChartCanvas` GPUI widget: renders one [`ChartState`] as a
//! canvas-painted chart and routes clicks into the click-to-navigate
//! hit-testing path.

use crate::grid::paint::grid_font;
use crate::grid::selection::to_grid_relative;

use gpui::{
    canvas, div, point, px, App, Bounds, Context, Entity, FocusHandle, Focusable, Hsla,
    InteractiveElement, IntoElement, MouseButton, ParentElement, Render, SharedString, Styled,
    Window,
};

use super::paint::ChartPaint;
use super::state::ChartState;

/// Default width of the chart controls sidebar.
pub const DEFAULT_CHART_SIDEBAR_WIDTH: f32 = 240.0;

/// Canvas widget rendering one [`ChartState`].
pub struct ChartCanvas {
    /// The shared chart state. The sidebar mutates the same entity.
    pub state: Entity<ChartState>,
}

/// What the canvas paints this frame: a plot, or the honest empty-state
/// message with its (theme-resolved) text color. The plot snapshot is boxed
/// — it is far larger than the message variant.
enum CanvasData {
    /// The resolved plot snapshot (also cached on the state for hit testing).
    Paint(Box<ChartPaint>),
    /// Nothing to chart — render this message centered.
    Empty {
        /// Human-facing explanation.
        message: String,
        /// Muted text color from the host theme.
        text_color: Hsla,
    },
}

impl ChartCanvas {
    /// Wrap an existing chart state entity.
    #[must_use]
    pub fn new(state: Entity<ChartState>) -> Self {
        Self { state }
    }
}

impl Focusable for ChartCanvas {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.state.read(cx).focus_handle.clone()
    }
}

impl Render for ChartCanvas {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Background extraction over a row source: a recompute queued it;
        // run it off the UI thread and repaint the progress label meanwhile.
        if let Some(job) = self.state.update(cx, |s, _cx| s.take_pending_scan()) {
            start_chart_scan(&self.state, job, cx);
        }
        // Over a chart that is still showing; with nothing drawn yet the
        // canvas paints the same text in place of its empty state.
        let status = {
            let s = self.state.read(cx);
            s.scan_status()
                .filter(|_| s.is_chartable())
                .map(|text| crate::pivot::widget::scan_status_pill(text, &s.theme))
        };
        let state_canvas = self.state.clone();
        let state_down = self.state.clone();
        let (bg, focus_handle, navigate_on_click, legend, label_column, truncation, muted_text) = {
            let s = self.state.read(cx);
            (
                s.theme.bg,
                s.focus_handle.clone(),
                s.marks_clickable(),
                // The legend is chrome; the truncation note is not.
                if s.show_legend {
                    s.legend_entries()
                } else {
                    Vec::new()
                },
                s.label_column_name().filter(|_| s.show_legend),
                s.truncation_note(),
                s.theme.muted_text,
            )
        };
        let focus_down = focus_handle.clone();

        // Legend strip above the plot: one clickable row per series (or per
        // category for radial kinds) toggling that entry's visibility, the
        // "by <label column>" tag, and the "Showing …" truncation note. Ports
        // the legend the old in-tree chart pane rendered above its canvas.
        let strip = (!legend.is_empty() || truncation.is_some()).then(|| {
            let mut strip = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .flex_shrink_0()
                .items_center()
                .gap(px(12.0))
                .px(px(12.0))
                .py(px(4.0));
            for (index, (name, color, hidden)) in legend.into_iter().enumerate() {
                let state_toggle = self.state.clone();
                let toggle_name = name.clone();
                let mut label = div()
                    .text_size(px(12.0))
                    .text_color(if hidden {
                        muted_text.opacity(0.6)
                    } else {
                        muted_text
                    })
                    .child(name);
                if hidden {
                    label = label.line_through();
                }
                strip = strip.child(
                    div()
                        .id(SharedString::from(format!("chart-legend-{index}")))
                        .debug_selector(|| "datatable-chart-legend".into())
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .cursor_pointer()
                        .child(
                            div()
                                .w(px(10.0))
                                .h(px(10.0))
                                .rounded(px(2.0))
                                .bg(if hidden { color.opacity(0.25) } else { color }),
                        )
                        .child(label)
                        .on_mouse_down(
                            MouseButton::Left,
                            move |_event: &gpui::MouseDownEvent, _window, cx| {
                                state_toggle.update(cx, |s, cx| {
                                    s.toggle_legend_entry(&toggle_name);
                                    cx.notify();
                                });
                            },
                        ),
                );
            }
            if let Some(label) = label_column {
                strip = strip.child(div().text_size(px(12.0)).text_color(muted_text).child(
                    crate::localization::format(
                        "datatable.chart.legend.by_label",
                        &[("label", &label)],
                    ),
                ));
            }
            if let Some(note) = truncation {
                strip = strip.child(
                    div()
                        .debug_selector(|| "datatable-chart-note".into())
                        .text_size(px(11.0))
                        .text_color(muted_text)
                        .child(note),
                );
            }
            strip
        });

        let mut plot = div()
            .flex_1()
            .min_h(px(0.0))
            .relative()
            .child(
                canvas(
                    move |bounds, _window, cx| -> CanvasData {
                        state_canvas.update(cx, |s, _cx| {
                            if s.bounds != bounds {
                                s.bounds = bounds;
                            }
                        });
                        let s = state_canvas.read(cx);
                        match s.paint_for() {
                            Ok(paint) => {
                                state_canvas.update(cx, |s, _cx| {
                                    s.last_paint = Some(paint.clone());
                                });
                                CanvasData::Paint(Box::new(paint))
                            }
                            // Progress and read failures always show; the
                            // "nothing to chart" hints follow `GridChrome`.
                            Err(_) if !s.empty_state_hint && s.scan_status().is_none() => {
                                CanvasData::Empty {
                                    message: String::new(),
                                    text_color: s.theme.muted_text,
                                }
                            }
                            Err(message) => CanvasData::Empty {
                                message: message.to_string(),
                                text_color: s.theme.muted_text,
                            },
                        }
                    },
                    move |bounds, data, window, cx| match data {
                        CanvasData::Paint(paint) => paint.paint(bounds, window, cx),
                        CanvasData::Empty {
                            message,
                            text_color,
                        } => {
                            if !message.is_empty() {
                                paint_empty_message(&message, text_color, bounds, window, cx);
                            }
                        }
                    },
                )
                .size_full(),
            )
            .on_mouse_down(
                MouseButton::Left,
                move |event: &gpui::MouseDownEvent, window, cx| {
                    window.focus(&focus_down, cx);
                    let rel = to_grid_relative(event.position, state_down.read(cx).bounds.origin);
                    state_down.update(cx, |s, cx| {
                        if s.request_navigate_at(f32::from(rel.x), f32::from(rel.y)) {
                            cx.notify();
                        }
                    });
                },
            );
        if navigate_on_click {
            plot = plot.cursor_pointer();
        }

        div()
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&focus_handle)
            .bg(bg)
            .children(strip)
            .child(plot.children(status))
    }
}

/// Run a queued background extraction. Like the pivot's, the job holds no
/// reference to the state, so a chart torn down mid-read cancels it.
fn start_chart_scan(
    state: &Entity<ChartState>,
    job: super::state::ChartScanJob,
    cx: &mut Context<ChartCanvas>,
) {
    let control = std::sync::Arc::clone(&job.control);
    let task = cx.background_executor().spawn(job.run_when_ready());
    let ticker = state.downgrade();
    cx.spawn(async move |_this, cx| {
        while !control.is_done() {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(
                    crate::pivot::widget::SCAN_PROGRESS_TICK_MS,
                ))
                .await;
            if ticker.update(cx, |_s, cx| cx.notify()).is_err() {
                break;
            }
        }
    })
    .detach();
    let target = state.downgrade();
    cx.spawn(async move |_this, cx| {
        if let Some(output) = task.await {
            let _ = target.update(cx, |s, cx| {
                s.apply_scan(output);
                cx.notify();
            });
        }
    })
    .detach();
}

/// Paint the honest empty-state message centered in `bounds`.
fn paint_empty_message(
    message: &str,
    text_color: Hsla,
    bounds: Bounds<gpui::Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let font = grid_font();
    let run = gpui::TextRun {
        len: message.len(),
        color: text_color,
        font,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let text_system = window.text_system().clone();
    let line = text_system.shape_line(message.to_owned().into(), px(14.0), &[run], None);
    let line_w = f32::from(line.width);
    let center_x = f32::from(bounds.origin.x) + (f32::from(bounds.size.width) - line_w) / 2.0;
    let center_y = f32::from(bounds.origin.y) + f32::from(bounds.size.height) / 2.0 - 7.0;
    let _ = line.paint(
        point(px(center_x), px(center_y)),
        px(20.0),
        gpui::TextAlign::Left,
        None,
        window,
        cx,
    );
}
