//! `ChartState` — runtime state for the chart tab: the extracted
//! [`ChartData`], the user's config, legend visibility, the cached paint
//! snapshot (drawn every frame and hit tested by clicks), and the
//! click-to-navigate request queue.
//!
//! The state holds an `Arc` snapshot of the source rows shared with the flat
//! grid, exactly like [`crate::pivot::PivotState`]. The source is never
//! mutated; a config change that alters the extracted data re-runs the pure
//! extraction in [`super::stream`] — synchronously for small sources, on
//! the background executor for large ones and for row sources.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gpui::{App, Bounds, FocusHandle, Pixels};

use crate::data::{CellValue, Column};
use crate::grid::theme::GridTheme;

use super::config::{ChartConfig, ChartError, ChartKind, SVG_EXPORT_HEIGHT, SVG_EXPORT_WIDTH};
use super::model::{
    classify_rows, ChartData, ChartSeries, ColumnRole, LabelFormat, RoleClassifier,
};
use super::paint::{series_color, ChartPaint, PaintSeries};
use super::stream::{
    extract, extract_rows_with_roles, same_extraction, Extraction, HistogramData, HistogramError,
};
use super::svg::chart_svg;
use crate::source::{
    progress_percent, scan_with_progress, RowSource, RowSourceDrill, RowSourceError,
    RowSourceReady, ScanControl,
};

/// In-memory sources with more rows than this extract on the background
/// executor, like a row source, so a reconfigure never stalls the UI
/// thread; smaller ones extract synchronously, so their result is readable
/// as soon as `set_config`/`set_source` returns.
pub(crate) const BACKGROUND_EXTRACTION_ROWS: usize = 50_000;

/// A background chart extraction over a [`RowSource`] (or large in-memory
/// rows): queued by [`ChartState::recompute`], started by the canvas, and
/// applied by [`ChartState::apply_scan`] if nothing newer replaced it.
pub(crate) struct ChartScanJob {
    generation: u64,
    pub(crate) control: Arc<ScanControl>,
    source: Arc<dyn RowSource>,
    columns: Vec<Column>,
    config: ChartConfig,
    /// The column roles, when an earlier read decided them; otherwise this
    /// job classifies the first rows itself.
    roles: Option<Arc<[ColumnRole]>>,
    /// Keep the rows behind each mark (in-memory rows, whose positions the
    /// grid can select).
    track_rows: bool,
}

/// What a finished background extraction produced.
pub(crate) struct ChartScanOutput {
    generation: u64,
    /// The column roles, when this job decided them.
    roles: Option<Arc<[ColumnRole]>>,
    outcome: Result<Extraction, RowSourceError>,
}

/// A row source that stops a scan once `stop` is raised, so an extraction
/// that needs no more rows ends its read early.
struct StopAware {
    inner: Arc<dyn RowSource>,
    stop: Arc<AtomicBool>,
}

impl RowSource for StopAware {
    fn row_count(&self) -> usize {
        self.inner.row_count()
    }

    fn scan(&self, visit: &mut dyn FnMut(&[CellValue]) -> bool) -> Result<(), RowSourceError> {
        self.inner
            .scan(&mut |row| !self.stop.load(Ordering::Relaxed) && visit(row))
    }

    fn ready(&self) -> Option<RowSourceReady> {
        self.inner.ready()
    }
}

impl ChartScanJob {
    /// [`Self::run`] once the source's rows are ready (see
    /// [`RowSource::ready`]).
    pub(crate) async fn run_when_ready(self) -> Option<ChartScanOutput> {
        if let Some(ready) = self.source.ready() {
            if let Err(error) = ready.await {
                self.control.finish();
                return Some(ChartScanOutput {
                    generation: self.generation,
                    roles: None,
                    outcome: Err(error),
                });
            }
        }
        self.run()
    }

    /// Classify the first rows (first job only), then extract over every
    /// row. `None` when cancelled. Blocking; runs on the background
    /// executor.
    pub(crate) fn run(self) -> Option<ChartScanOutput> {
        struct FinishOnDrop(Arc<ScanControl>);
        impl Drop for FinishOnDrop {
            fn drop(&mut self) {
                self.0.finish();
            }
        }
        let _finish = FinishOnDrop(Arc::clone(&self.control));
        let read_roles = self.roles.is_none();
        let roles = match self.roles {
            Some(roles) => roles,
            None => match classify_source(&*self.source, self.columns.len()) {
                Ok(roles) => roles,
                Err(error) => {
                    return Some(ChartScanOutput {
                        generation: self.generation,
                        roles: None,
                        outcome: Err(error),
                    })
                }
            },
        };
        let stop = Arc::new(AtomicBool::new(false));
        let source = StopAware {
            inner: Arc::clone(&self.source),
            stop: Arc::clone(&stop),
        };
        let control = &*self.control;
        let mut scan =
            |pass: usize, passes: usize, visit: &mut dyn FnMut(usize, &[CellValue]) -> bool| {
                stop.store(false, Ordering::Relaxed);
                let mut index = 0usize;
                scan_with_progress(&source, control, pass, passes, &mut |row| {
                    if !visit(index, row) {
                        stop.store(true, Ordering::Relaxed);
                    }
                    index += 1;
                })
            };
        let outcome = match extract(
            &self.columns,
            &roles,
            source.row_count(),
            &self.config,
            self.track_rows,
            &mut scan,
        ) {
            Ok(Some(extraction)) => Ok(extraction),
            Ok(None) => return None,
            Err(error) => Err(error),
        };
        Some(ChartScanOutput {
            generation: self.generation,
            roles: read_roles.then_some(roles),
            outcome,
        })
    }
}

/// The column roles of `source`, from its first
/// [`super::config::MAX_SOURCE_ROWS`] rows
/// (counted as they stream by; nothing is kept).
fn classify_source(
    source: &dyn RowSource,
    columns: usize,
) -> Result<Arc<[ColumnRole]>, RowSourceError> {
    let mut classifier = RoleClassifier::new(columns);
    source.scan(&mut |row| classifier.add(row))?;
    Ok(classifier.finish().into())
}

/// The background extraction currently queued or running.
struct ChartScan {
    control: Arc<ScanControl>,
    total: usize,
    /// Taken by the canvas when it starts the job.
    job: Option<ChartScanJob>,
}

/// The paint snapshot built for one state of the chart, reused by every
/// frame (and click) until something it depends on changes.
struct PaintCache {
    /// [`ChartState::paint_epoch`] when built.
    epoch: u64,
    kind: ChartKind,
    paint: Arc<ChartPaint>,
}

/// Callback invoked when the user clicks the sidebar's save-configuration
/// button. Receives the live [`ChartConfig`] to persist.
pub type ChartSaveConfigHandler = Rc<dyn Fn(&ChartConfig, &mut App)>;

/// Runtime state for one chart tab. Created by the host
/// [`crate::SqllyDataTable`] when a chart config is supplied; the chart
/// canvas and sidebar both render from this entity.
pub struct ChartState {
    /// User-controlled chart configuration. Mutating it directly does NOT
    /// recompute — use [`Self::set_config`] (or the `set_*` helpers) so the
    /// extracted data stays in sync.
    pub config: ChartConfig,
    /// The config the current (or in-flight) extraction was made for.
    /// [`Self::set_config`] skips extraction for configs that would extract
    /// the same data.
    extracted_config: ChartConfig,
    /// Latest extraction outcome. `Err` carries the honest empty-state
    /// message rendered instead of a plot.
    pub(crate) outcome: Result<ChartData, ChartError>,
    /// Shared snapshot of the grid's source rows (never mutated). Unused
    /// while [`Self::row_source`] is set.
    pub(crate) source_rows: Arc<Vec<Vec<CellValue>>>,
    /// The complete result when the grid holds only a window of it; every
    /// recompute then extracts from it on the background executor.
    row_source: Option<Arc<dyn RowSource>>,
    /// What each source column can contribute (numeric, label, other),
    /// decided once per source from its first
    /// [`super::config::MAX_SOURCE_ROWS`] rows.
    /// `None` until a row source's first read decides it.
    roles: Option<Arc<[ColumnRole]>>,
    /// The background extraction queued or running.
    scan: Option<ChartScan>,
    /// Bumped per queued or cancelled scan; a finished scan applies only if
    /// it matches.
    scan_generation: u64,
    /// The last background extraction could not read the rows.
    scan_failed: bool,
    /// The histogram for the current source and config (histogram kind
    /// only), computed with the rest of the extraction rather than per paint.
    histogram: Option<Result<HistogramData, HistogramError>>,
    /// Source column labelling the categories in the current extraction.
    label_index: Option<usize>,
    /// Bumped whenever what the chart paints changes (data, legend
    /// visibility); keys [`Self::paint_cache`].
    paint_epoch: u64,
    /// The paint snapshot for the current epoch, kind, theme, and font size.
    paint_cache: RefCell<Option<PaintCache>>,
    /// The host handles drill-through over the row source; set by the host
    /// grid.
    pub(crate) source_drill_enabled: bool,
    /// The user cannot be taken to the Grid tab (tab switching is off, or
    /// the Rows view is not offered), so a clicked mark goes to the host's
    /// drill handler as a [`RowSourceDrill`], or does nothing without one.
    /// Set by the host widget.
    pub(crate) drill_to_host: bool,
    /// Draw the legend strip's swatches and "by `<label>`" tag. Mirrors
    /// [`crate::GridChrome::chart_legend`]; the "Showing …" note is drawn
    /// regardless.
    pub(crate) show_legend: bool,
    /// Draw the "nothing to chart" message in place of an empty plot.
    /// Mirrors [`crate::GridChrome::empty_state`]; progress and read
    /// failures are drawn regardless.
    pub(crate) empty_state_hint: bool,
    /// A clicked mark's rows as a drill over the row source, drained by
    /// `SqllyDataTable::render` and handed to the host.
    pending_source_drill: Option<RowSourceDrill>,
    /// Source column metadata.
    pub(crate) source_columns: Vec<Column>,
    /// Legend entries the user has hidden, by name. For radial kinds these
    /// are category names; otherwise series names.
    pub(crate) hidden: HashSet<String>,
    /// Registered save-configuration action. The sidebar's save button only
    /// renders while this is `Some`.
    pub(crate) save_config_handler: Option<ChartSaveConfigHandler>,
    /// Source-row indices a chart mark click resolved to. Drained by
    /// `SqllyDataTable::render`, which selects/reveals those rows on the
    /// Grid tab.
    pub(crate) pending_navigate: Option<Vec<usize>>,
    /// Painted canvas bounds, updated by the canvas when they change.
    pub(crate) bounds: Bounds<Pixels>,
    /// Theme shared with the host grid.
    pub theme: GridTheme,
    /// Mirrors [`crate::GridConfig::animations`] (informational for the
    /// sidebar's transient surfaces).
    pub animations: bool,
    /// Font size for chart text (matches the grid's cell font).
    pub font_size: f32,
    /// Focus handle for keyboard input.
    pub focus_handle: FocusHandle,
    /// Current width of the chart controls sidebar, kept in sync by the host
    /// widget.
    pub(crate) sidebar_width: f32,
}

impl Drop for ChartState {
    /// A chart that goes away stops its background read of the source.
    fn drop(&mut self) {
        self.cancel_scan();
    }
}

impl ChartState {
    /// Build a chart state over a shared source snapshot and run the initial
    /// extraction.
    #[must_use]
    pub fn new(
        source_columns: Vec<Column>,
        source_rows: Arc<Vec<Vec<CellValue>>>,
        config: ChartConfig,
        theme: GridTheme,
        animations: bool,
        font_size: f32,
        focus_handle: FocusHandle,
    ) -> Self {
        let mut state = Self {
            extracted_config: config.clone(),
            config,
            outcome: Err(ChartError::NoRows),
            source_rows,
            row_source: None,
            roles: None,
            scan: None,
            scan_generation: 0,
            scan_failed: false,
            histogram: None,
            label_index: None,
            paint_epoch: 0,
            paint_cache: RefCell::new(None),
            source_drill_enabled: false,
            drill_to_host: false,
            show_legend: true,
            empty_state_hint: true,
            pending_source_drill: None,
            source_columns,
            hidden: HashSet::new(),
            save_config_handler: None,
            pending_navigate: None,
            bounds: Bounds::default(),
            theme,
            animations,
            font_size,
            focus_handle,
            sidebar_width: super::widget::DEFAULT_CHART_SIDEBAR_WIDTH,
        };
        state.classify_in_memory_rows();
        state.recompute();
        state
    }

    /// Replace the source snapshot (e.g. after the flat grid appended rows)
    /// and recompute. O(1) extra memory when `rows` shares the grid's Arc.
    /// In-memory rows are extracted inline, so [`Self::data`] is current on
    /// return.
    pub fn set_source(&mut self, columns: Vec<Column>, rows: Arc<Vec<Vec<CellValue>>>) {
        self.set_source_with(columns, rows, false);
    }

    /// [`Self::set_source`] for the on-screen chart: a large in-memory source
    /// is extracted on the background executor (see
    /// [`BACKGROUND_EXTRACTION_ROWS`]) so the UI never stalls.
    pub(crate) fn set_source_in_background(
        &mut self,
        columns: Vec<Column>,
        rows: Arc<Vec<Vec<CellValue>>>,
    ) {
        self.set_source_with(columns, rows, true);
    }

    fn set_source_with(
        &mut self,
        columns: Vec<Column>,
        rows: Arc<Vec<Vec<CellValue>>>,
        background: bool,
    ) {
        self.source_columns = columns;
        self.source_rows = rows;
        if self.row_source.is_none() {
            self.classify_in_memory_rows();
        }
        self.recompute_with(background);
    }

    /// Whether `rows` is a different snapshot than the current source.
    pub(crate) fn source_differs(&self, rows: &Arc<Vec<Vec<CellValue>>>) -> bool {
        !Arc::ptr_eq(&self.source_rows, rows)
    }

    /// Chart `source` — the complete result — instead of the in-memory rows,
    /// or go back to the in-memory rows with `None`. Every recompute then
    /// reads `source` on the background executor while the previous chart
    /// stays up with a progress label. Click-to-navigate is unavailable
    /// meanwhile: the grid only holds a window of the rows.
    pub fn set_row_source(&mut self, columns: Vec<Column>, source: Option<Arc<dyn RowSource>>) {
        self.source_columns = columns;
        self.row_source = source;
        if self.row_source.is_some() {
            // Decided by the first read of the new source.
            self.roles = None;
        } else {
            self.classify_in_memory_rows();
        }
        self.recompute();
    }

    /// Decide the column roles from the in-memory rows. Runs once per
    /// source, not per render or per config change.
    fn classify_in_memory_rows(&mut self) {
        self.roles = Some(classify_rows(self.source_columns.len(), &self.source_rows).into());
    }

    /// Whether this chart reads a [`RowSource`] rather than in-memory rows.
    #[must_use]
    pub fn has_row_source(&self) -> bool {
        self.row_source.is_some()
    }

    /// Whether `source` is the row source already installed.
    #[must_use]
    pub fn row_source_is(&self, source: &Arc<dyn RowSource>) -> bool {
        self.row_source
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, source))
    }

    /// Whether a background extraction is queued or running.
    #[must_use]
    pub fn is_scanning(&self) -> bool {
        self.scan.is_some()
    }

    /// The label shown over the chart while a background extraction runs,
    /// or after one failed; `None` otherwise.
    #[must_use]
    pub fn scan_status(&self) -> Option<String> {
        if let Some(scan) = &self.scan {
            let percent = progress_percent(scan.control.scanned(), scan.total);
            return Some(crate::localization::format(
                "datatable.chart.scan.progress",
                &[
                    ("percent", &percent.to_string()),
                    ("total", &scan.total.to_string()),
                ],
            ));
        }
        self.scan_failed
            .then(|| crate::localization::text("datatable.chart.scan.failed"))
    }

    /// Take the queued background extraction for the canvas to run.
    pub(crate) fn take_pending_scan(&mut self) -> Option<ChartScanJob> {
        self.scan.as_mut().and_then(|scan| scan.job.take())
    }

    /// Install a finished background extraction, unless a newer one
    /// replaced it (or it was cancelled).
    pub(crate) fn apply_scan(&mut self, output: ChartScanOutput) {
        if output.generation != self.scan_generation || self.scan.is_none() {
            return;
        }
        self.scan = None;
        if let Some(roles) = output.roles {
            self.roles = Some(roles);
        }
        match output.outcome {
            Ok(extraction) => {
                self.scan_failed = false;
                self.install(extraction);
            }
            Err(_) => {
                self.scan_failed = true;
                self.outcome = Err(ChartError::NoRows);
                self.histogram = None;
            }
        }
        self.paint_epoch += 1;
    }

    fn install(&mut self, extraction: Extraction) {
        self.outcome = extraction.data;
        self.histogram = extraction.histogram;
        self.label_index = extraction.label_index;
    }

    /// How many rows the chart reads.
    fn total_rows(&self) -> usize {
        self.row_source
            .as_ref()
            .map_or(self.source_rows.len(), |source| source.row_count())
    }

    /// Re-run extraction against the current source + config. Called when
    /// the source changes and by config changes that alter the extracted
    /// data; invalidates the cached paint.
    pub(crate) fn recompute(&mut self) {
        self.recompute_with(false);
    }

    /// [`Self::recompute`]; with `background`, an in-memory source over
    /// [`BACKGROUND_EXTRACTION_ROWS`] rows is extracted on the background
    /// executor (the job starts when the chart canvas next renders) instead
    /// of inline.
    fn recompute_with(&mut self, background: bool) {
        self.config.clamp_to_columns(self.source_columns.len());
        self.extracted_config = self.config.clone();
        self.paint_epoch += 1;
        self.scan_failed = false;
        if let Some(source) = self.row_source.clone() {
            self.queue_scan(source, false);
            return;
        }
        if background && self.source_rows.len() > BACKGROUND_EXTRACTION_ROWS {
            // The previous chart stays up (with a progress label) until the
            // extraction lands.
            let source: Arc<dyn RowSource> = self.source_rows.clone();
            self.queue_scan(source, true);
            return;
        }
        self.cancel_scan();
        let roles = match &self.roles {
            Some(roles) => Arc::clone(roles),
            None => {
                self.classify_in_memory_rows();
                self.roles.clone().unwrap_or_default()
            }
        };
        let extraction = extract_rows_with_roles(
            &self.source_columns,
            &roles,
            &self.source_rows,
            &self.config,
        );
        self.install(extraction);
    }

    /// Queue a background extraction over `source` for the current config,
    /// cancelling any earlier one. The current chart stays until it lands.
    fn queue_scan(&mut self, source: Arc<dyn RowSource>, track_rows: bool) {
        self.cancel_scan();
        let control = ScanControl::new();
        let total = source.row_count();
        let job = ChartScanJob {
            generation: self.scan_generation,
            control: Arc::clone(&control),
            source,
            columns: self.source_columns.clone(),
            config: self.config.clone(),
            roles: self.roles.clone(),
            track_rows,
        };
        self.scan = Some(ChartScan {
            control,
            total,
            job: Some(job),
        });
    }

    /// Stop the queued or running background extraction, if any. Its result
    /// can no longer apply, even if it already finished.
    fn cancel_scan(&mut self) {
        self.scan_generation += 1;
        if let Some(scan) = self.scan.take() {
            scan.control.cancel();
        }
    }

    /// Replace the whole config. Equal configs are a no-op, and a change
    /// that leaves the extracted data as it is (click-to-navigate, or bar ↔
    /// line ↔ area ↔ pie ↔ donut over the same categories) only repaints;
    /// anything else recomputes.
    pub fn set_config(&mut self, config: ChartConfig) {
        self.set_config_with(config, false);
    }

    /// [`Self::set_config`] from the chart's own controls: a large
    /// in-memory source re-extracts on the background executor.
    pub(crate) fn set_config_in_background(&mut self, config: ChartConfig) {
        self.set_config_with(config, true);
    }

    fn set_config_with(&mut self, mut config: ChartConfig, background: bool) {
        config.clamp_to_columns(self.source_columns.len());
        let same_data = same_extraction(&self.extracted_config, &config, self.total_rows());
        self.config = config;
        if !same_data {
            self.recompute_with(background);
        }
    }

    /// Switch the chart kind (recomputing only when the kind changes the
    /// extracted data).
    pub fn set_kind(&mut self, kind: ChartKind) {
        self.set_kind_with(kind, false);
    }

    /// [`Self::set_kind`] from the sidebar (see
    /// [`Self::set_config_in_background`]).
    pub(crate) fn set_kind_in_background(&mut self, kind: ChartKind) {
        self.set_kind_with(kind, true);
    }

    fn set_kind_with(&mut self, kind: ChartKind, background: bool) {
        if self.config.kind != kind {
            let mut config = self.config.clone();
            config.kind = kind;
            self.set_config_with(config, background);
        }
    }

    // ------------------------------------------------------------------
    // Legend
    // ------------------------------------------------------------------

    /// Show/hide one legend entry (a series name, or a category name for
    /// radial kinds). Refuses to hide the last visible entry.
    pub fn toggle_legend_entry(&mut self, label: &str) {
        let visible = self.visible_legend_count();
        if self.hidden.contains(label) {
            self.hidden.remove(label);
        } else if visible > 1 {
            self.hidden.insert(label.to_string());
        }
        self.paint_epoch += 1;
    }

    /// How many legend entries are currently visible (categories for radial
    /// kinds, series otherwise).
    #[must_use]
    pub fn visible_legend_count(&self) -> usize {
        let radial = matches!(self.config.kind, ChartKind::Pie | ChartKind::Donut);
        match self.outcome {
            Ok(ref data) if radial => data
                .categories
                .iter()
                .filter(|c| !self.hidden.contains(*c))
                .count(),
            Ok(ref data) => data
                .series
                .iter()
                .filter(|s| !self.hidden.contains(&s.name))
                .count(),
            Err(_) => 0,
        }
    }

    // ------------------------------------------------------------------
    // Paint / export
    // ------------------------------------------------------------------

    /// The theme-resolved paint snapshot for the current kind, with
    /// legend-hidden entries excluded. `Err` carries the message to render
    /// instead of a plot.
    pub fn paint_for(&self) -> Result<ChartPaint, String> {
        self.paint().map(|paint| (*paint).clone())
    }

    /// [`Self::paint_for`] shared: built once per change to the data, the
    /// legend, the kind, the theme, or the font size, then handed to every
    /// frame and click by reference.
    pub(crate) fn paint(&self) -> Result<Arc<ChartPaint>, String> {
        if let Some(cache) = self.paint_cache.borrow().as_ref() {
            if cache.epoch == self.paint_epoch
                && cache.kind == self.config.kind
                && cache.paint.font_size.to_bits() == self.font_size.to_bits()
                && cache.paint.theme == self.theme
            {
                return Ok(Arc::clone(&cache.paint));
            }
        }
        let paint = Arc::new(self.build_paint()?);
        *self.paint_cache.borrow_mut() = Some(PaintCache {
            epoch: self.paint_epoch,
            kind: self.config.kind,
            paint: Arc::clone(&paint),
        });
        Ok(paint)
    }

    fn build_paint(&self) -> Result<ChartPaint, String> {
        if self.config.kind == ChartKind::Histogram {
            return self.paint_for_histogram();
        }
        let data = match &self.outcome {
            Ok(data) => data,
            // Nothing drawn yet: say what the background read is doing
            // instead of a "no rows" message.
            Err(error) => return Err(self.scan_status().unwrap_or_else(|| error.message())),
        };
        if matches!(self.config.kind, ChartKind::Pie | ChartKind::Donut) {
            self.paint_for_radial(data)
        } else {
            self.paint_for_cartesian(data)
        }
    }

    fn paint_for_histogram(&self) -> Result<ChartPaint, String> {
        if let Some(status) = self.scan_status().filter(|_| self.histogram.is_none()) {
            return Err(status);
        }
        let histogram = match &self.histogram {
            Some(Ok(histogram)) => histogram,
            Some(Err(error)) => return Err(error.message()),
            None => return Err(HistogramError::NoNumericColumn.message()),
        };
        Ok(ChartPaint::from_histogram(
            &histogram.name,
            &histogram.bins,
            &self.theme,
            self.font_size,
        ))
    }

    fn paint_for_radial(&self, data: &ChartData) -> Result<ChartPaint, String> {
        if let Some(message) = data.radial_error() {
            return Err(message);
        }
        // Hidden categories are excluded; slice colors stay keyed to the
        // ORIGINAL category index so hiding a slice never recolors the rest.
        let mut categories = Vec::new();
        let mut values = Vec::new();
        let mut slice_colors = Vec::new();
        let mut category_index = Vec::new();
        if let Some(series) = data.series.first() {
            for (index, (category, value)) in data.categories.iter().zip(&series.values).enumerate()
            {
                if self.hidden.contains(category) {
                    continue;
                }
                categories.push(category.clone());
                values.push(*value);
                slice_colors.push(series_color(&self.theme, index));
                category_index.push(index);
            }
        }
        // Every positive slice hidden (a legend left over from other data):
        // there is no pie to draw, so say why instead of painting nothing.
        if !values.iter().flatten().any(|value| *value > 0.0) {
            return Err(crate::localization::text(
                "datatable.chart.error.radial_requires_positive_value",
            ));
        }
        let series = vec![PaintSeries {
            name: data
                .series
                .first()
                .map(|s| s.name.clone())
                .unwrap_or_default(),
            color: series_color(&self.theme, 0),
            values,
        }];
        Ok(ChartPaint::new(
            self.config.kind,
            categories,
            series,
            slice_colors,
            category_index,
            &self.theme,
            self.font_size,
        ))
    }

    fn paint_for_cartesian(&self, data: &ChartData) -> Result<ChartPaint, String> {
        // Hidden series are excluded; the rest keep their original colors.
        let visible: Vec<(usize, &ChartSeries)> = data
            .series
            .iter()
            .enumerate()
            .filter(|(_, s)| !self.hidden.contains(&s.name))
            .collect();
        let visible = if visible.is_empty() {
            // Defensive: the toggle guards against hiding the last series,
            // but a renamed column could leave the set stale.
            data.series.iter().enumerate().take(1).collect()
        } else {
            visible
        };
        let series = visible
            .iter()
            .map(|(index, s)| PaintSeries {
                name: s.name.clone(),
                color: series_color(&self.theme, *index),
                values: s.values.clone(),
            })
            .collect();
        Ok(ChartPaint::new(
            self.config.kind,
            data.categories.clone(),
            series,
            Vec::new(),
            Vec::new(),
            &self.theme,
            self.font_size,
        ))
    }

    /// The chart as a standalone SVG document at the standard export size,
    /// or `None` when there is nothing to chart.
    #[must_use]
    pub fn svg(&self) -> Option<String> {
        self.paint()
            .ok()
            .map(|paint| chart_svg(&paint, SVG_EXPORT_WIDTH, SVG_EXPORT_HEIGHT))
    }

    /// The extracted categories and series behind the chart, when there is
    /// anything to chart. For a histogram these are the bins (range labels)
    /// and their counts.
    #[must_use]
    pub fn data(&self) -> Option<&ChartData> {
        self.outcome.as_ref().ok()
    }

    /// Whether the current source has anything chartable.
    #[must_use]
    pub fn is_chartable(&self) -> bool {
        self.outcome.is_ok()
    }

    /// The human-facing message shown instead of a plot (empty when the
    /// chart is renderable).
    #[must_use]
    pub fn empty_message(&self) -> String {
        match self.outcome {
            Ok(_) => String::new(),
            Err(ref error) => match &self.histogram {
                Some(Err(histogram)) if self.config.kind == ChartKind::Histogram => {
                    histogram.message()
                }
                _ => error.message(),
            },
        }
    }

    /// How many series the extraction produced (before legend hiding).
    #[must_use]
    pub fn series_count(&self) -> usize {
        self.outcome.as_ref().map_or(0, |d| d.series.len())
    }

    /// How many categories the extraction produced (before legend hiding).
    #[must_use]
    pub fn category_count(&self) -> usize {
        self.outcome.as_ref().map_or(0, |d| d.categories.len())
    }

    /// Whether any truncation flag is set (drives the "Showing …" note).
    /// A histogram bins every row, so it is never truncated.
    #[must_use]
    pub fn is_truncated(&self) -> bool {
        self.config.kind != ChartKind::Histogram
            && self.outcome.as_ref().is_ok_and(|d| {
                d.categories_truncated
                    || d.series_truncated
                    || d.categories_capped
                    || d.downsampled_rows.is_some()
            })
    }

    /// The "Showing …" note describing every active cap, or `None` when
    /// nothing was dropped. Rendered above the canvas so a capped chart is
    /// never mistaken for the whole result set. A histogram bins every row
    /// and has none.
    #[must_use]
    pub fn truncation_note(&self) -> Option<String> {
        if self.config.kind == ChartKind::Histogram {
            return None;
        }
        let data = self.outcome.as_ref().ok()?;
        let mut parts = Vec::new();
        if data.categories_truncated {
            let top_n = self.config.top_n.clamp(1, super::config::MAX_CATEGORIES);
            parts.push(crate::localization::format(
                "datatable.chart.truncation.top_categories",
                &[("count", &top_n.to_string())],
            ));
        }
        if data.series_truncated {
            parts.push(crate::localization::format(
                "datatable.chart.truncation.first_numeric_columns",
                &[("count", &super::config::MAX_SERIES.to_string())],
            ));
        }
        if data.categories_capped {
            parts.push(crate::localization::format(
                "datatable.chart.truncation.first_distinct_categories",
                &[("count", &super::stream::MAX_TRACKED_CATEGORIES.to_string())],
            ));
        }
        if let Some(rows) = data.downsampled_rows {
            parts.push(crate::localization::format(
                "datatable.chart.truncation.downsampled_shape",
                &[
                    ("rows", &rows.to_string()),
                    ("points", &data.categories.len().to_string()),
                ],
            ));
        }
        if parts.is_empty() {
            return None;
        }
        let details = parts.join(&crate::localization::text(
            "datatable.chart.truncation.component_separator",
        ));
        Some(crate::localization::format(
            "datatable.chart.truncation.showing",
            &[("details", &details)],
        ))
    }

    /// The numeric source columns — the sidebar's Values list — from the
    /// cached column roles.
    #[must_use]
    pub(crate) fn numeric_columns(&self) -> Vec<usize> {
        let Some(roles) = &self.roles else {
            return Vec::new();
        };
        roles
            .iter()
            .take(self.source_columns.len())
            .enumerate()
            .filter(|(_, role)| **role == ColumnRole::Numeric)
            .map(|(index, _)| index)
            .collect()
    }

    /// The value columns the chart actually plots: the configured list, or —
    /// when it is empty — the auto-selected set (every numeric column, capped
    /// at [`super::config::MAX_SERIES`]), mirroring extraction. The sidebar
    /// checks these rows so "auto" never looks like "nothing selected".
    #[must_use]
    pub fn effective_value_columns(&self) -> Vec<usize> {
        if !self.config.value_columns.is_empty() {
            return self.config.value_columns.clone();
        }
        let mut numeric = self.numeric_columns();
        numeric.truncate(super::config::MAX_SERIES);
        numeric
    }

    /// The legend rows for the current kind: `(label, swatch color, hidden)`
    /// in display order — categories for radial kinds, series otherwise.
    /// Hidden entries are included (rendered dimmed/struck) so they can be
    /// toggled back on. Histograms label their bins on the axis and have no
    /// legend.
    #[must_use]
    pub(crate) fn legend_entries(&self) -> Vec<(String, gpui::Hsla, bool)> {
        if self.config.kind == ChartKind::Histogram {
            return Vec::new();
        }
        let Ok(data) = &self.outcome else {
            return Vec::new();
        };
        if matches!(self.config.kind, ChartKind::Pie | ChartKind::Donut) {
            data.categories
                .iter()
                .enumerate()
                .map(|(index, category)| {
                    (
                        category.clone(),
                        series_color(&self.theme, index),
                        self.hidden.contains(category),
                    )
                })
                .collect()
        } else {
            data.series
                .iter()
                .enumerate()
                .map(|(index, series)| {
                    (
                        series.name.clone(),
                        series_color(&self.theme, index),
                        self.hidden.contains(&series.name),
                    )
                })
                .collect()
        }
    }

    /// Name of the column labelling the categories, if extraction found one
    /// (the legend strip's "by …" tag).
    #[must_use]
    pub(crate) fn label_column_name(&self) -> Option<String> {
        self.outcome
            .as_ref()
            .ok()
            .and_then(|data| data.label_column.clone())
    }

    // ------------------------------------------------------------------
    // Click-to-navigate
    // ------------------------------------------------------------------

    /// Resolve a click at canvas-relative `(x, y)` against the painted
    /// chart and queue the driving source rows for the host widget to
    /// select/reveal on the Grid tab. Returns whether a mark was hit.
    /// Inert while [`ChartConfig::navigate_on_click`] is off, and before the
    /// canvas has been laid out.
    pub fn request_navigate_at(&mut self, x: f32, y: f32) -> bool {
        if !self.config.navigate_on_click {
            return false;
        }
        let Ok(paint) = self.paint() else {
            return false;
        };
        let width = f32::from(self.bounds.size.width);
        let height = f32::from(self.bounds.size.height);
        let Some((category, _)) = paint.hit_test(width, height, x, y) else {
            return false;
        };
        // No Grid tab to land on: the host decides what a click shows.
        if self.drill_to_host {
            if !self.source_drill_enabled {
                return false;
            }
            let Some(drill) = self.mark_drill(&paint, category) else {
                return false;
            };
            self.pending_source_drill = Some(drill);
            return true;
        }
        let rows = self
            .outcome
            .as_ref()
            .ok()
            .and_then(|data| data.category_rows.get(paint.data_category(category)))
            .cloned()
            .unwrap_or_default();
        if rows.is_empty() {
            // An aggregated mark over a row source: its rows were never
            // collected, so hand the host a test that finds them.
            if self.row_source.is_some() && self.source_drill_enabled {
                if let Some(drill) = self.mark_drill(&paint, category) {
                    self.pending_source_drill = Some(drill);
                    return true;
                }
            }
            return false;
        }
        self.pending_navigate = Some(rows);
        true
    }

    /// The rows behind mark `category` of `paint` as a test over full rows:
    /// the label column's label equals the category (bars, points, slices),
    /// or the value falls in the bin (histograms). `None` when the
    /// categories are row numbers, which have no column to test.
    fn mark_drill(&self, paint: &ChartPaint, category: usize) -> Option<RowSourceDrill> {
        let field_label = |column: usize, value: &str| {
            let name = self
                .source_columns
                .get(column)
                .map_or("?", |c| c.name.as_str());
            crate::localization::format(
                "datatable.grid.drill_filter.field_equals",
                &[("field_name", name), ("values", value)],
            )
        };
        if self.config.kind == ChartKind::Histogram {
            let Some(Ok(histogram)) = &self.histogram else {
                return None;
            };
            let bin = paint.data_category(category);
            if bin >= histogram.bins.counts.len() {
                return None;
            }
            let column = histogram.column;
            let bins = histogram.bins.clone();
            let label = field_label(column, &bins.label(bin));
            return Some(RowSourceDrill::new(label, move |row| {
                row.get(column)
                    .and_then(super::model::numeric_cell)
                    .is_some_and(|value| bins.bin_for(value) == bin)
            }));
        }
        let column = self.label_index?;
        let wanted = paint.categories.get(category)?.clone();
        let label = field_label(column, &wanted);
        let format = LabelFormat::for_column(&self.source_columns, column);
        Some(RowSourceDrill::new(label, move |row| {
            match row.get(column) {
                Some(CellValue::Text(text)) => *text == wanted,
                other => format.text(other) == wanted,
            }
        }))
    }

    /// Take the queued drill over the row source, if any.
    pub(crate) fn take_pending_source_drill(&mut self) -> Option<RowSourceDrill> {
        self.pending_source_drill.take()
    }

    /// Whether a click on a mark does anything: click-to-navigate is on and,
    /// when there is no Grid tab to land on, a host drill handler is
    /// registered.
    #[must_use]
    pub fn marks_clickable(&self) -> bool {
        self.config.navigate_on_click && (!self.drill_to_host || self.source_drill_enabled)
    }

    /// Where the chart canvas painted on the last frame, in window
    /// coordinates.
    #[must_use]
    pub fn bounds(&self) -> Bounds<Pixels> {
        self.bounds
    }

    /// Take the queued navigation rows, if any. Called by the host widget.
    pub(crate) fn take_pending_navigate(&mut self) -> Option<Vec<usize>> {
        self.pending_navigate.take()
    }

    // ------------------------------------------------------------------
    // Save configuration
    // ------------------------------------------------------------------

    /// Register (or replace) the save-configuration action. While registered,
    /// the sidebar renders a save button that invokes the handler with the
    /// live [`ChartConfig`].
    pub fn on_save_config(&mut self, handler: impl Fn(&ChartConfig, &mut App) + 'static) {
        self.save_config_handler = Some(Rc::new(handler));
    }

    /// Remove the save-configuration action; the sidebar's save button
    /// disappears.
    pub fn clear_save_config_handler(&mut self) {
        self.save_config_handler = None;
    }

    /// Whether a save-configuration action is currently registered.
    #[must_use]
    pub fn has_save_config_handler(&self) -> bool {
        self.save_config_handler.is_some()
    }

    /// The registered save-configuration action, if any.
    #[must_use]
    pub fn save_config_handler(&self) -> Option<ChartSaveConfigHandler> {
        self.save_config_handler.clone()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;
    use crate::data::{Column, ColumnKind};

    fn sample_columns() -> Vec<Column> {
        vec![
            Column::new("name", ColumnKind::Text, 120.0),
            Column::new("score", ColumnKind::Integer, 90.0),
        ]
    }

    fn sample_rows() -> Vec<Vec<CellValue>> {
        ["a", "b", "c", "d"]
            .iter()
            .enumerate()
            .map(|(i, name)| {
                vec![
                    CellValue::Text((*name).to_string()),
                    CellValue::Integer((i * 10 + 10) as i64),
                ]
            })
            .collect()
    }

    fn state(cx: &gpui::TestAppContext, config: ChartConfig) -> ChartState {
        let focus = cx.update(|cx| cx.focus_handle());
        ChartState::new(
            sample_columns(),
            Arc::new(sample_rows()),
            config,
            crate::grid::theme::GridTheme::default(),
            false,
            14.0,
            focus,
        )
    }

    fn laid_out(s: &mut ChartState) {
        s.bounds = Bounds {
            origin: gpui::point(px0(), px0()),
            size: gpui::size(pxv(400.0), pxv(300.0)),
        };
    }

    #[gpui::test]
    fn navigate_click_gated_by_config(cx: &mut gpui::TestAppContext) {
        let mut s = state(cx, ChartConfig::default());
        laid_out(&mut s);

        // Disabled by config: clicks resolve nothing.
        s.config.navigate_on_click = false;
        assert!(!s.request_navigate_at(200.0, 150.0));
        assert!(s.take_pending_navigate().is_none());

        // Enabled: a click in the middle of the plot hits a category slot
        // and queues exactly its source rows.
        s.config.navigate_on_click = true;
        assert!(s.request_navigate_at(200.0, 150.0));
        let rows = s.take_pending_navigate().expect("navigate queued");
        assert_eq!(rows.len(), 1, "per-row categories carry one row each");
        assert!(rows[0] < 4);

        // The queue drains — a second take is empty.
        assert!(s.take_pending_navigate().is_none());
    }

    #[gpui::test]
    fn navigate_click_outside_plot_misses(cx: &mut gpui::TestAppContext) {
        let mut s = state(cx, ChartConfig::default());
        laid_out(&mut s);
        // Far left gutter tick area and far below the plot: no hit.
        assert!(!s.request_navigate_at(2.0, 150.0));
        assert!(!s.request_navigate_at(200.0, 299.0));
        assert!(s.take_pending_navigate().is_none());
    }

    #[gpui::test]
    fn navigate_before_layout_is_inert(cx: &mut gpui::TestAppContext) {
        let mut s = state(cx, ChartConfig::default());
        assert_eq!(s.bounds, Bounds::default(), "the canvas never painted");
        assert!(!s.request_navigate_at(200.0, 150.0));
        assert!(s.take_pending_navigate().is_none());
    }

    #[gpui::test]
    fn histogram_navigates_to_bin_rows(cx: &mut gpui::TestAppContext) {
        let mut s = state(
            cx,
            ChartConfig {
                kind: ChartKind::Histogram,
                ..ChartConfig::default()
            },
        );
        let paint = s.paint_for().expect("histogram over score");
        let data = s.data().expect("bins as data");
        assert_eq!(paint.categories.len(), data.category_rows.len());
        let total: usize = data.category_rows.iter().map(Vec::len).sum();
        assert_eq!(total, 4, "every source row lands in exactly one bin");
        laid_out(&mut s);
        assert!(s.request_navigate_at(200.0, 150.0));
        let rows = s.take_pending_navigate().expect("bin navigate queued");
        assert!(!rows.is_empty() && rows.len() <= 4);
    }

    #[gpui::test]
    fn radial_hit_test_resolves_slices(cx: &mut gpui::TestAppContext) {
        let mut s = state(
            cx,
            ChartConfig {
                kind: ChartKind::Pie,
                value_columns: vec![1],
                ..ChartConfig::default()
            },
        );
        assert!(s.paint_for().is_ok(), "pie over one non-negative series");
        laid_out(&mut s);
        // Values 10/20/30/40: slices at 12, 3, 6 (ish), and 9 o'clock.
        // Clicking just above center hits the first (12 o'clock) slice.
        assert!(s.request_navigate_at(200.0, 120.0));
        let rows = s.take_pending_navigate().expect("slice hit");
        assert_eq!(rows, vec![0]);
        // The donut hole is a miss on a donut chart.
        s.config.kind = ChartKind::Donut;
        assert!(s.paint_for().is_ok(), "donut");
        assert!(!s.request_navigate_at(200.0, 150.0), "hole misses");
    }

    #[gpui::test]
    fn legend_toggle_guards_last_visible_entry(cx: &mut gpui::TestAppContext) {
        let mut s = state(cx, ChartConfig::default());
        s.set_kind(ChartKind::Pie);
        s.set_config(ChartConfig {
            kind: ChartKind::Pie,
            value_columns: vec![1],
            ..ChartConfig::default()
        });
        let radial_count = s.visible_legend_count();
        assert!(radial_count >= 2);
        // Hide all but one; the last one refuses to hide.
        for _ in 1..radial_count {
            let name = s
                .outcome
                .as_ref()
                .expect("outcome")
                .categories
                .iter()
                .find(|c| !s.hidden.contains(*c))
                .cloned()
                .expect("a visible category");
            s.toggle_legend_entry(&name);
        }
        assert_eq!(s.visible_legend_count(), 1);
        let last = s
            .outcome
            .as_ref()
            .expect("outcome")
            .categories
            .iter()
            .find(|c| !s.hidden.contains(*c))
            .cloned()
            .expect("the last visible category");
        s.toggle_legend_entry(&last);
        assert_eq!(s.visible_legend_count(), 1, "last entry stays visible");
    }

    #[gpui::test]
    fn truncation_note_names_the_active_caps(cx: &mut gpui::TestAppContext) {
        let mut s = state(cx, ChartConfig::default());
        assert_eq!(s.truncation_note(), None, "nothing dropped, no note");
        s.set_config(ChartConfig {
            top_n: 2,
            ..ChartConfig::default()
        });
        assert_eq!(
            s.truncation_note().as_deref(),
            Some("Showing top 2 categories"),
            "the note reports the configured limit, not the hard cap"
        );
    }

    #[gpui::test]
    fn effective_value_columns_reflect_auto_selection(cx: &mut gpui::TestAppContext) {
        let mut s = state(cx, ChartConfig::default());
        assert_eq!(
            s.effective_value_columns(),
            vec![1],
            "auto mode reports the numeric columns the extraction plots"
        );
        s.set_config(ChartConfig {
            value_columns: vec![1],
            ..ChartConfig::default()
        });
        assert_eq!(s.effective_value_columns(), vec![1]);
    }

    #[gpui::test]
    fn legend_entries_follow_kind_and_hidden_state(cx: &mut gpui::TestAppContext) {
        let mut s = state(cx, ChartConfig::default());
        let entries = s.legend_entries();
        assert_eq!(entries.len(), 1, "one series → one legend row");
        assert_eq!(entries[0].0, "score");
        assert!(!entries[0].2);
        assert_eq!(s.label_column_name().as_deref(), Some("name"));

        // Radial kinds list categories instead, and hidden entries stay
        // listed (dimmed) so they can be re-enabled.
        s.set_config(ChartConfig {
            kind: ChartKind::Pie,
            value_columns: vec![1],
            ..ChartConfig::default()
        });
        let entries = s.legend_entries();
        assert_eq!(entries.len(), 4, "four categories → four legend rows");
        s.toggle_legend_entry("a");
        let entries = s.legend_entries();
        assert_eq!(entries.len(), 4);
        assert!(entries
            .iter()
            .any(|(name, _, hidden)| name == "a" && *hidden));

        // Histograms have no legend — bins label themselves on the axis.
        s.set_config(ChartConfig {
            kind: ChartKind::Histogram,
            ..ChartConfig::default()
        });
        assert!(s.legend_entries().is_empty());
    }

    #[gpui::test]
    fn empty_message_reflects_extraction_error(cx: &mut gpui::TestAppContext) {
        let focus = cx.update(|cx| cx.focus_handle());
        let s = ChartState::new(
            vec![Column::new("name", ColumnKind::Text, 120.0)],
            Arc::new(vec![vec![CellValue::Text("only text".into())]]),
            ChartConfig::default(),
            crate::grid::theme::GridTheme::default(),
            false,
            14.0,
            focus,
        );
        assert!(!s.is_chartable());
        assert_eq!(s.empty_message(), "No numeric columns to chart");
        assert!(s.paint_for().is_err());
        assert!(s.svg().is_none());
    }

    fn px0() -> gpui::Pixels {
        gpui::px(0.0)
    }
    fn pxv(v: f32) -> gpui::Pixels {
        gpui::px(v)
    }

    #[gpui::test]
    fn equal_and_presentation_only_configs_skip_extraction(cx: &mut gpui::TestAppContext) {
        let mut s = state(cx, ChartConfig::default());
        let epoch = s.paint_epoch;
        s.set_config(ChartConfig::default());
        assert_eq!(s.paint_epoch, epoch, "an equal config is a no-op");
        s.set_config(ChartConfig {
            navigate_on_click: false,
            ..ChartConfig::default()
        });
        assert_eq!(s.paint_epoch, epoch, "click-to-navigate is presentation");
        assert!(!s.config.navigate_on_click);
        for kind in [ChartKind::Line, ChartKind::Area, ChartKind::Bar] {
            s.set_kind(kind);
            assert_eq!(s.paint_epoch, epoch, "{kind:?} draws the same data");
            assert_eq!(s.config.kind, kind);
            assert!(s.paint_for().is_ok());
        }
        s.set_config(ChartConfig {
            value_columns: vec![1],
            kind: ChartKind::Pie,
            ..ChartConfig::default()
        });
        assert_ne!(s.paint_epoch, epoch, "new value columns re-extract");
        let epoch = s.paint_epoch;
        s.set_kind(ChartKind::Donut);
        assert_eq!(s.paint_epoch, epoch);
        s.set_kind(ChartKind::Histogram);
        assert_ne!(s.paint_epoch, epoch, "histograms bin instead");
    }

    #[gpui::test]
    fn paint_is_shared_until_what_it_draws_changes(cx: &mut gpui::TestAppContext) {
        let mut s = state(cx, ChartConfig::default());
        let first = s.paint().expect("paints");
        assert!(
            Arc::ptr_eq(&first, &s.paint().expect("paints")),
            "frames share it"
        );
        s.set_kind(ChartKind::Line);
        let line = s.paint().expect("paints");
        assert!(!Arc::ptr_eq(&first, &line), "a new kind repaints");
        s.theme.bg = gpui::black();
        let themed = s.paint().expect("paints");
        assert!(!Arc::ptr_eq(&line, &themed), "a new theme repaints");
        assert_eq!(themed.background, gpui::black());
        s.font_size = 20.0;
        let sized = s.paint().expect("paints");
        assert!(!Arc::ptr_eq(&themed, &sized));
        assert!(Arc::ptr_eq(&sized, &s.paint().expect("paints")));
    }

    #[gpui::test]
    fn column_roles_are_classified_once_per_source(cx: &mut gpui::TestAppContext) {
        let mut s = state(cx, ChartConfig::default());
        let roles = s.roles.clone().expect("classified");
        s.set_config(ChartConfig {
            aggregate: crate::chart::config::ChartAggregate::Sum,
            ..ChartConfig::default()
        });
        assert!(
            Arc::ptr_eq(&roles, s.roles.as_ref().expect("classified")),
            "a config change reuses the classification"
        );
        assert_eq!(s.numeric_columns(), vec![1]);
        // A new source is classified anew.
        s.set_source(
            sample_columns(),
            Arc::new(vec![vec![CellValue::Integer(1), CellValue::Integer(2)]]),
        );
        assert_eq!(s.numeric_columns(), vec![0, 1]);
    }

    #[gpui::test]
    fn radial_with_every_slice_hidden_says_so(cx: &mut gpui::TestAppContext) {
        let mut s = state(
            cx,
            ChartConfig {
                kind: ChartKind::Pie,
                value_columns: vec![1],
                ..ChartConfig::default()
            },
        );
        // A legend left over from other data can hide every slice.
        s.hidden = ["a", "b", "c", "d"]
            .iter()
            .map(|c| (*c).to_string())
            .collect();
        assert_eq!(
            s.paint_for().err().as_deref(),
            Some("Pie and donut charts need at least one positive value")
        );
        assert!(s.svg().is_none());
        laid_out(&mut s);
        assert!(!s.request_navigate_at(200.0, 150.0));
    }

    #[gpui::test]
    fn histogram_has_no_truncation_note(cx: &mut gpui::TestAppContext) {
        let mut s = state(
            cx,
            ChartConfig {
                top_n: 2,
                ..ChartConfig::default()
            },
        );
        assert!(s.truncation_note().is_some(), "four bars, two drawn");
        s.set_kind(ChartKind::Histogram);
        assert_eq!(s.truncation_note(), None, "a histogram bins every row");
        assert!(!s.is_truncated());
    }

    fn large_rows(n: usize) -> Arc<Vec<Vec<CellValue>>> {
        Arc::new(
            (0..n)
                .map(|i| {
                    vec![
                        CellValue::Text(format!("g{}", i % 7)),
                        CellValue::Integer((i % 100) as i64),
                    ]
                })
                .collect(),
        )
    }

    #[gpui::test]
    fn large_in_memory_sources_extract_in_the_background(cx: &mut gpui::TestAppContext) {
        let focus = cx.update(|cx| cx.focus_handle());
        let mut s = ChartState::new(
            sample_columns(),
            large_rows(BACKGROUND_EXTRACTION_ROWS + 1),
            ChartConfig {
                aggregate: crate::chart::config::ChartAggregate::Sum,
                ..ChartConfig::default()
            },
            crate::grid::theme::GridTheme::default(),
            false,
            14.0,
            focus,
        );
        // Construction (and the public setters) extract inline, so a host
        // that reads `data()` right away always sees the chart.
        assert!(!s.is_scanning());
        assert!(s.is_chartable());
        s.set_source_in_background(sample_columns(), large_rows(BACKGROUND_EXTRACTION_ROWS + 1));
        assert!(s.is_scanning(), "too many rows to extract on the UI thread");
        assert!(s.scan_status().is_some());
        let job = s.take_pending_scan().expect("queued");
        let output = job.run().expect("not cancelled");
        s.apply_scan(output);
        assert!(!s.is_scanning());
        let data = s.data().expect("extracted");
        assert_eq!(data.categories.len(), 7);
        let rows: usize = data.category_rows.iter().map(Vec::len).sum();
        assert_eq!(rows, BACKGROUND_EXTRACTION_ROWS + 1, "rows stay clickable");

        // A job overtaken by a newer source never lands, even once done.
        s.set_source_in_background(sample_columns(), large_rows(BACKGROUND_EXTRACTION_ROWS + 1));
        let stale = s.take_pending_scan().expect("queued");
        s.set_source(sample_columns(), Arc::new(sample_rows()));
        assert!(!s.is_scanning(), "small sources extract synchronously");
        assert_eq!(s.category_count(), 4);
        if let Some(output) = stale.run() {
            s.apply_scan(output);
        }
        assert_eq!(s.category_count(), 4, "the stale result was dropped");
    }

    #[gpui::test]
    fn date_label_drill_matches_formatted_dates(cx: &mut gpui::TestAppContext) {
        let focus = cx.update(|cx| cx.focus_handle());
        let mut s = ChartState::new(
            vec![
                Column::new("day", ColumnKind::Date, 90.0),
                Column::new("n", ColumnKind::Integer, 90.0),
            ],
            Arc::new(vec![
                vec![CellValue::Date(1_704_100_000), CellValue::Integer(1)],
                vec![CellValue::Date(1_704_200_000), CellValue::Integer(2)],
            ]),
            ChartConfig {
                label_column: Some(0),
                ..ChartConfig::default()
            },
            crate::grid::theme::GridTheme::default(),
            false,
            14.0,
            focus,
        );
        assert_eq!(
            s.data().expect("data").categories,
            vec!["2024-01-01", "2024-01-02"],
            "dates label with the date format, not epoch seconds"
        );
        laid_out(&mut s);
        s.drill_to_host = true;
        s.source_drill_enabled = true;
        assert!(s.request_navigate_at(150.0, 150.0));
        let drill = s.take_pending_source_drill().expect("drill");
        assert!(drill.label().contains("2024-01-01"), "{}", drill.label());
        assert!(drill.matches(&[CellValue::Date(1_704_110_000), CellValue::None]));
        assert!(!drill.matches(&[CellValue::Date(1_704_200_000), CellValue::None]));
    }
}
