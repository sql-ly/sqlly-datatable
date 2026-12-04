//! Grid painting, in two phases.
//!
//! **Prepaint** (`build_grid_frame`) runs with mutable access to the
//! [`crate::GridState`]: it walks only the visible rows and the visible
//! columns, looks each cell up in the paint cache (formatting and shaping
//! only cells that are new or changed), and records the frame as a flat list
//! of draw operations. Nothing is copied from the data set: rows are read in
//! place.
//!
//! **Paint** replays those operations into the window.

use crate::config::{ResolvedColumnFormat, TextAlignment};
use crate::data::CellValue;
use crate::fxhash::{FxHashSet, FxHasher};
use crate::grid::menu::{self};
use crate::grid::selection::{HitResult, Selection, SortDirection};
use crate::grid::shape_cache::{fingerprint_value, CellPaint, PaintCache};
use crate::grid::state::{
    row_action_edit_x, row_action_view_x, state_inner, GridDisplayRow, GridState,
    ROW_ACTION_ICON_SIZE, SCROLLBAR_SIZE,
};
use crate::grid::theme::GridTheme;

use gpui::{
    point, px, size, App, Bounds, ContentMask, CursorStyle, Hsla, PaintQuad, Pixels, Point,
    ShapedLine, SharedString, TextAlign, TextRun, Window, WindowTextSystem,
};
use std::cell::Cell;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

const fn hsla_const(h: f32, s: f32, l: f32, a: f32) -> Hsla {
    Hsla { h, s, l, a }
}

/// The face used for all canvas-painted text (cells, headers, pivot, status
/// bar): the host's [`crate::set_grid_font_family`] choice, else the platform
/// monospace. The generic `"monospace"` request resolves to a single-face
/// family on macOS, which silently drops the bold and italic variants the
/// painters ask for — so name a real family per platform and carry the others
/// as fallbacks.
pub(crate) fn grid_font() -> gpui::Font {
    #[cfg(target_os = "macos")]
    let platform = "Menlo";
    #[cfg(target_os = "windows")]
    let platform = "Consolas";
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let platform = "DejaVu Sans Mono";
    let family = crate::font::grid_font_family().unwrap_or_else(|| platform.into());
    // The fallback list is identical every call; build it once per thread
    // (paint runs on one thread) instead of once per paint.
    thread_local! {
        static FALLBACKS: gpui::FontFallbacks = gpui::FontFallbacks::from_fonts(vec![
            "Menlo".into(),
            "Consolas".into(),
            "DejaVu Sans Mono".into(),
            "monospace".into(),
        ]);
    }
    gpui::Font {
        family,
        features: gpui::FontFeatures::default(),
        weight: gpui::FontWeight::NORMAL,
        style: gpui::FontStyle::Normal,
        fallbacks: Some(FALLBACKS.with(Clone::clone)),
    }
}

/// Advance width of one glyph of [`grid_font`] at the given size, from the
/// family's em-square metrics (Menlo and DejaVu Sans Mono ≈ 0.602 em,
/// Consolas ≈ 0.55 em). Seed value for the `char_width` approximations;
/// hosts that change the font size or family can override the stored field.
pub(crate) fn default_char_width(font_size: f32) -> f32 {
    #[cfg(target_os = "windows")]
    let ratio = 0.55;
    #[cfg(not(target_os = "windows"))]
    let ratio = 0.6022;
    font_size * ratio
}

pub(crate) struct StatusBarData {
    pub(crate) text: String,
    pub(crate) theme: GridTheme,
    pub(crate) font_size: f32,
}

impl StatusBarData {
    pub(crate) fn from_state(s: &GridState) -> Self {
        Self {
            text: state_inner::format_current_status(s),
            theme: s.theme.clone(),
            font_size: s.font_size,
        }
    }
}

/// Largest index `<= idx` that falls on a UTF-8 char boundary of `text`.
/// Guards the truncation slice: the shaper's byte index should always land
/// on a boundary, but a mid-char index from a foreign glyph cluster would
/// otherwise panic the paint pass on multi-byte input (emoji, CJK).
/// Marker painted in place of each line break in a cell.
pub const LINE_BREAK_MARKER: char = '\u{23CE}';

/// `text` as one paintable line: every line break (`\r\n`, `\n`, `\r`)
/// becomes [`LINE_BREAK_MARKER`], so a multi-line value reads as one line
/// with visible break markers. The text shaper takes a single line only (it
/// asserts in debug builds and mis-shapes in release), so everything the
/// grid paints goes through here. Paint-only: copy, export, and editing read
/// the cell value, which keeps its real line breaks. Borrowed (no
/// allocation) when there is nothing to replace.
#[must_use]
pub fn single_line(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains(['\n', '\r']) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 4);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(LINE_BREAK_MARKER);
            }
            '\n' => out.push(LINE_BREAK_MARKER),
            other => out.push(other),
        }
    }
    std::borrow::Cow::Owned(out)
}

pub(crate) fn floor_char_boundary(text: &str, idx: usize) -> usize {
    let mut idx = idx.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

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
        border_color: Hsla {
            h: 0.0,
            s: 0.0,
            l: 0.0,
            a: 0.0,
        },
        border_widths: Default::default(),
        corner_radii: Default::default(),
        border_style: Default::default(),
    });
}

/// Painted size multiplier for indicator glyphs (sort arrows, hover hints,
/// the active-filter marker), relative to the grid font size.
pub(crate) const ICON_SCALE: f32 = 4.0 / 3.0;

/// Horizontal padding between a cell's edge and its text, in pixels. Shared by
/// the flat grid and the pivot grid so both data surfaces gutter their cells
/// identically (the pivot's tighter 4px floors are a separate min-clamp for
/// narrow numeric columns).
pub(crate) const CELL_TEXT_INSET: f32 = 8.0;

/// Paint a small filled triangle caret pointing right (collapsed) or down
/// (expanded) inside a `size`-square box at `(x, y)`. Vector paint rather
/// than a font glyph, so it renders identically on every platform — the web
/// build's embedded fonts have no ▶ / ▼ coverage.
pub(crate) fn paint_caret(window: &mut Window, x: f32, y: f32, size: f32, down: bool, color: Hsla) {
    if let Some(path) = caret_path(x, y, size, down) {
        window.paint_path(path, color);
    }
}

fn caret_path(x: f32, y: f32, size: f32, down: bool) -> Option<gpui::Path> {
    let mut b = gpui::PathBuilder::fill();
    let inset = size * 0.22;
    if down {
        b.move_to(point(px(x + inset), px(y + size * 0.34)));
        b.line_to(point(px(x + size - inset), px(y + size * 0.34)));
        b.line_to(point(px(x + size * 0.5), px(y + size - inset)));
    } else {
        b.move_to(point(px(x + size * 0.34), px(y + inset)));
        b.line_to(point(px(x + size * 0.34), px(y + size - inset)));
        b.line_to(point(px(x + size - inset), px(y + size * 0.5)));
    }
    b.close();
    b.build().ok()
}

/// Paint a small filter funnel inside a `size`-square box at `(x, y)`.
/// Replaces the old "🔽" emoji marker, which the web build cannot render
/// (no color-emoji font is embedded).
fn funnel_path(x: f32, y: f32, size: f32) -> Option<gpui::Path> {
    let mut b = gpui::PathBuilder::fill();
    let pt = |fx: f32, fy: f32| point(px(x + fx * size), px(y + fy * size));
    b.move_to(pt(0.02, 0.10));
    b.line_to(pt(0.98, 0.10));
    b.line_to(pt(0.62, 0.55));
    b.line_to(pt(0.62, 0.92));
    b.line_to(pt(0.38, 0.92));
    b.line_to(pt(0.38, 0.55));
    b.close();
    b.build().ok()
}

/// Paint an "eye" icon (the per-row View affordance) inside a `size`-square
/// box at `(x, y)`. Two mirrored quadratic arcs form the almond outline and a
/// filled disc is the pupil. Drawn as vector paths rather than a font/emoji
/// glyph so it renders identically on every backend — the web build embeds no
/// emoji font (see [`funnel_path`] / [`paint_caret`]).
fn eye_paths(x: f32, y: f32, size: f32) -> [Option<gpui::Path>; 2] {
    let pt = |fx: f32, fy: f32| point(px(x + fx * size), px(y + fy * size));
    // Almond outline: from the left corner, arc over the top to the right
    // corner, then arc back under the bottom to close.
    let mut outline = gpui::PathBuilder::stroke(px((size * 0.09).max(1.0)));
    outline.move_to(pt(0.06, 0.5));
    outline.curve_to(pt(0.94, 0.5), pt(0.5, 0.12));
    outline.curve_to(pt(0.06, 0.5), pt(0.5, 0.88));
    let outline = outline.build().ok();
    // Pupil: a small filled disc at the center, approximated by a diamond of
    // curves (PathBuilder has no ellipse primitive; a 4-arc blob reads as a
    // dot at this size).
    let r = size * 0.16;
    let cx = x + size * 0.5;
    let cy = y + size * 0.5;
    let p = |fx: f32, fy: f32| point(px(fx), px(fy));
    let mut pupil = gpui::PathBuilder::fill();
    pupil.move_to(p(cx, cy - r));
    pupil.curve_to(p(cx + r, cy), p(cx + r, cy - r));
    pupil.curve_to(p(cx, cy + r), p(cx + r, cy + r));
    pupil.curve_to(p(cx - r, cy), p(cx - r, cy + r));
    pupil.curve_to(p(cx, cy - r), p(cx - r, cy - r));
    [outline, pupil.build().ok()]
}

/// Paint a diagonal "pencil" icon (the per-row Edit affordance) inside a
/// `size`-square box at `(x, y)`: a stroked barrel running from the lower-left
/// to the upper-right with a filled triangular tip. Vector-drawn for the same
/// platform-safety reason as [`eye_paths`].
fn pencil_paths(x: f32, y: f32, size: f32) -> [Option<gpui::Path>; 2] {
    let pt = |fx: f32, fy: f32| point(px(x + fx * size), px(y + fy * size));
    // Barrel: two parallel strokes from the eraser (bottom-left) toward the
    // tip (top-right).
    let mut barrel = gpui::PathBuilder::stroke(px((size * 0.12).max(1.0)));
    barrel.move_to(pt(0.14, 0.86));
    barrel.line_to(pt(0.70, 0.30));
    let barrel = barrel.build().ok();
    // Nib: a small filled triangle at the top-right point of the pencil.
    let mut nib = gpui::PathBuilder::fill();
    nib.move_to(pt(0.66, 0.20));
    nib.line_to(pt(0.86, 0.14));
    nib.line_to(pt(0.80, 0.34));
    nib.close();
    [barrel, nib.build().ok()]
}

// ---------------------------------------------------------------------------
// Recorded frame
// ---------------------------------------------------------------------------

/// One recorded drawing operation. Variant sizes differ (a shaped line is
/// larger than a quad), but a frame holds only a few thousand ops and boxing
/// would cost an allocation per text op, so they stay inline.
#[allow(clippy::large_enum_variant)]
pub(crate) enum PaintOp {
    /// A solid rectangle.
    Quad {
        bounds: Bounds<Pixels>,
        color: Hsla,
    },
    /// A transparent rectangle with a 1px border.
    Outline {
        bounds: Bounds<Pixels>,
        color: Hsla,
    },
    /// A shaped line painted left-aligned at `origin`.
    Text {
        line: ShapedLine,
        origin: Point<Pixels>,
        line_height: Pixels,
    },
    /// A vector path.
    Path {
        path: gpui::Path,
        color: Hsla,
    },
    /// Clip the ops up to the matching [`PaintOp::PopMask`].
    PushMask(Bounds<Pixels>),
    PopMask,
    /// Set the window cursor.
    Cursor(CursorStyle),
}

/// A recorded grid frame: built in prepaint, replayed in paint.
#[derive(Default)]
pub(crate) struct GridFrame {
    ops: Vec<PaintOp>,
}

impl GridFrame {
    /// Replay the frame into `window`.
    pub(crate) fn paint(&self, window: &mut Window, cx: &mut App) {
        replay(&self.ops, window, cx);
    }
}

/// Replay `ops`, recursing into each masked group. Returns how many ops were
/// consumed (a group ends at its `PopMask`).
fn replay(ops: &[PaintOp], window: &mut Window, cx: &mut App) -> usize {
    let mut i = 0;
    while i < ops.len() {
        match &ops[i] {
            PaintOp::Quad { bounds, color } => window.paint_quad(PaintQuad {
                bounds: *bounds,
                background: (*color).into(),
                border_color: hsla_const(0.0, 0.0, 0.0, 0.0),
                border_widths: Default::default(),
                corner_radii: Default::default(),
                border_style: Default::default(),
            }),
            PaintOp::Outline { bounds, color } => window.paint_quad(PaintQuad {
                bounds: *bounds,
                background: hsla_const(0.0, 0.0, 0.0, 0.0).into(),
                border_color: *color,
                border_widths: gpui::Edges::all(px(1.0)),
                corner_radii: Default::default(),
                border_style: Default::default(),
            }),
            PaintOp::Text {
                line,
                origin,
                line_height,
            } => {
                let _ = line.paint(*origin, *line_height, TextAlign::Left, None, window, cx);
            }
            PaintOp::Path { path, color } => window.paint_path(path.clone(), *color),
            PaintOp::PushMask(bounds) => {
                let rest = &ops[i + 1..];
                let mut consumed = 0;
                window.with_content_mask(Some(ContentMask { bounds: *bounds }), |window| {
                    consumed = replay(rest, window, cx);
                });
                i += consumed;
            }
            PaintOp::PopMask => return i + 1,
            PaintOp::Cursor(style) => window.set_window_cursor_style(*style),
        }
        i += 1;
    }
    i
}

/// Records [`PaintOp`]s, skipping no-op geometry the way `fill_quad` does.
#[derive(Default)]
struct Recorder {
    ops: Vec<PaintOp>,
}

impl Recorder {
    fn quad(&mut self, x: f32, y: f32, w: f32, h: f32, color: Hsla) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        self.ops.push(PaintOp::Quad {
            bounds: rect(x, y, w, h),
            color,
        });
    }

    fn text(&mut self, line: ShapedLine, x: f32, y: f32, line_height: Pixels) {
        self.ops.push(PaintOp::Text {
            line,
            origin: point(px(x), px(y)),
            line_height,
        });
    }

    fn path(&mut self, path: Option<gpui::Path>, color: Hsla) {
        if let Some(path) = path {
            self.ops.push(PaintOp::Path { path, color });
        }
    }

    /// Record `f`'s ops clipped to `bounds` (an empty region clips all).
    fn masked(&mut self, x: f32, y: f32, w: f32, h: f32, f: impl FnOnce(&mut Self)) {
        self.ops
            .push(PaintOp::PushMask(rect(x, y, w.max(0.0), h.max(0.0))));
        f(self);
        self.ops.push(PaintOp::PopMask);
    }
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
    Bounds {
        origin: point(px(x), px(y)),
        size: size(px(w), px(h)),
    }
}

// ---------------------------------------------------------------------------
// Text shaping
// ---------------------------------------------------------------------------

const ELLIPSIS: &str = "\u{2026}";

/// Shapes grid text in the three faces the grid uses, fitting lines to a
/// box with a trailing ellipsis when they overflow.
struct Shaper {
    text_system: std::rc::Rc<WindowTextSystem>,
    font_size: Pixels,
    char_width: f32,
    regular: gpui::Font,
    italic: gpui::Font,
    bold: gpui::Font,
    /// Width of "…" per face (regular, italic, bold), measured on first use.
    ellipsis_w: [Cell<Option<f32>>; 3],
}

impl Shaper {
    fn new(window: &Window, font_size: f32, char_width: f32) -> Self {
        let regular = grid_font();
        let mut italic = regular.clone();
        italic.style = gpui::FontStyle::Italic;
        let mut bold = regular.clone();
        bold.weight = gpui::FontWeight::BOLD;
        Self {
            text_system: window.text_system().clone(),
            font_size: px(font_size),
            char_width,
            regular,
            italic,
            bold,
            ellipsis_w: Default::default(),
        }
    }

    fn face(&self, italic: bool, bold: bool) -> (usize, &gpui::Font) {
        if italic {
            (1, &self.italic)
        } else if bold {
            (2, &self.bold)
        } else {
            (0, &self.regular)
        }
    }

    fn run(face: &gpui::Font, len: usize, color: Hsla) -> TextRun {
        TextRun {
            len,
            color,
            font: face.clone(),
            background_color: None,
            underline: None,
            strikethrough: None,
        }
    }

    /// Shape `text` at `font_size` in one run.
    fn shape_plain(&self, text: &str, font_size: Pixels, color: Hsla, bold: bool) -> ShapedLine {
        let (_, face) = self.face(false, bold);
        self.text_system.shape_line(
            SharedString::from(text.to_owned()),
            font_size,
            &[Self::run(face, text.len(), color)],
            None,
        )
    }

    /// Shape a line and fit it to `max_w` (truncating on a char boundary and
    /// ending in an ellipsis when it overflows, so a cut-off value or header
    /// always reads as cut off). `None` when the box is too narrow to paint
    /// anything. Callers read `width` for the *true* laid-out width
    /// (double-width CJK/emoji included) and position by it.
    fn fit(
        &self,
        text: &str,
        color: Hsla,
        max_w: Option<f32>,
        italic: bool,
        bold: bool,
        spans: Option<&[crate::text_style::TextSpan]>,
    ) -> Option<ShapedLine> {
        if matches!(max_w, Some(mw) if mw <= 0.0) {
            return None;
        }
        // Bound the shaping cost by the box, not the value: a cell holding a
        // 50 KB document is cut to the prefix that could possibly fit (plus
        // slack for the ellipsis fit below) before it is scanned or shaped.
        // Cut on a char boundary, so span offsets inside the prefix are
        // unchanged; `color_runs` clips spans past the end.
        let text: &str = match max_w {
            Some(mw) => crate::text_style::visible_prefix(text, mw, self.char_width),
            None => text,
        };
        // Callers that style spans pass already single-line text (so span
        // offsets match); this is a no-op for them.
        let text = single_line(text);
        let text: &str = &text;
        let (face_index, face) = self.face(italic, bold);
        let runs = |t: &str, len: usize| -> Vec<TextRun> {
            match spans {
                Some(spans) if !spans.is_empty() => {
                    let mut runs: Vec<TextRun> =
                        crate::text_style::color_runs(t, len, spans, color)
                            .into_iter()
                            .map(|(n, c)| Self::run(face, n, c))
                            .collect();
                    let covered: usize = runs.iter().map(|r| r.len).sum();
                    if covered < t.len() {
                        runs.push(Self::run(face, t.len() - covered, color));
                    }
                    runs
                }
                _ => vec![Self::run(face, t.len(), color)],
            }
        };
        let shaped = self.text_system.shape_line(
            SharedString::from(text.to_owned()),
            self.font_size,
            &runs(text, text.len()),
            None,
        );
        let Some(mw) = max_w else {
            return Some(shaped);
        };
        if f32::from(shaped.width) <= mw {
            return Some(shaped);
        }
        let ellipsis_w = self.ellipsis_w[face_index].get().unwrap_or_else(|| {
            let w = f32::from(
                self.text_system
                    .shape_line(
                        ELLIPSIS.into(),
                        self.font_size,
                        &[Self::run(face, ELLIPSIS.len(), color)],
                        None,
                    )
                    .width,
            );
            self.ellipsis_w[face_index].set(Some(w));
            w
        });
        if mw <= ellipsis_w {
            // No room for the mark: cut as before.
            let byte_idx = shaped.index_for_x(px(mw)).unwrap_or(0);
            let truncated = &text[..floor_char_boundary(text, byte_idx)];
            return Some(self.text_system.shape_line(
                SharedString::from(truncated.to_owned()),
                self.font_size,
                &runs(truncated, truncated.len()),
                None,
            ));
        }
        let byte_idx = shaped.index_for_x(px(mw - ellipsis_w)).unwrap_or(0);
        let kept = text[..floor_char_boundary(text, byte_idx)].trim_end();
        let fitted = format!("{kept}{ELLIPSIS}");
        let fitted_runs = runs(&fitted, kept.len());
        Some(self.text_system.shape_line(
            SharedString::from(fitted),
            self.font_size,
            &fitted_runs,
            None,
        ))
    }
}

// ---------------------------------------------------------------------------
// Selection lookups
// ---------------------------------------------------------------------------

/// [`Selection`] predicates without per-cell linear scans: multi-row,
/// multi-column, and multi-cell selections are indexed once per frame.
enum SelectionIndex<'a> {
    Plain(&'a Selection),
    Rows(Vec<usize>),
    Columns(Vec<usize>),
    Cells(FxHashSet<(usize, usize)>),
}

impl<'a> SelectionIndex<'a> {
    fn new(selection: &'a Selection) -> Self {
        let sorted = |v: &[usize]| {
            let mut v = v.to_vec();
            v.sort_unstable();
            v.dedup();
            v
        };
        match selection {
            Selection::Rows(rows) => Self::Rows(sorted(rows)),
            Selection::Columns(cols) => Self::Columns(sorted(cols)),
            Selection::Cells(cells) => Self::Cells(cells.iter().copied().collect()),
            other => Self::Plain(other),
        }
    }

    fn row(&self, row: usize) -> bool {
        match self {
            Self::Plain(sel) => crate::grid::selection::is_row_selected(sel, row),
            Self::Rows(rows) => rows.binary_search(&row).is_ok(),
            Self::Columns(_) | Self::Cells(_) => false,
        }
    }

    fn column(&self, col: usize) -> bool {
        match self {
            Self::Plain(sel) => crate::grid::selection::is_column_selected(sel, col),
            Self::Columns(cols) => cols.binary_search(&col).is_ok(),
            Self::Rows(_) | Self::Cells(_) => false,
        }
    }

    fn cell(&self, row: usize, col: usize) -> bool {
        match self {
            Self::Plain(sel) => crate::grid::selection::is_cell_selected(sel, row, col),
            Self::Rows(rows) => rows.binary_search(&row).is_ok(),
            Self::Columns(cols) => cols.binary_search(&col).is_ok(),
            Self::Cells(cells) => cells.contains(&(row, col)),
        }
    }
}

// ---------------------------------------------------------------------------
// Frame building
// ---------------------------------------------------------------------------

/// One display column that intersects the viewport this frame.
#[derive(Clone, Copy)]
struct VisibleColumn {
    /// Source column index.
    src: usize,
    /// Absolute left edge.
    x: f32,
    width: f32,
}

/// Fingerprint of every input shared by all cached cell paint (see
/// [`PaintCache`]): when any of these change, every cached cell is rebuilt.
fn paint_stamp(s: &GridState) -> u64 {
    let mut h = FxHasher::default();
    s.paint_generation.hash(&mut h);
    crate::localization::generation().hash(&mut h);
    hash_theme(&s.theme, &mut h);
    s.font_size.to_bits().hash(&mut h);
    s.char_width.to_bits().hash(&mut h);
    crate::font::grid_font_family()
        .as_ref()
        .map(|f| f.as_ref().to_owned())
        .hash(&mut h);
    // Identity of the shared inputs: replaced wholesale (new `Arc`) whenever
    // they are rebuilt; `paint_generation` covers in-place updates.
    (Arc::as_ptr(&s.resolved_formats) as usize).hash(&mut h);
    (Arc::as_ptr(&s.resolved_conditionals) as usize).hash(&mut h);
    (Arc::as_ptr(&s.text_styling) as usize).hash(&mut h);
    h.finish()
}

fn hash_theme(theme: &GridTheme, h: &mut FxHasher) {
    for color in theme.colors() {
        color.h.to_bits().hash(h);
        color.s.to_bits().hash(h);
        color.l.to_bits().hash(h);
        color.a.to_bits().hash(h);
    }
}

/// Build the frame for `bounds`. Reads the grid in place and updates its
/// [`PaintCache`]; `focused` draws the focus ring.
#[allow(clippy::too_many_lines)]
pub(crate) fn build_grid_frame(
    s: &mut GridState,
    window: &mut Window,
    bounds: Bounds<Pixels>,
    focused: bool,
) -> GridFrame {
    let mut cache = std::mem::take(&mut s.paint_cache);
    cache.begin_frame(paint_stamp(s));
    let mut rec = Recorder::default();
    let overscroll = s.scroll_overscroll_shift();
    if overscroll == (0.0, 0.0) {
        record_grid(s, &mut cache, &mut rec, window, bounds, focused);
    } else {
        // While rubber-banding, the content paints translated past the
        // grid's edges; clip to the true bounds so it never bleeds over
        // neighboring UI (tab bar, status bar, host chrome).
        let b = bounds;
        rec.masked(
            f32::from(b.origin.x),
            f32::from(b.origin.y),
            f32::from(b.size.width),
            f32::from(b.size.height),
            |rec| record_grid(s, &mut cache, rec, window, bounds, focused),
        );
    }
    s.paint_cache = cache;
    GridFrame { ops: rec.ops }
}

#[allow(clippy::too_many_lines)]
fn record_grid(
    s: &GridState,
    cache: &mut PaintCache,
    rec: &mut Recorder,
    window: &mut Window,
    bounds: Bounds<Pixels>,
    focused: bool,
) {
    if matches!(s.hover_hit, Some(HitResult::ColumnBorder(_))) {
        rec.ops.push(PaintOp::Cursor(CursorStyle::ResizeLeftRight));
    }
    // True origin (scrollbars and the focus ring pin here) vs the content
    // origin, which carries the rubber-band overscroll translation so the
    // whole surface — headers included — pulls with the gesture.
    let overscroll = s.scroll_overscroll_shift();
    let ox0 = f32::from(bounds.origin.x);
    let oy0 = f32::from(bounds.origin.y);
    let ox = ox0 + overscroll.0;
    let oy = oy0 + overscroll.1;
    let sw = f32::from(bounds.size.width);
    let sh = f32::from(bounds.size.height);
    let scroll = s.scroll_handle.offset();
    let (sx, sy) = (f32::from(scroll.x), f32::from(scroll.y));
    let row_h = s.row_height;
    let hdr_h = s.header_height;
    let rhw = s.row_header_width;
    let fs = s.font_size;
    let cw = s.char_width;
    let theme = &s.theme;
    let line_height = px(fs * 1.2);
    let shaper = Shaper::new(window, fs, cw);
    let selection = SelectionIndex::new(&s.selection);
    let display_row_count = s.display_row_count();

    // Column geometry, once per frame: every display column's position, then
    // the subset that intersects the viewport. Rows below visit only those.
    let frozen_n = s.frozen_columns.min(s.display_columns.len());
    let frozen_w = s.frozen_width();
    let freeze_edge = ox + rhw + frozen_w;
    let mut content_w = 0.0;
    let mut visible_cols: Vec<VisibleColumn> = Vec::new();
    {
        let mut frozen_acc = 0.0;
        let mut scroll_acc = 0.0;
        for (di, &src) in s.display_columns.iter().enumerate() {
            let w = s.data.columns.get(src).map_or(0.0, |c| c.width);
            content_w += w;
            let (x, frozen) = if di < frozen_n {
                let x = ox + rhw + frozen_acc;
                frozen_acc += w;
                (x, true)
            } else {
                let x = ox + rhw + frozen_w + scroll_acc - sx;
                scroll_acc += w;
                (x, false)
            };
            let visible = if frozen {
                !(x + w < ox + rhw || x > freeze_edge)
            } else {
                !(x + w <= freeze_edge || x > ox + sw)
            };
            if visible {
                visible_cols.push(VisibleColumn { src, x, width: w });
            }
        }
    }

    // Base canvas fill pins to the true bounds: while rubber-banding, the
    // strip revealed past the pulled content shows the plain background.
    rec.quad(ox0, oy0, sw, sh, theme.bg);
    rec.quad(ox, oy, rhw, sh, theme.row_header_bg);

    let data_y = hdr_h;
    let visible_h = sh - data_y;
    let first_row = ((sy / row_h) as usize).min(display_row_count);
    let vis_rows = ((visible_h / row_h) as usize) + 1;
    let last_row = (first_row + vis_rows).min(display_row_count);

    // Scrollbar reservations — mirrors `record_scrollbars`. Cell/header
    // painting is clipped so partially visible rows/columns never bleed
    // past the grid bounds or under the scrollbar strips.
    let content_h = display_row_count as f32 * row_h;
    let rsv_w = if content_h > sh - hdr_h {
        SCROLLBAR_SIZE
    } else {
        0.0
    };
    let rsv_h = {
        let scrollable_w = (content_w - frozen_w).max(0.0);
        if scrollable_w > (sw - rhw - frozen_w).max(0.0) {
            SCROLLBAR_SIZE
        } else {
            0.0
        }
    };

    // Search highlights: matches run in display order, so each row's
    // matches are one contiguous slice found by binary search.
    let matches = &s.search.matches;
    let search_active = s.search_active_cell();
    let row_matches = |dr: usize| -> &[(usize, usize)] {
        let start = matches.partition_point(|&(r, _)| r < dr);
        let end = start + matches[start..].partition_point(|&(r, _)| r == dr);
        &matches[start..end]
    };

    // Row backgrounds and horizontal grid lines stop at the last column's
    // right edge; the area past the columns stays blank. `.max(0.0)` on the
    // upper bound: on the web the first frame can paint with zero-sized
    // bounds, where `sw - rhw` goes negative and an inverted `clamp` panics.
    let cols_w = (content_w - sx).clamp(0.0, (sw - rhw).max(0.0));
    let mut scratch = String::new();
    rec.masked(
        ox + rhw,
        oy + data_y,
        sw - rhw - rsv_w,
        sh - data_y - rsv_h,
        |rec| {
            for dr in first_row..last_row {
                let y = oy + data_y + (dr as f32 * row_h) - sy;
                if y + row_h < oy + data_y || y > oy + sh {
                    continue;
                }
                if let Some(group) = group_at(s, dr) {
                    rec.quad(ox + rhw, y, cols_w, row_h, theme.pivot_group_bg);
                    let marker = if group.collapsed { ">" } else { "v" };
                    let row_count = group.row_count.to_string();
                    let key = if group.row_count == 1 {
                        "datatable.grid.group_header.row_singular"
                    } else {
                        "datatable.grid.group_header.row_plural"
                    };
                    let label = crate::localization::format(
                        key,
                        &[
                            ("marker", marker),
                            ("group_label", &group.label),
                            ("row_count", &row_count),
                        ],
                    );
                    if let Some(line) = shaper.fit(
                        &label,
                        theme.pivot_total_fg,
                        Some(cols_w - 16.0),
                        false,
                        true,
                        None,
                    ) {
                        rec.text(line, ox + rhw + 8.0, y + (row_h - fs) * 0.5, line_height);
                    }
                    rec.quad(ox, y + row_h, rhw + cols_w, 1.0, theme.grid_line);
                    continue;
                }
                let row_sel = selection.row(dr);
                if row_sel {
                    rec.quad(ox + rhw, y, cols_w, row_h, theme.selection_bg);
                } else if dr % 2 == 1 {
                    rec.quad(ox + rhw, y, cols_w, row_h, theme.alt_row_bg);
                }
                // Windowed rows that are not resident paint as an empty
                // placeholder row (background + grid lines only) — the host
                // is already paging them in.
                let Some(row_idx) = s.resident_row_for_display(dr) else {
                    rec.quad(ox, y + row_h, rhw + cols_w, 1.0, theme.grid_line);
                    continue;
                };
                let Some(row) = s.data.rows.get(row_idx) else {
                    rec.quad(ox, y + row_h, rhw + cols_w, 1.0, theme.grid_line);
                    continue;
                };
                if !row_sel {
                    if let Some(Some(bg)) = s.row_backgrounds.get(row_idx) {
                        rec.quad(ox + rhw, y, cols_w, row_h, *bg);
                    }
                }
                let this_row_matches = if matches.is_empty() {
                    &[][..]
                } else {
                    row_matches(dr)
                };
                for col in &visible_cols {
                    let (ci, x, w) = (col.src, col.x, col.width);
                    let (Some(value), Some(fmt)) = (row.get(ci), s.resolved_formats.get(ci)) else {
                        continue;
                    };
                    let cell_sel = selection.cell(dr, ci);
                    if cell_sel {
                        rec.quad(x, y, w, row_h, theme.selection_bg);
                    }
                    let paint = cache.cell((row_idx, ci), fingerprint_value(value), w, || {
                        build_cell_paint(s, &shaper, &mut scratch, row_idx, ci, value, fmt, w)
                    });
                    if paint.is_null && fmt.null.background && !cell_sel {
                        rec.quad(x, y, w, row_h, theme.null_bg);
                    }
                    if let Some(effect) = &paint.effect {
                        // Conditional backgrounds and data bars layer like
                        // the zebra stripe and null fill: the selection
                        // highlight replaces them, so a selected cell stays
                        // unmistakably selected.
                        if !cell_sel {
                            if let Some(bg) = effect.bg {
                                rec.quad(x, y, w, row_h, bg);
                            }
                            if let (Some(frac), Some(bar)) = (effect.bar_fraction, effect.bar_color)
                            {
                                // Slightly inset so the bar reads as a bar
                                // against the row, not a full-cell fill.
                                rec.quad(x + 1.0, y + 2.0, (w - 2.0) * frac, row_h - 4.0, bar);
                            }
                        }
                    }
                    // Grid-wide find highlight (amber, the universal find
                    // convention). Painted after the null fill and
                    // conditional fills so a match stays visible on cells
                    // those opaque fills cover; a plain match yields to the
                    // selection highlight, while the focused match overlays
                    // everything so it can never be lost.
                    if !this_row_matches.is_empty() {
                        if search_active == Some((dr, ci)) {
                            rec.quad(x, y, w, row_h, theme.search_active_highlight());
                        } else if !cell_sel && this_row_matches.iter().any(|&(_, c)| c == ci) {
                            rec.quad(x, y, w, row_h, theme.search_match_highlight());
                        }
                    }
                    // Formula references: a faint column tint, and a colored
                    // outline on each referenced cell (drawn over the
                    // selection).
                    if !s.reference_highlights.is_empty() {
                        if let Some(tint) = s.reference_highlights.columns.get(&ci) {
                            rec.quad(x, y, w, row_h, Hsla { a: 0.10, ..*tint });
                        }
                        if let Some(outline) = s.reference_highlights.cells.get(&(row_idx, ci)) {
                            rec.quad(
                                x,
                                y,
                                w,
                                row_h,
                                Hsla {
                                    a: 0.16,
                                    ..*outline
                                },
                            );
                            rec.quad(x, y, w, 2.0, *outline);
                            rec.quad(x, y + row_h - 2.0, w, 2.0, *outline);
                            rec.quad(x, y, 2.0, row_h, *outline);
                            rec.quad(x + w - 2.0, y, 2.0, row_h, *outline);
                        }
                    }
                    let ty = y + (row_h - fs) * 0.5;
                    if let Some(text) = &paint.text {
                        rec.text(text.clone(), x + paint.text_x, ty, line_height);
                    }
                    if let Some((suffix, suffix_x)) = &paint.suffix {
                        rec.text(suffix.clone(), x + suffix_x, ty, line_height);
                    }
                    rec.quad(x + w, y, 1.0, row_h, theme.grid_line);
                }
                rec.quad(ox, y + row_h, rhw + cols_w, 1.0, theme.grid_line);
            }
        },
    );

    // Row-number gutter.
    rec.masked(ox, oy + data_y, rhw, sh - data_y - rsv_h, |rec| {
        for dr in first_row..last_row {
            let y = oy + data_y + (dr as f32 * row_h) - sy;
            if y + row_h < oy + data_y || y > oy + sh {
                continue;
            }
            if group_at(s, dr).is_some() {
                rec.quad(ox, y, rhw, row_h, theme.pivot_group_bg);
                rec.quad(ox, y + row_h, rhw, 1.0, theme.grid_line);
                continue;
            }
            let row_sel = selection.row(dr);
            let rh_bg = if row_sel {
                theme.selection_bg
            } else if dr % 2 == 1 {
                theme.alt_row_bg
            } else {
                theme.row_header_bg
            };
            rec.quad(ox, y, rhw, row_h, rh_bg);
            // Row numbers right-align against the frozen separator, the way
            // Excel and Numbers rail them. Clamped to a 4px left inset so a
            // 6-digit number (100k+ rows) can't spill out of the gutter.
            let number = row_number_at(s, dr);
            let digits = number.checked_ilog10().map_or(1, |d| d as usize + 1);
            let num_w = digits as f32 * cw;
            let num_x = (ox + rhw - num_w - 6.0).max(ox + 4.0);
            let line = cache
                .row_number(number, || {
                    shaper.shape_plain(&number.to_string(), px(fs), theme.header_fg, false)
                })
                .clone();
            rec.text(line, num_x, y + (row_h - fs) * 0.5, line_height);
            // Per-row action icons on the LEFT of the gutter (the widened
            // width was already reserved on `GridState`). Muted at rest, lit
            // to the accent on hover. Painted as vector paths.
            if let Some(actions) = &s.row_actions {
                let icon_y = y + (row_h - ROW_ACTION_ICON_SIZE) * 0.5;
                let mut rest = theme.header_fg;
                rest.a *= 0.55;
                let view_hovered =
                    matches!(s.hover_hit, Some(HitResult::RowHeaderView(h)) if h == dr);
                let view_color = if view_hovered {
                    theme.sort_indicator
                } else {
                    rest
                };
                for path in eye_paths(ox + row_action_view_x(), icon_y, ROW_ACTION_ICON_SIZE) {
                    rec.path(path, view_color);
                }
                if actions.edit_enabled {
                    let edit_hovered =
                        matches!(s.hover_hit, Some(HitResult::RowHeaderEdit(h)) if h == dr);
                    let edit_color = if edit_hovered {
                        theme.sort_indicator
                    } else {
                        rest
                    };
                    for path in pencil_paths(ox + row_action_edit_x(), icon_y, ROW_ACTION_ICON_SIZE)
                    {
                        rec.path(path, edit_color);
                    }
                }
            }
            rec.quad(ox, y + row_h, rhw, 1.0, theme.grid_line);
        }
    });

    // Column headers.
    rec.quad(ox, oy, sw, hdr_h, theme.header_bg);
    let icon_fs = px(fs * ICON_SCALE);
    let icon_line_height = px(fs * ICON_SCALE * 1.2);
    rec.masked(ox + rhw, oy, sw - rhw - rsv_w, hdr_h, |rec| {
        for col in &visible_cols {
            let (ci, x, w) = (col.src, col.x, col.width);
            let Some(column) = s.data.columns.get(ci) else {
                continue;
            };
            if selection.column(ci) {
                rec.quad(x, oy, w, hdr_h, theme.selection_bg);
            }
            if s.grouped_column() == Some(ci) {
                rec.quad(x, oy + hdr_h - 3.0, w, 3.0, theme.sort_indicator);
            }
            if let Some(tint) = s.reference_highlights.columns.get(&ci) {
                rec.quad(x, oy, w, hdr_h, Hsla { a: 0.16, ..*tint });
                rec.quad(x, oy + hdr_h - 3.0, w, 3.0, *tint);
            }
            // Column headers echo their column's data alignment. The right
            // gutter is always reserved for the hover/sort button (28px),
            // widening to clear the active-filter marker (→ 46px) when this
            // column is filtered. A right-aligned label only shifts right
            // when it genuinely fits; otherwise it falls back to the left
            // edge and ellipsizes there.
            let filter_active = s.filters.get(ci).is_some_and(|f| f.is_active());
            let right_reserve = if filter_active { 46.0 } else { 28.0 };
            let label_max = w - right_reserve;
            let label_y = oy + (hdr_h - fs) * 0.5;
            let right_aligned = s
                .resolved_formats
                .get(ci)
                .is_some_and(|fmt| matches!(fmt.alignment(), TextAlignment::Right));
            if let Some(shaped) = cache.header(ci, &column.name, label_max, || {
                shaper.fit(
                    &column.name,
                    theme.header_fg,
                    Some(label_max),
                    false,
                    true,
                    None,
                )
            }) {
                let tw = f32::from(shaped.width);
                let label_x = if right_aligned && tw <= label_max - 8.0 {
                    x + w - right_reserve - tw
                } else {
                    x + 8.0
                };
                rec.text(shaped.clone(), label_x, label_y, line_height);
            }
            let btn_w = 20.0;
            let btn_x = x + w - btn_w;
            let btn_y = oy + 4.0;
            let btn_h = hdr_h - 8.0;
            let sorted = matches!(s.sort, Some((sc, _)) if sc == ci);
            let hovered = matches!(
                s.hover_hit,
                Some(HitResult::SortButton(h) | HitResult::ColumnHeader(h)) if h == ci
            );
            // The sort affordance stays quiet at rest: the outlined button
            // (with a "-" cycle hint) appears only while the column header is
            // hovered, and a sorted column shows just the accent glyph.
            if hovered && !sorted {
                rec.quad(btn_x, btn_y, btn_w, btn_h, theme.header_bg);
                rec.quad(btn_x, btn_y, btn_w, 1.0, theme.grid_line);
                rec.quad(btn_x, btn_y + btn_h - 1.0, btn_w, 1.0, theme.grid_line);
                rec.quad(btn_x, btn_y, 1.0, btn_h, theme.grid_line);
                rec.quad(btn_x + btn_w - 1.0, btn_y, 1.0, btn_h, theme.grid_line);
            }
            let indicator = match s.sort {
                Some((sc, SortDirection::Ascending)) if sc == ci => {
                    Some(("↑", theme.sort_indicator, true))
                }
                Some((sc, SortDirection::Descending)) if sc == ci => {
                    Some(("↓", theme.sort_indicator, true))
                }
                _ if hovered => Some(("-", theme.header_fg, false)),
                _ => None,
            };
            if let Some((glyph, color, bold)) = indicator {
                let line = shaper.shape_plain(glyph, icon_fs, color, bold);
                rec.ops.push(PaintOp::Text {
                    line,
                    origin: point(
                        px(btn_x + (btn_w - cw * ICON_SCALE) * 0.5),
                        px(oy + (hdr_h - fs * ICON_SCALE) * 0.5),
                    ),
                    line_height: icon_line_height,
                });
            }
            if filter_active {
                rec.path(
                    funnel_path(
                        btn_x - fs * ICON_SCALE - 4.0,
                        oy + (hdr_h - fs * ICON_SCALE) * 0.5,
                        fs * ICON_SCALE,
                    ),
                    theme.sort_indicator,
                );
            }
            rec.quad(x + w, oy, 1.0, hdr_h, theme.grid_line);
        }
    });
    rec.quad(ox, oy, rhw, hdr_h, theme.row_header_bg);

    rec.quad(ox, oy + hdr_h, sw, 1.0, theme.grid_line);
    rec.quad(ox + rhw, oy, 1.0, sh, theme.grid_line);
    if frozen_w > 0.0 {
        rec.quad(ox + rhw + frozen_w, oy, 1.0, sh, theme.grid_line);
    }

    // Empty result set: a quiet centered hint instead of a bare void. The
    // text is host-configurable (and localizable) via `GridConfig::empty_text`.
    if display_row_count == 0 && s.empty_state_hint {
        let empty_text = if s.config.empty_text == "No rows" {
            crate::localization::text("datatable.grid.empty_state.no_rows")
        } else {
            s.config.empty_text.clone()
        };
        if !empty_text.is_empty() {
            let ty = oy + hdr_h + (sh - hdr_h - fs).max(0.0) * 0.35;
            // Centered by the true laid-out width so a localized hint (CJK,
            // RTL) sits centered rather than off by the estimate.
            if let Some(shaped) = shaper.fit(
                &empty_text,
                theme.muted_text,
                Some(sw - rhw - 16.0),
                false,
                false,
                None,
            ) {
                let tw = f32::from(shaped.width);
                let tx = (ox + rhw + ((sw - rhw) - tw) * 0.5).max(ox + rhw + 8.0);
                rec.text(shaped, tx, ty, line_height);
            }
        }
    }

    if let Some((start, current)) = s.drag_screen_rect() {
        // `drag_rect` corners are grid-relative; shift by the grid origin to
        // paint them in window space. Clipped to the grid bounds so a drag
        // past the edge cannot paint outside the grid.
        let (sx0, sy0) = (ox + f32::from(start.x), oy + f32::from(start.y));
        let (sx1, sy1) = (ox + f32::from(current.x), oy + f32::from(current.y));
        let (rx, ry) = (sx0.min(sx1), sy0.min(sy1));
        let (rw, rh) = ((sx1 - sx0).abs(), (sy1 - sy0).abs());
        rec.masked(ox, oy, sw, sh, |rec| {
            rec.ops.push(PaintOp::Outline {
                bounds: rect(rx, ry, rw, rh),
                color: theme.sort_indicator,
            });
        });
    }

    record_scrollbars(s, rec, ox0, oy0, sw, sh, content_w, frozen_w);

    // Focus-visible ring (WCAG 2.4.7): a 1px accent frame around the grid
    // signals keyboard focus. Painted last so it sits above everything.
    if focused {
        let ring = theme.sort_indicator;
        rec.quad(ox0, oy0, sw, 1.0, ring);
        rec.quad(ox0, oy0 + sh - 1.0, sw, 1.0, ring);
        rec.quad(ox0, oy0, 1.0, sh, ring);
        rec.quad(ox0 + sw - 1.0, oy0, 1.0, sh, ring);
    }
}

/// Format, label, style, and shape one cell (a [`PaintCache`] miss).
#[allow(clippy::too_many_arguments)]
fn build_cell_paint(
    s: &GridState,
    shaper: &Shaper,
    scratch: &mut String,
    row_idx: usize,
    ci: usize,
    value: &CellValue,
    fmt: &ResolvedColumnFormat,
    width: f32,
) -> CellPaint {
    let theme = &s.theme;
    // Conditional formatting: the single `is_empty` check keeps the common
    // no-rules case at zero per-cell cost.
    let effect = if s.resolved_conditionals.is_empty() {
        None
    } else {
        s.resolved_conditionals
            .column(ci)
            .and_then(|cc| cc.evaluate(value))
    };
    let is_null = matches!(value, CellValue::None);
    let is_neg = if is_null {
        scratch.clear();
        scratch.push_str(&fmt.null.text);
        false
    } else {
        crate::format::format_cell_into(value, fmt, scratch)
    };
    // Value labels (paint-only FK labels): replace the value, or show the
    // label as a muted suffix beside it.
    let label = (!is_null)
        .then(|| fmt.value_labels.as_ref()?.get(scratch.as_str()))
        .flatten();
    let (primary, suffix_text): (&str, Option<String>) = match (label, fmt.label_mode) {
        (Some(label), crate::config::LabelMode::Replace) => (label.as_str(), None),
        (Some(label), crate::config::LabelMode::Beside) => {
            (scratch.as_str(), Some(format!("  {label}")))
        }
        (None, _) => (scratch.as_str(), None),
    };
    // One paintable line, bounded by the column: a value far longer than the
    // box is cut before it is scanned, so a cell holding a document costs the
    // same as a short one. Spans below are computed on this same text.
    let text = single_line(crate::text_style::visible_prefix(
        primary,
        width,
        shaper.char_width,
    ));
    // A conditional foreground beats every default text color; it stays
    // applied over a selection so rule-driven emphasis survives highlighting.
    let color = if let Some(fg) = effect.as_ref().and_then(|e| e.fg) {
        fg
    } else if is_null {
        theme.null_fg
    } else if is_neg && fmt.number.show_negative_red {
        theme.negative_fg
    } else {
        theme.text_fg
    };
    // Host syntax colors, unless a conditional text color (the user's own
    // rule) already decided the color.
    let spans = if is_null
        || !s.text_styling.is_active()
        || effect.as_ref().is_some_and(|e| e.fg.is_some())
    {
        None
    } else {
        s.data
            .columns
            .get(ci)
            .and_then(|column| s.text_styling.spans_for(row_idx, ci, &column.name, &text))
    };
    // When a null placeholder is italic AND a rule asks for bold, italic wins
    // (one face is shaped; there is no bold-italic face).
    let italic = is_null && fmt.null.italic;
    let bold = effect.as_ref().is_some_and(|e| e.bold);
    let max_w = width - 2.0 * CELL_TEXT_INSET;
    let shaped = shaper.fit(&text, color, Some(max_w), italic, bold, spans.as_deref());
    let mut text_x = 0.0;
    let mut suffix = None;
    if let Some(shaped) = &shaped {
        let text_w = f32::from(shaped.width);
        text_x = match fmt.alignment() {
            TextAlignment::Left => CELL_TEXT_INSET,
            TextAlignment::Center => (width - text_w) * 0.5,
            TextAlignment::Right => width - text_w - CELL_TEXT_INSET,
        };
        if let Some(suffix_text) = suffix_text {
            let suffix_x = text_x + text_w;
            suffix = shaper
                .fit(
                    &suffix_text,
                    theme.muted_text,
                    Some(width - suffix_x - CELL_TEXT_INSET),
                    false,
                    false,
                    None,
                )
                .map(|line| (line, suffix_x));
        }
    }
    CellPaint {
        effect,
        is_null,
        text: shaped,
        text_x,
        suffix,
    }
}

fn group_at(s: &GridState, display_row: usize) -> Option<&crate::grid::state::RowGroup> {
    match s.display_row(display_row) {
        Some(GridDisplayRow::GroupHeader { group }) => s.row_groups.get(group),
        _ => None,
    }
}

/// The 1-based number shown in the gutter for `display_row`: grouped grids
/// number data rows continuously across section headers.
fn row_number_at(s: &GridState, display_row: usize) -> usize {
    match s.display_row(display_row) {
        Some(GridDisplayRow::Data { flat_row, .. }) => flat_row + 1,
        _ => display_row + 1,
    }
}

#[allow(clippy::too_many_arguments)]
fn record_scrollbars(
    s: &GridState,
    rec: &mut Recorder,
    ox: f32,
    oy: f32,
    sw: f32,
    sh: f32,
    content_w: f32,
    frozen_w: f32,
) {
    let theme = &s.theme;
    let scroll = s.scroll_handle.offset();
    let content_h = s.display_row_count() as f32 * s.row_height;
    let vw_full = sw - s.row_header_width;
    let vh_full = sh - s.header_height;
    let has_v = content_h > vh_full;
    let scrollable_w = (content_w - frozen_w).max(0.0);
    let has_h = scrollable_w > (vw_full - frozen_w).max(0.0);
    let reserved_w = if has_v { SCROLLBAR_SIZE } else { 0.0 };
    let reserved_h = if has_h { SCROLLBAR_SIZE } else { 0.0 };
    let vw = (vw_full - reserved_w - frozen_w).max(0.0);
    let vh = vh_full - reserved_h;
    let max_x = (scrollable_w - vw).max(0.0);
    let max_y = (content_h - vh).max(0.0);
    let (sx, sy) = (f32::from(scroll.x), f32::from(scroll.y));
    let track_bg = theme.row_header_bg;

    if has_v {
        let track_x = ox + sw - SCROLLBAR_SIZE;
        let track_y = oy + s.header_height;
        let track_h = sh - s.header_height - reserved_h;
        if track_h > 0.0 {
            rec.quad(track_x, track_y, SCROLLBAR_SIZE, track_h, track_bg);
            // 1px separator so the track reads as a scrollbar gutter.
            rec.quad(track_x, track_y, 1.0, track_h, theme.grid_line);
            let thumb_h = ((track_h * (vh / content_h)).max(20.0)).min(track_h);
            let frac = if max_y > 0.0 { sy / max_y } else { 0.0 };
            let thumb_y = track_y + frac * (track_h - thumb_h);
            rec.quad(
                track_x + 3.0,
                thumb_y,
                SCROLLBAR_SIZE - 6.0,
                thumb_h,
                theme.scrollbar_thumb,
            );
        }
    }
    if has_h {
        let track_x = ox + s.row_header_width;
        let track_y = oy + sh - SCROLLBAR_SIZE;
        let track_w = sw - s.row_header_width - reserved_w;
        if track_w > 0.0 {
            rec.quad(track_x, track_y, track_w, SCROLLBAR_SIZE, track_bg);
            rec.quad(track_x, track_y, track_w, 1.0, theme.grid_line);
            let thumb_w = ((track_w * (vw / scrollable_w.max(1.0))).max(20.0)).min(track_w);
            let frac = if max_x > 0.0 { sx / max_x } else { 0.0 };
            let thumb_x = track_x + frac * (track_w - thumb_w);
            rec.quad(
                thumb_x,
                track_y + 3.0,
                thumb_w,
                SCROLLBAR_SIZE - 6.0,
                theme.scrollbar_thumb,
            );
        }
    }
    if has_v && has_h {
        rec.quad(
            ox + sw - SCROLLBAR_SIZE,
            oy + sh - SCROLLBAR_SIZE,
            SCROLLBAR_SIZE,
            SCROLLBAR_SIZE,
            track_bg,
        );
    }
}

pub(crate) fn paint_status_bar(
    data: &StatusBarData,
    window: &mut Window,
    cx: &mut App,
    bounds: Bounds<Pixels>,
) {
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);
    let sw = f32::from(bounds.size.width);
    let sh = f32::from(bounds.size.height);
    let theme = &data.theme;
    let fs = data.font_size;

    fill_quad(window, ox, oy, sw, sh, theme.header_bg);
    fill_quad(window, ox, oy, sw, 1.0, theme.grid_line);

    let text_system = window.text_system().clone();
    let font_size = px(fs);
    let line_height = px(fs * 1.2);
    let font = grid_font();
    let run = gpui::TextRun {
        len: data.text.len(),
        color: theme.text_fg,
        font,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let shaped = text_system.shape_line(data.text.clone().into(), font_size, &[run], None);
    let _ = shaped.paint(
        Point {
            x: px(ox + 8.0),
            y: px(oy + (sh - fs) * 0.5),
        },
        line_height,
        TextAlign::Left,
        None,
        window,
        cx,
    );
}

// Re-export MenuAction so widget code can mention it without a long path.
#[allow(unused_imports)]
pub(crate) use menu::MenuAction as _MenuAction;

#[cfg(test)]
mod tests {
    use super::floor_char_boundary;

    /// The truncation slice must land on char boundaries for multi-byte
    /// input — a mid-char index would panic the paint pass.
    #[test]
    fn floor_char_boundary_handles_multibyte_input() {
        let s = "a👍字م"; // ASCII, emoji (4 bytes), CJK (3), Arabic (2)
        for idx in 0..=s.len() + 2 {
            let b = floor_char_boundary(s, idx);
            assert!(b <= s.len());
            assert!(
                s.is_char_boundary(b),
                "idx {idx} floored to non-boundary {b}"
            );
            // Never floors past the char containing `idx`.
            assert!(idx.min(s.len()) - b < 4);
        }
        assert_eq!(floor_char_boundary(s, 0), 0);
        assert_eq!(floor_char_boundary(s, s.len()), s.len());
        assert_eq!(floor_char_boundary("", 5), 0);
        // Slicing at the floored index never panics.
        let _ = &s[..floor_char_boundary(s, 3)];
        let _ = &s[..floor_char_boundary(s, 6)];
    }
}
