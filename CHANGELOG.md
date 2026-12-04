# Changelog

All notable changes to `sqlly-datatable` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [13.1.0] - 2026-12-04

### Added
- `SqllyDataTable::sync_chart_source`, the chart counterpart of `sync_pivot_source`: hands the chart the grid's current rows. Call it before reading `ChartState::data` (or `is_chartable`, `series_count`, ...) of a chart the user hasn't opened.
- `PivotState::source_row_count`.
- A LICENSE file (MIT, as `Cargo.toml` already declared).

### Changed
- **The pivot and chart tabs copy the rows only when they need them.** A chart gets the grid's rows the first time its tab is shown (or `sync_chart_source` runs), and a pivot without a layout the first time its tab is shown; a pivot built with a layout still gets them up front, so a host can read its result without showing it. `enable_pivot` and `enable_chart` sync first. A 50,000-row grid with both tabs set up (SQLly's setup) holds 12.1 MB instead of 20.6 MB until one of them is opened (24.5 MB in 12.x).
- **Large copies no longer block the window.** Copying a selection or a whole column of more than 50,000 cells with the keyboard or the context menu formats the text in slices between frames, behind the busy overlay with a progress bar, and writes the clipboard when done; the rows and columns are captured when the copy starts, and the copy is abandoned if the rows are replaced (row-window paging) meanwhile. `GridState::copy_selection` itself still copies at once.

## [13.0.2] - 2026-12-04

### Changed
- `rust-version` is now 1.98.0. The previous 1.96.0 was never true for this dependency set: `gpui-pre-macos` 0.3.14 uses `Option::map_or_default`, which is unstable before 1.98. The new MSRV CI job caught it; hosts on 1.98 or later (SQLly pins 1.98) are unaffected.

## [13.0.1] - 2026-12-04

### Fixed
- The 13.0.0 tag failed CI: Rust 1.100's clippy (the CI toolchain) denies a range loop in `copy_selection` that 1.98's clippy accepts. No behavior change.

## [13.0.0] - 2026-12-04

A performance and correctness release. No public item was removed and no signature changed; it is a major release because several behaviors that hosts can observe changed (listed under **Changed**). Measured on the included benchmark suite (`cargo bench -p sqlly-datatable`) with 200,000 rows: a regex column filter went from 14.5 s to 3.7 ms, a "contains" filter re-filter from 17.6 ms to 0.87 ms, sorting a text column from 17.4 ms to 5.2 ms, grid-wide search from 371 ms to 48 ms, and appending 1,000 rows from 32.6 µs to 4.1 µs. A 200,000-row grid holds 41.8 MB instead of 94.7 MB.

### Added
- `filter::CompiledFilter` and `filter::FilterScratch`: a column filter prepared once (regex compiled, operand lower-cased) for evaluation over many cells. `cell_passes_filter` keeps working for one-off checks.
- `format::format_cell_into`, which formats into a caller-owned buffer, so a scan over many cells allocates nothing per cell.
- `chart::model::format_tick_step` and `AxisScale::tick_label`, which keep enough decimals for neighboring ticks to stay distinct; `HistogramBins::bin_width`.
- `PivotState::recompute_in_background` and `BACKGROUND_PIVOT_MIN_ROWS`: interactive pivot changes on sources over 50,000 rows run on the background executor with the usual progress label. `PivotState::recompute` and `set_source` stay synchronous, so a host that reads the result right away still sees it. The chart tab does the same for its own controls and while on screen; `ChartState::new`, `set_source` and `set_config` stay synchronous.
- A criterion benchmark suite (`benches/grid.rs`) and regression tests for every fix below.

### Changed
- **Painting.** The grid canvas now builds each frame in prepaint straight from the grid's rows, visiting only the visible rows and columns. Finished cell text (formatted, labeled, styled, shaped) is kept across frames and rebuilt only when the value, column width, or a shared input (theme, font, formats, conditional rules, translator) changes, so a steady scroll formats and shapes nothing.
- **Memory.** Rows are stored once. The second full copy the grid kept for paint is gone; the pivot and chart tabs share one snapshot, built when they first need it and dropped when the rows change. Cells are 24 bytes instead of 32 (`ExactDecimal` is now a single pointer). Ungrouped grids no longer store a per-row display mapping.
- **Streaming appends** no longer copy existing rows, scan only the new rows for an active search, and fold only the new values into conditional-format statistics.
- **Filtering and search** compile each filter once, format each cell into one reused buffer, and split large scans across CPU cores (on wasm they run on one thread). Re-applying an unchanged filter does nothing. On grids of 50,000 rows or more, a typed filter operand applies once typing pauses for 150 ms; Enter, Escape, and closing the panel apply it at once. Typing in the filter panel's value search no longer re-filters the grid.
- **Pivot.** The engine formats each distinct value once and does one hash lookup per row, about 6× faster (500,000 rows, two row fields and one column field: 243 ms → 40 ms for a decimal sum); results are identical to before. Subtotal, grand-total, and flat-row toggles only re-flatten. The pivot repaints only when hover, selection, or scroll actually changed, caches cell text across frames, and right-clicking without a host menu provider no longer scans the source to fill `PivotCellContext::source_row_indices` (it is empty in that case).
- **Chart.** The paint model is cached instead of copied twice per frame; column classification runs once per source instead of on every sidebar render; an equal config, the click-to-navigate toggle, or switching among bar, line, area, pie, and donut over the same data no longer re-extracts; extraction allocates nothing per row and stops reading once the result cannot change (1,000,000 rows, bars in source order: 27 ms → 0.24 ms). Canvas, SVG export, and hit testing share one layout. Category ascending order compares raw values (9 before 10, dates chronologically). Date categories use the date format. Line downsampling keeps every series' extremes. For histograms, `ChartState::data` returns the bins.
- **Search** covers only the displayed columns, in on-screen order.
- `TruncationBehavior::Wrap` keeps the whole text (the cell clips what does not fit) instead of acting like `CutOff`.
- Date patterns accept `%%` for a literal percent sign and are expanded in one pass.
- Text conditional-formatting operands are stored lower-cased in `ResolvedConditionals`.
- Background timers (edge scroll, scroll physics, header tooltip) hold weak handles, so a closed grid is freed immediately. The header tooltip waits exactly the remaining dwell instead of polling.
- `grid/state.rs` and `grid/widget.rs` are split into focused submodules; public paths are unchanged.
- The unused `smol` dependency is removed.

### Fixed
- Clicking "Copy SVG" or "Save SVG" in the chart sidebar panicked. The SVG file is now written off the UI thread.
- Scrolling a cell into view (search, keyboard navigation) ignored column order, hidden columns, and frozen columns, so a reordered column was never scrolled to.
- Decimals beyond 2^53 painted digits that were never in the data (`12345678901234500000` showed as `12345678901234499584`).
- Sorting pivot rows by a column could sort by a different column, or silently stop, after any recompute; the sort now follows its column or clears.
- The grid quit the host application on Cmd-Q. Application shortcuts are left to the host (the sample app binds its own).
- Chart axis ticks closer together than 0.001 of their unit printed identical labels (every tick from 1,000,000 to 1,000,400 read "1M").
- Filter dates such as 2024-02-31 were accepted; extreme timestamps or time-zone offsets could overflow.
- Title case collapsed runs of whitespace; an empty replacement rule inserted its replacement between every character.
- A cancelled background chart extraction could still be applied after it finished.
- Pie and donut charts with every slice hidden drew nothing instead of explaining why; histograms reported a truncation note; SVG export kept control characters XML cannot hold; public `HistogramBins` with inconsistent fields could panic.

## [12.0.0] - 2026-11-25

### Changed
- **GPUI Kit 0.11.** The grid now builds against `gpui-pre` 0.3.14 and `gpui-component` / `gpui-kit-assets` 0.11.0 (from 0.3.11 and 0.9.0). No grid API changed, but hosts must move to the same `gpui-pre` and `gpui-component` versions, since `gpui-component` pins `gpui-pre` exactly. Other dependencies were refreshed to their latest compatible releases.

## [11.2.0] - 2026-11-19

### Added
- **Embed a grid, pivot, or chart with no chrome.** Everything below defaults to today's behavior, so existing builders and setters work unchanged.
- **Hidden control panels.** `SidebarMode` (`Expanded`, `Collapsed`, `Hidden`) sets how the pivot and chart tabs show their control panel, through `SqllyDataTableBuilder::pivot_sidebar_mode` / `chart_sidebar_mode` and `SqllyDataTable::pivot_sidebar_mode` / `set_pivot_sidebar_mode` (and the chart equivalents). `Hidden` draws no panel, rail, or collapse strip, so the canvas takes the full width, and no click brings the panel back until the host changes the mode. The `*_sidebar_collapsed` APIs still work: setting `true`/`false` means `Collapsed`/`Expanded` (and brings back a hidden panel), and the getters report `Hidden` as collapsed. With the pivot panel hidden, the pivot's "Drag fields into Rows, Columns, and Values" prompt is not painted, since it points at the panel.
- **Choosing which views exist.** `available_tabs(&[GridTab])` on the builder and `set_available_tabs(Option<&[GridTab]>, cx)` at runtime offer only the listed views; `available_tabs()` and `is_tab_available(tab)` read the result. Views left out get no tab and cannot be activated, `set_active_tab` included. The widget opens on the first offered view (Grid, Pivot, Chart order), so `&[GridTab::Chart]` opens straight onto the chart, and it moves off a view the host takes away.
- **Hiding the tab bar.** `tab_bar(bool)` (alias `show_tab_bar`) on the builder and `tab_bar_visible` / `set_tab_bar_visible` at runtime.
- **Locking the view.** `tab_switching(bool)` on the builder and `tab_switching` / `set_tab_switching(bool, cx)` at runtime. Off, the user cannot change the active view: tab clicks do nothing, and the routes that jump to the Grid tab are redirected. A pivot drill (double-click or "Show source rows in Grid") and a chart mark click go to the host's `set_row_source_drill_handler` as a `RowSourceDrill`, over in-memory rows as well as a row source, and do nothing without a handler; the menu item is then removed and the marks stop showing a pointer. The same routing applies whenever the Grid view is not offered. The host still switches with `set_active_tab`. There are no keyboard shortcuts or context-menu items that change the view or open a control panel, and none are added.
- **Embedded views follow their data.** Outside the stock layout (a custom tab list, no tab bar, or switching off) the active pivot or chart picks up appended or replaced grid rows on render, because the user may have no tab click that would re-read them.
- **Locked views without a grid to fall back to.** When the Grid view is not offered, `set_pivot_locked(true, status)` / `set_chart_locked` keep the locked view on screen, float `status` over it (the tab bar may be hidden), and stop it following the grid's rows until it is unlocked. `show_row_source_drill` records its banner without switching to an unavailable Grid view.
- **Decorative chrome toggles.** `GridChrome` (`full()`, the default, and `none()`, with `with_chart_legend` / `with_empty_state`) sets through `SqllyDataTableBuilder::chrome` and `SqllyDataTable::chrome` / `set_chrome(chrome, cx)` whether the chart's legend strip (swatches and the "by <label>" tag) and the empty-state hints (the grid's `empty_text`, the pivot's two empty prompts, the chart's "No rows to chart"-style messages) are drawn. Notes that say the data on screen is partial, capped, summarized, filtered, or stale have no switch: the chart's "Showing …" note, "Pivoting… / Charting… N%" progress, scan failures, the drill banner, and a locked view's status always draw.
- `ChartState::bounds` (where the chart canvas last painted) and `ChartState::marks_clickable`.
- The sample app's `--embedded <grid|pivot|chart>` argument (or `SQLLY_SAMPLE_EMBED`) shows one view with no tab bar, no switching, hidden panels, and `GridChrome::none()`.

## [11.1.0] - 2026-11-12

### Added
- **Row sources that load asynchronously.** `RowSource::ready` (default `None`) returns a future the Pivot and Chart tabs await on the background executor before each scan, for hosts that can only fetch their rows asynchronously, such as a browser keeping a large result in a worker's storage. The progress label shows while it runs, a newer layout still cancels the older scan, and an error fails the scan with the usual "couldn't read" message. `RowSourceReady` names the future's type.

## [11.0.0] - 2026-11-11

### Added
- **Pivot and chart over results too large for memory.** A host whose grid is in windowed-row mode can hand the complete result to `SqllyDataTable::set_row_source` as a `RowSource` (row count plus a start-to-finish scan). The Pivot and Chart tabs then read every row on the background executor each time their layout changes, keeping only running totals, so memory stays flat however many rows there are. The previous result stays on screen with a "Pivoting… / Charting… N% of M rows" label while a scan runs, a newer layout cancels the older scan, and a source that fails to read shows a message instead of a partial pivot. The pivot's Filters checklist uses values collected during the scan (up to 10,000 per field). Because the grid then holds only a window of the rows, drill-through goes to the host: with `set_row_source_drill_handler`, double-clicking a pivot cell (or "Show source rows"), clicking an aggregated chart mark, or clicking a histogram bin hands the host a `RowSourceDrill`, a banner label plus a row test that reproduces the pivot's or chart's grouping exactly (formatted labels, blank groups, Filters-zone choices, bin ranges). The host filters its own copy of the rows and shows them under the usual drill banner with `show_row_source_drill`, whose Clear calls back into the host. Clicking a per-row chart mark (no aggregation, including downsampled lines) selects and reveals its row in the windowed grid. Without a handler, pivot drills over a source do nothing. `PivotBuilder` exposes the pivot engine one row at a time, and `ChartState::data` returns the extracted chart data.
- **Line, area, and scatter charts keep their shape.** With no aggregation, source order, and more rows than the category limit, these charts now split the rows into consecutive buckets and draw each bucket's minimum and maximum, so spikes and dips survive; the "Showing …" note says how many rows the points summarize. Bar, pie, and donut charts still show the first rows.

### Changed
- **Charts use every row.** The chart no longer stops at the first 10,000 rows; `MAX_SOURCE_ROWS` now only bounds the rows used to decide which columns are numeric and which label the categories. Each ordering keeps bounded state while rows stream by: aggregated categories in source or label order keep only the drawn categories, ordering aggregated categories by value tracks up to 100,000 distinct categories (with a note when more exist), and per-row charts keep only the best rows.
- **Histograms are computed once per change, not on every paint,** and bin every row.
- `ChartData` drops `source_truncated` and gains `categories_capped` and `downsampled_rows`, which is why this is a major release. The `datatable.chart.truncation.first_source_rows` message is replaced by `first_distinct_categories` and `downsampled_shape`; `datatable.pivot.scan.progress`, `datatable.pivot.scan.failed`, `datatable.chart.scan.progress`, and `datatable.chart.scan.failed` are new.

## [10.1.0] - 2026-11-08

### Added
- **Paced scroll repaints.** `GridConfig::scroll_repaint_interval` sets a minimum interval between repaints driven by wheel and trackpad scrolling (and by the glide/bounce physics loop); `None`, the default, repaints at the display's refresh rate. A host can set it to one sixtieth of a second to roughly halve what a scroll costs on 120 Hz displays. Scroll input is still applied per event, so the grid always lands on the latest position; only the paint waits.

### Changed
- **Scrolling costs less CPU.** Three changes to the grid painter, measured on a 40,000-row result with a 2,500-character text column: a cell's text is cut to the prefix that can fit its column before it is scanned, hashed or shaped, so a cell holding a document costs the same as a short one; each cell's shaped line is kept across frames and validated by a fingerprint of its text, color, face, size, width and syntax spans, so a steady scroll shapes only the rows entering the viewport (`grid::shape_cache`); and plain pointer motion over an unchanged hover target no longer requests a repaint. Together with host-side changes this took a continuous scroll in SQLLY from about 35% of a core to about 24%.

## [10.0.0] - 2026-11-08

### Changed
- **Moves to gpui-pre 0.3.11 and gpui-component / gpui-kit-assets 0.9.0.** gpui-component 0.9 pins `gpui-pre = "=0.3.11"`, so hosts must move their whole gpui graph to the same versions, which is why this is a major release. No API change in this crate.
- Scroll handling uses gpui's renamed `ScrollEvent` / `on_scroll` (formerly `ScrollWheelEvent` / `on_scroll_wheel`).

## [9.1.0] - 2026-10-28

### Added
- **Colored text runs in cells.** `GridConfig::cell_text_styler` takes a host `CellTextStyler` (wrapped in `CellStyler`) that returns `TextSpan`s (byte range + color) for a cell's display text, for syntax coloring JSON, XML and the like. The grid asks once per column whether it is styled, hands the styler only the visible prefix of each cell (column width plus a few characters, never more than 4096), and caches spans per cell until that prefix changes, so huge values and fast scrolling cost no re-tokenizing. Truncated cells keep their colors up to the ellipsis. A conditional-formatting text color wins over the spans, and NULL placeholders are never styled. `text_style::visible_prefix`, `normalize_spans` and `color_runs` are public for hosts that want the same bounding and run splitting.

### Fixed
- **Cells with line breaks no longer crash debug builds.** Text holding `\n`, `\r\n` or `\r` tripped the text shaper's single-line assertion in debug builds and was shaped wrong in release. Grid cells, pivot labels and chart labels now paint such text on one line with a `⏎` marker at each break (`grid::paint::single_line`); copy, export and editing still see the real line breaks.

### Changed
- `GridConfig` gains a field; hosts that build it with a struct literal and no `..GridConfig::default()` must add `cell_text_styler: None`.

## [9.0.0] - 2026-10-25

### Added
- **Host-controlled localization.** Grid, chart, and pivot text now uses stable contextual translation keys with named-placeholder formatting, English fallback, and a host-installed translator for localized labels, menus, statuses, errors, totals, exports, and accessibility text.

### Changed
- Several public text-returning APIs now return owned `String` values so hosts can supply translations at runtime.

## [8.4.0] - 2026-10-23

### Added
- **Exact decimals.** `CellValue::ExactDecimal(ExactDecimal)` holds a decimal whose digits would not survive `f64`: more than 15 significant digits, or an integer past `i64` such as a `numeric(38,0)` key. It paints its own digits in number columns (rounded half away from zero to the column's decimals, with the configured grouping, decimal character, and negative style) and shows its canonical digits elsewhere. It sorts exactly against other exact decimals and integers, and by its nearest `f64` against `Decimal`. Filters, conditional formatting, pivot Sum/Avg, and charts read that nearest `f64`; pivot Min/Max return the exact cell.
- `CellValue::from_decimal_text(&str)` turns a database's decimal text into `Integer` when it fits `i64`, `Decimal` when `f64` keeps every digit, and `ExactDecimal` otherwise; anything that is not a plain decimal (exponents included) returns `None`.
- `CellValue::as_f64()` is the numeric reading of `Integer`, `Decimal`, and `ExactDecimal` cells.
- `ExactDecimal::parse`, `as_str`, `to_f64`, `is_negative`, `fits_f64`, `cmp_exact`, `rounded_magnitude`, and `format::format_exact_decimal` for hosts that render or compare these values themselves.

### Changed
- `CellValue` gains a variant, so a host that matches it exhaustively must add an `ExactDecimal` arm.

## [8.3.0] - 2026-10-23

### Added
- **Formula-reference highlights.** `GridState::set_reference_highlights(ReferenceHighlights { cells, columns })` outlines cells (keyed by source row and column) and tints whole columns in caller-chosen colors, the way a spreadsheet shows the inputs of a formula being edited. Each outlined cell gets a 2 px border and a faint fill in its color, drawn over selection, conditional fills, and find highlights; a tinted column gets a faint wash and a colored header underline. Pass `ReferenceHighlights::default()` to clear. Nothing is painted, and nothing costs anything, while it is empty.
- `SqllyDataTable::sync_pivot_source` is now public. The grid pushes its rows into the pivot on render; hosts that read the pivot of a grid whose Pivot tab was never shown (for an export, say) call it first.

## [8.2.0] - 2026-10-22

### Added
- **Submenus in the grid's context menu.** `ContextMenuItem::Submenu { label, items }` (and the `ContextMenuItem::submenu(label, items)` constructor) puts a row marked `▸` in a provider's menu that opens a nested menu beside it, to any depth. The child lines its first row up with the parent row, opens to the right, and flips to the left of its parent or moves up when it would run past the window edge.
- Pointer: hovering a submenu row opens it at once when nothing else is open; with another submenu open, switching or closing waits 200 ms so the pointer can cross sibling rows on its way into the open child without it collapsing. Clicking a submenu row opens it. A press outside every open level closes the menu.
- Keyboard: Up/Down move through the deepest open level (skipping separators, wrapping), Right or Enter opens a submenu with its first row highlighted, Enter runs an action, Left closes the deepest submenu, and Escape closes the deepest submenu or, with none open, the menu.
- An item chosen inside a submenu dispatches exactly like a top-level one (`ContextMenuProvider::on_action` for custom items, the built-in handler for `BuiltIn`), so hosts only build `Submenu` items.

### Changed
- Provider menus are now tidied before they are shown: a submenu left with nothing to choose is dropped, and separators never lead, trail, or sit next to each other, at every level. Hosts that already collapsed separators see no difference.
- `ContextMenuItem` gains a variant, so a host that matches it exhaustively must add a `Submenu` arm. `ContextMenu` gains the public `open` and `hover_gen` fields; code that builds it with a struct literal must set them (the `standard` and `custom` constructors do).

## [8.1.0] - 2026-10-21

### Changed
- **Cut-off cells and headers end in an ellipsis.** When a value or column header is wider than its column, the painted text is now trimmed to leave room for a trailing `…` so a cut-off cell always reads as cut off, instead of stopping on a character boundary with nothing to show for it. The ellipsis is measured in the cell's own font and run, so right- and center-aligned text still lands correctly; when the column is too narrow even for the mark, the text is cut as before.

## [8.0.0] - 2026-10-14

### Changed
- **Moved to GPUI Kit 0.7.** The toolkit line moves from `gpui-component` 0.6.4 / `gpui-pre` 0.3.5 / `gpui-kit-assets` 0.6.4 to `gpui-component` 0.7.3 / `gpui-pre` 0.3.9 / `gpui-kit-assets` 0.7.3. No grid, pivot, chart, or theming API changed and the crate's source needed no edits; the major bump is because consumers must link the same graph. `gpui-component` 0.7.x pins `gpui-pre` with an exact `=0.3.x`, so hosts must declare `gpui = { package = "gpui-pre", version = "0.3.9" }` and `gpui-component = "0.7.3"` (and `gpui-pre-platform` 0.3.9 where they use it) to share one gpui with this crate.
- Hosts upgrading to `gpui-component` 0.7 should note that its `Root` now renders the sheet, dialog, and notification layers itself (the 0.6 `Root::render_*_layer` helpers are gone), and that `DatePickerEvent::Change` now carries a date-time. Neither affects this crate.
- The sample app's `gpui-pre-platform` requirement moves to 0.3.9 to match.

## [7.0.0] - 2026-10-07

### Added — Number grouping/decimal characters and metric reduction
- `NumberFormat::thousands_char` (default `,`) and `NumberFormat::decimal_char` (default `.`) choose the characters numbers are grouped and split with, so hosts can render `1.234.567,89`, `1 234 567,89`, or `1'234'567.89`.
- `NumberFormat::metric: Option<MetricReduction>` abbreviates large magnitudes to K / M / G / T / P (`1.50K`, `2.34M`). `MetricReduction` carries the threshold (the smallest magnitude reduced; units are always powers of 1000), the fraction digits, the whole-unit step-up ratio, and five `MetricLabel` suffixes. Display only: sorting and numeric filters keep using the exact cell value.
- `MetricLabel` stores a short suffix inline so `NumberFormat` stays `Copy`.

### Changed
- `NumberFormat` gains three public fields. Code that builds it with `..NumberFormat::default()` is unaffected; an exhaustive struct literal must add the new fields, so this is a breaking change for such callers.

## [6.1.0] - 2026-09-29

### Added — Host-selectable font family
- `set_grid_font_family(Some(family))` makes every grid, pivot, chart, and
  status bar paint with that family instead of the platform monospace;
  `None` restores the default. Process-global like the tooltip delay; the
  platform monospace faces stay on as fallbacks. `grid_font_family()` reads
  it back. Hosts that change it should re-seed `GridState::char_width` for
  the new face and notify live tables.

## [6.0.0] - 2026-09-19

### Changed
- **Migrated to GPUI Kit (registry-only dependencies).** The toolkit line
  moved from the git-patched gpui 0.2.2 / gpui-component 0.5.2 pins to the
  crates.io releases of the reorganized distribution: `gpui-component` 0.6.4
  plus `gpui-pre` 0.3.5 — the registry publication of the current gpui API,
  consumed under the name `gpui` via a package rename. Icon SVGs now come
  from `gpui-kit-assets` (re-exported as `sqlly_datatable::gpui_kit_assets`)
  instead of the retired `gpui-component-assets`. This is the breaking
  change: consumers must link the same `gpui-pre`-based graph (declare
  `gpui = { package = "gpui-pre", version = "0.3" }` and `gpui-component =
  "0.6"`); a crate still on registry `gpui` 0.2 or the zed/longbridge git
  patches will not unify. The `[patch.crates-io]` section is gone — every
  dependency resolves from the registry, which also restores `cargo package`
  / `cargo publish` for this crate. No grid API or behavior changes; all 339
  tests pass unchanged.
- The sample's platform facade moved from the zed git `gpui_platform` shim to
  the registry `gpui-pre-platform` 0.3.5 (same `application()` entry point,
  same x11/wayland/font-kit/runtime_shaders features).

## [5.6.0] - 2026-09-18

### Added — Per-column header tooltips
- Hosts set `ColumnOverride::header_tooltip`; the grid tracks how long the
  pointer rests on a header, waits out the process-wide tooltip delay, and
  shows the text as a deferred anchored card under the header. Used by the
  app to show a result column's source-column provenance.

## [5.5.1] - 2026-09-10

### Changed — Row action gutter spacing
- Widened the gap between the View and Edit icons from 2px to 6px and reclaimed 4px of the blank space between Edit and the row number, so the icon pair reads as two distinct targets while the gutter stays the same overall width and the data columns don't shift right.

## [5.5.0] - 2026-09-10

### Added — Host control over tooltip timing and context-menu visibility
- `set_tooltip_show_delay(Duration)` / `tooltip_show_delay()` set how long the pointer must rest before the table's own hover chips (truncated pivot chips, the sidebar's save button) appear. Defaults to gpui's 500ms, so hosts that never call it see no change; hosts with their own dwell time can now make the table agree with the rest of their UI.
- `SqllyDataTableBuilder::context_menu_visibility(handler)` reports `true` when the grid's right-click menu appears and `false` when it goes away, however it was dismissed. The widget watches the menu once per frame and reports edges rather than announcing from each of the dozen places that clear it, so no dismissal path can forget to report and a host's suppression can never be left stuck on. Hosts use it to stand down tooltips and hover cards that would otherwise paint on top of the menu.

## [5.4.0] - 2026-09-08

### Added — Row-header View/Edit action icons
- Always-visible **View** (eye) and **Edit** (pencil) icons in the row-number gutter, enabled via `SqllyDataTableBuilder::row_actions(edit_enabled, handler)`. Left-clicking an icon invokes `handler(RowAction, source_row_index, &mut Window, &mut App)`; the source index matches what the row-header context menu reports, so it stays correct under sort, filter, grouping, and windowed rows. Clicking elsewhere in the gutter still selects the row.
- The **Edit** icon is painted (and hit-tested) only when `edit_enabled` is true, so hosts can hide it for non-editable result sets while keeping View available everywhere.
- Icons are drawn as vector paths (like the filter funnel and sort caret), muted at rest and accented on hover — no font glyphs, so they render identically on every platform including the web build. The gutter widens automatically to fit the icons alongside the row number.
- New public `RowAction { View, Edit }` enum; new `HitResult::RowHeaderView` / `RowHeaderEdit` variants.

## [5.3.0] - 2026-09-07

### Added — Chart tab (result-set charting beside Grid and Pivot)
- A dedicated **Chart** tab on the table, enabled via `SqllyDataTableBuilder::chart(config)` or `SqllyDataTable::enable_chart`, rendering bar / line / area / scatter / histogram / pie / donut views of the grid's own rows with a pivot-style collapsible controls sidebar (type, category, values, aggregate, order, limit, export).
- **External configuration.** `ChartConfig` is plain data read back verbatim from `chart_state()`; `chart_save_config(handler)` renders a save button so hosts can persist and re-supply configurations, mirroring the pivot's contract.
- **Click-to-navigate.** Clicking a bar, point, or slice selects and reveals the exact source rows behind it on the Grid tab. A checkbox in the sidebar's Behavior section (and `ChartConfig::navigate_on_click`) turns this off.
- **SVG export.** `Copy SVG` and `Save SVG…` from the sidebar; `sqlly_datatable::chart_svg` is re-exported for programmatic export at a standard 960×540 document size.
- **Legend and truncation strip.** A clickable legend above the plot toggles per-series (or per-slice) visibility — hidden entries render dimmed and struck — alongside a "by <column>" tag and a "Showing …" note whenever the category, series, or source-row caps trimmed the data. In the sidebar's Values list, auto-selected numeric columns render checked so auto mode never reads as "nothing selected"; toggling materializes the explicit selection.
- Lockable like the pivot: `set_chart_locked(locked, status)` keeps the tab visible but rejects activation while a host is still loading rows; the sidebar position, collapse, and width are all builder- and runtime-configurable.

## [5.2.0] - 2026-08-29

### Added — Frozen leading columns, hide/reorder, row backgrounds
- `GridState::set_frozen_columns` / `frozen_columns()` pin the first N display columns; the header menu offers Freeze Columns Up to Here and Unfreeze Columns. Frozen columns ignore horizontal scroll and keep a 1px freeze boundary.
- `set_column_order`, `column_order`, `hide_column`, `show_all_columns`, and `hidden_columns` control display order. Selection, copy, filter, and sort stay on source indices. Header menu: Hide Column, Show All Columns, Move Column Left/Right.
- `set_row_backgrounds` paints an optional per-source-row fill after the zebra stripe and skips it on a selected cell.

## [5.1.1] - 2026-08-29

### Fixed
- **Overscroll jitter.** Three causes, all in the scroll physics:
  - macOS delivers a *decaying momentum tail* as `Moved` events after the
    gesture's `Ended`; every tail delta at the edge re-pumped the spring
    velocity while the spring fought back, which read as jitter. Each
    momentum stream now spends its edge collision exactly once: the first
    delta to cross the edge kicks the spring with the content's impact
    velocity, and the rest of the tail is swallowed (per axis). A bounce
    already in flight (flick-release with the rubber held) absorbs the tail
    without any kick, so the return is strictly monotonic.
  - The first spring/glide frame integrated the stale clock gap since the
    *previous* physics episode (up to the 50 ms clamp), so a bounce began
    with a visible jump. The step clock now resets when an episode starts.
  - The 250 ms gesture watchdog released the pull under fingers *resting*
    on the trackpad (rests deliver no events), making the spring fight the
    finger. The watchdog is now 1.2 s — resting holds survive — and a
    precise `Moved` arriving after a >100 ms silence re-enters position
    control (momentum streams never pause that long), so a resumed finger
    is never misread as momentum.
  - Additionally, the physics timer loop only repaints when something
    visibly moved; a held pull no longer repaints the full canvas at 60 Hz
    (frame churn on large grids read as stutter).
- **Displayed overscroll is now capped at 150 px** (previously 45% of the
  viewport, which on a tall grid let the surface travel hundreds of px).
  The rubber limit clamps to at most 150 px — asymptotic, so the shift
  stays strictly below it — and the raw pull caps at 3× the limit so a
  reversed gesture retracts visibly instead of unwinding dead pixels.

## [5.1.0] - 2026-08-29

### Added
- **macOS-style scroll feel** on both the flat grid and the pivot (new
  `grid::scroll_physics` module, shared by both surfaces):
  - *Rubber-band overscroll*: a trackpad gesture that runs past the
    scrollable range pulls the whole painted surface — headers included —
    with Apple's asymptotic resistance curve, revealing the plain
    background past the edge. Scrollbars and the focus ring stay pinned.
  - *Bounce-back*: releasing the gesture returns the pull to rest on a
    critically damped spring; a momentum fling into an edge (macOS delivers
    momentum deltas after the gesture's `Ended`) converts into a spring
    impulse, so it dips into overscroll and springs back instead of
    dead-stopping. A watchdog treats a gesture silent for 250 ms as
    released, so a lost `Ended` can never freeze a pull on screen.
  - *Smooth wheel scrolling*: discrete mouse-wheel ticks glide to their
    accumulated target with an exponential ease-out instead of jumping
    (macOS supplies wheel acceleration at the OS level; ticks landing
    mid-glide accumulate into one target). Click wheels hard-clamp — they
    do not rubber-band, matching platform behavior.
  Axes only overscroll when actually scrollable (`NSScrollView`'s default
  bounce rule), and everything is gated on `GridConfig::animations` /
  `PivotState::animations` — with animations off, scrolling is exactly the
  previous instant, hard-clamped behavior. Direct scroll writes (scrollbar
  thumb drags, keyboard navigation, `PivotState::apply_scroll_delta`)
  cancel any in-flight glide or bounce.

## [5.0.0] - 2026-08-29

### Changed
- **Dependency floor moved to gpui-component `main`** (rev `6761b4ec`, past
  the 0.5.2 registry release) and gpui to the zed rev gpui-component's own
  lockfile is tested against (`f66ed399`). This is the breaking change: the
  crate now calls `ResizableState::resize_panel`, which does not exist in
  earlier gpui-component revisions, so consumers pinning older revs (e.g.
  the SQLLY client workspace lockfile) must move to at least these revs.
- `SqllyDataTable::set_pivot_sidebar_width` now applies programmatic widths
  through gpui-component's public `ResizableState::resize_panel` (clamping
  and redistributing exactly like a drag, and notifying `on_resize`
  subscribers) instead of dropping and re-seeding the split state — the
  private-API workaround the code carried since gpui-component 0.5.1.
- Upstream gpui-component `ThemeColor` dropped the `accordion_hover` token;
  the grid never read it, so `GridTheme::from_component_colors` is
  unaffected.

## [4.2.0] - 2026-08-25

### Added
- **Conditional formatting** (`GridConfig::conditional_rules`, new
  `conditional` module). Each `ConditionalRule` targets a column by name
  (case-insensitive) and carries one of three `ConditionalKind`s:
  - `Rule { condition, style }` — per-cell foreground/background/bold when
    a `ConditionalCondition` matches (`IsNull`, `IsNotNull`,
    `GreaterThan`, `LessThan`, inclusive `Between`, case-insensitive
    `EqualsText` / `ContainsText`). The first matching rule per column
    wins.
  - `ColorScale { min, max }` — numeric columns paint each cell's
    background lerped between two colors by where the value sits in the
    column's actual min/max (all-equal columns paint the midpoint).
  - `DataBar { color }` — numeric columns paint a proportional,
    slightly-inset bar behind the text (all-equal columns paint full
    bars).
  Colors are declared as the new serde-friendly `RgbaColor`; all rule
  types serialize with serde so hosts can persist rule sets. Rules
  resolve once per data/config change (`ResolvedConditionals`, including
  the per-column numeric statistics — recomputed on `append_rows` and
  `set_row_window` paging), so paint does one cheap `evaluate` per
  visible cell and skips the feature entirely behind a single check when
  no rules are configured. Only typed numeric cells (`Integer` / finite
  `Decimal`) participate in numeric conditions, scales, and bars —
  numeric-looking text is never parsed. Backgrounds and bars layer like
  the zebra stripe: the selection highlight replaces them, while a rule's
  foreground/bold stays applied so emphasis survives selection.

### Changed
- `GridConfig` no longer derives `Eq` (still `PartialEq`): the new
  conditional rules carry `f64` operands and `f32` colors.
- The crate now depends on `serde` (derive) unconditionally.

## [4.1.2] - 2026-08-25

### Fixed
- **The last column can now be resized.** The header hit test skipped the
  final column's right edge, so its border never offered the drag-resize
  handle every other column had. Covered by a GPUI event-dispatch
  regression test.

### Changed
- The repo builds and tests standalone again. The 4.1.1 git-API port only
  compiled inside the SQLLY workspace (whose `[patch.crates-io]` supplies
  the zed git gpui); that patch table now lives in this workspace root
  too, pinned by `Cargo.lock` to the same revisions. The sample app boots
  via `gpui_platform::application()` (the zed git facade), matching how
  downstream consumers build.
- The six unit tests formerly `#[ignore]`d ("requires the OS main
  thread") now run: `TestAppContext::single()` replaces the removed
  `Application::headless()` and needs no main thread. Two stale
  assertions in the never-executed tests were corrected.

## [4.1.1] - 2026-07-18

### Changed
- **Ported to the zed git gpui API** (`Corner` → `Anchor`,
  `focus(window, cx)`, `ShapedLine::paint` with `TextAlign`, infallible
  async `cx.update`), so consumers pinning gpui/gpui-component to the git
  sources resolve a single compatible gpui in the graph. A crates.io
  release stays blocked until a registry gpui ships this API — consume
  this version by git tag.

## [4.1.0] - 2026-07-17

### Changed
- **Back on crates.io.** The workspace now depends on the registry releases
  of the UI stack — `gpui = "0.2"` (0.2.2) and `gpui-component = "0.5"` /
  `gpui-component-assets = "0.5"` — instead of the zed/longbridge git
  branches the 4.0.x migration pinned. crates.io rejects git dependencies,
  which is why 4.0.x could not be published; with compatible registry
  releases now available, `cargo package` works again and the CI publish job
  (tag-triggered) is restored.
- Binaries bootstrap via plain `gpui::Application::new()` again — the
  registry `gpui` bundles the OS windowing backends, so the zed-main-only
  `gpui_platform` shim dependency is gone.
- Code adjusted for the small API deltas between the git pins and the
  registry releases (gpui 0.2.2 / gpui-component 0.5.1); no behavior or
  public-API changes intended.

### Removed
- The experimental **web (wasm) build of the sample app** introduced in
  4.0.0 (`build-wasm.sh`, the `web::run` entry point, and the CI `web-app`
  artifact). It required gpui's web backend, which exists only on zed's git
  `main` — reinstate from git history when a gpui registry release ships the
  web backend.

## [4.0.1] - 2026-07-17

### Changed
- Version bump only, re-tagging `master` after the gpui-component migration
  merge; no functional changes.

## [4.0.0] - 2026-07-17

### Changed
- **Breaking:** migrated the UI toolkit dependency from `gpui-ui-kit` to
  [`gpui-component`](https://github.com/longbridge/gpui-component), and moved
  `gpui` from the crates.io `0.2` release to Zed's git `main` (which
  `gpui-component` tracks). Both are now consumed as git dependencies; the
  minimum Rust version is 1.96.
- **Breaking:** hosts must call `sqlly_datatable::init(cx)` once at startup
  (or call `gpui_component::init` themselves). It installs the global
  `gpui_component::Theme` read by the embedded toolkit widgets.
- **Breaking:** binaries now bootstrap via `gpui_platform::application()`
  (Zed's `main` removed `gpui::Application::new()`); see the sample app.
- The pivot sidebar split is now a `gpui-component` resizable panel group.
  Drag-to-resize is handled by the library's resize handle (the old
  hand-rolled drag tracking is gone); the sidebar collapses via a dedicated
  click strip on its inner edge (previously double-click on the divider), and
  the collapsed state keeps the labelled expand rail. `set_pivot_sidebar_*`
  APIs are unchanged.

### Added
- `gpui-component` theme bridge: `GridTheme::from_component_theme` /
  `GridTheme::from_component_colors` derive a `GridTheme` from a
  `gpui_component::Theme`, and `GridThemePair::component()` is a ready-made
  light/dark family built from the toolkit's default palettes. The sample
  app's switcher gained a third "Component" choice demonstrating it.
- `pub use gpui_component;` re-export, so hosts can target the exact toolkit
  version this crate links against.
- **WebAssembly build of the sample app.** `./build-wasm.sh` compiles the
  sample to `wasm32-unknown-unknown` (nightly; gpui's web backend requires
  it), runs `wasm-bindgen`, and packages a self-contained runnable site
  (index.html + JS glue + wasm) into `dist/sqlly-datatable-web-v<version>.zip`.
  CI builds and uploads the zip as a `web-app` artifact. The sample crate is
  now a library (`init_and_open`) with two entry points: the native binary
  and a `wasm-bindgen` `web::run` export using gpui's `run_embedded`.
- New sample dataset: six months (2026-01-01 → 2026-06-30) of the general
  ledger of a fictitious US burger chain — 60,000 records across 3 regions ×
  10 locations, 500 staff, cost centers, menu/supply items, and payment
  methods. Sales rows carry receipt number
  (`{region:4}{location:4}{yyyyMMdd}{seq:08}`, sequential per location per
  day), tax / sub-total / coupon / total, and a customer id; purchase rows
  carry vendor / invoice / purchase order; payroll rows only an amount.
  After the ledger, six literal marker columns (`extra`, `columns`, `to`,
  `show`, `horizontal`, `virturalizion` — header repeated as every value)
  precede 100 randomized columns cycling datetime / text / decimal /
  integer / boolean, exercising horizontal virtualization at 124 columns.
- **Pivot row-label resize.** The right edge of the pivot's row-label area
  drags to resize it (new `PivotHitResult::RowHeaderBorder`,
  `PivotState::set_row_header_width` / `row_header_area_width`,
  `MIN_PIVOT_ROW_HEADER_WIDTH`).
- **Drill-through banner.** When a pivot drill-through filters the flat
  grid, the Grid tab shows a banner naming the applied per-column filters
  with a one-click "Clear filter" (`SqllyDataTable::drill_filter` /
  `clear_drill_filter`).
- **Lucide icons.** All element-based chrome glyphs (sidebar accordion
  carets, chip remove buttons, the aggregation picker chevron, checkbox
  checkmarks, and the sidebar collapse rail/strip) now render
  `gpui-component`'s lucide SVG icons instead of font glyphs, and the
  canvas-painted pivot group carets and the header filter marker are drawn
  as vector paths. Rationale: the web build's embedded fonts have no
  coverage for ▶ ▼ ✕ ✓ 🔽, which rendered as boxes. Hosts must provide the
  icon SVGs via `Application::with_assets` — re-exported as
  `sqlly_datatable::gpui_component_assets` (embedded natively; fetched from
  `icons/` relative to the site root on the web, which `build-wasm.sh` now
  bundles into the zip).

### Changed (sample app)
- The sample now defaults to the **Component** theme family (the
  `gpui-component` bridge palette); Neutral and Signature remain in the
  switcher.

### Fixed
- Two web-only panics: the grid/pivot painters clamped with an inverted
  range when the first frame has zero-sized bounds, and date formatting
  called `std::time::SystemTime::now()`, which is unimplemented on
  `wasm32-unknown-unknown` (now reads the clock via `web-time` there).
- Web icons: the wasm asset fetcher requests `{endpoint}/assets/icons/*.svg`
  and rejects relative endpoints (reqwest requires absolute URLs on wasm),
  so the pivot sidebar's icons never loaded. `build-wasm.sh` now bundles the
  SVGs under `assets/icons/` and the sample derives an absolute endpoint
  from the page's base URI at runtime.

## [3.1.3] - 2026-07-17

### Added
- A restrained, native **motion layer**, on by default. Transient surfaces —
  context menus, filter panels, popovers, the per-field format dialog, the
  busy scrim, the pivot drag ghost, and sidebar accordion bodies — fade in on
  appear (opacity only, ~110 ms, ease-out) instead of snapping into existence.
  The data surface itself (cells, selection, hover, sort) stays instant by
  design. One shared vocabulary drives every surface, so the whole crate moves
  the same way.
- `GridConfig::animations` (default `true`) to opt out. GPUI exposes no OS
  reduce-motion signal, so this flag is the accessibility control: set it
  `false` and every surface appears instantly. The pivot mirrors the flag from
  the host grid at build time.

### Changed
- **Breaking (niche):** `GridConfig` gains an `animations: bool` field, which
  breaks full struct-literal construction; use `..GridConfig::default()`.
- Design consistency pass across the pivot and filter chrome: a single shared
  checkbox affordance (previously hand-rolled at three sizes), a shared
  cell-text inset between the flat grid and the pivot, hover states and
  rounding on filter-checklist rows, source-list field chips that recede to a
  quiet surface (the accent stays reserved for placed fields, totals, and
  selection), and tightened sidebar spacing.

## [3.1.2] - 2026-07-17

### Added
- Pivot **flat (tabular) row layout**. With multiple row fields, the
  nested/indented hierarchy can be switched to a flat table: one row per
  innermost combination, each row field in its own row-header column, with no
  group-header rows, indentation, or per-level subtotals. Off by default —
  toggle "Flat rows (no hierarchy)" in the sidebar's Layout section, or set
  `PivotConfig::flat_rows`.

### Changed
- **Breaking (niche):** `PivotConfig` gains a `flat_rows: bool` field, which
  breaks full struct-literal construction; use `..PivotConfig::default()`.

## [3.1.1] - 2026-07-17

### Fixed
- Pivot sidebar: scrolling the field list (or the filter popover's value
  list) no longer drags the entire control panel with it. GPUI's
  overflow-scroll handler doesn't stop wheel-event propagation, so the outer
  panel — also under the cursor — scrolled in lockstep with the inner list;
  the inner lists now claim the wheel within their own bounds (a `BlockMouse`
  hitbox that keeps the sidebar out of the scroll hit-test).

## [3.1.0] - 2026-07-17

### Added
- Full keyboard navigation for the flat grid: **Home**/**End** jump to the
  first/last column of the active row, **PageUp**/**PageDown** move by one
  viewport of rows, each with **Shift** to extend the selection. Every
  keyboard move now scrolls the active cell into view, so arrowing (or
  paging) past the fold no longer strands the selection off-screen.
- Focus-visible ring: a 1px accent frame (themable via
  `GridTheme::sort_indicator`) is painted around the grid while it holds
  keyboard focus, so a keyboard user can always see where input goes
  (WCAG 2.4.7).
- `tests/keyboard_nav.rs`: exercises the public `handle_key` path and
  asserts the active cell is scrolled into view on arrow / PageUp/Down /
  Home / End, plus Shift-extend to the row extremes.
- Color-blind-safety invariant test: a negative number always carries a
  non-color sign channel in its text (leading `-` or `( … )`) regardless of
  the decorative `show_negative_red` flag (WCAG 1.4.1).

### Fixed
- Zebra striping was effectively invisible in all four shipped palettes
  (~1.06 contrast against the base row). The alternating band is deepened to
  a genuinely perceptible ~1.16 so a row can be tracked across a wide
  horizontal scroll; body text stays ≥ 12.8:1 on the band. The WCAG test's
  zebra floor is raised (1.02 → 1.12) to lock the band in.
- Row numbers right-align against the frozen gutter (the Excel / Numbers
  convention) instead of floating flush-left.
- Column headers echo their column's data alignment — a numeric column's
  label now sits right-aligned over its right-aligned values — while
  reserving the hover/sort button gutter (and the filter funnel when the
  column is filtered).
- Right- and center-aligned cells, headers, and the empty-state hint are
  positioned by the text's true shaped width, so double-width glyphs (CJK,
  emoji) align correctly instead of drifting by the monospace estimate.
- Appearance-following reconciles the resolved theme against the window
  appearance on every render, self-healing a stale first-frame appearance
  read that could otherwise strand the grid in the light variant.

### Changed
- **Breaking (niche):** `GridState::resolved_formats` is now
  `Arc<Vec<ResolvedColumnFormat>>` (was `Vec<ResolvedColumnFormat>`) so the
  once-per-frame paint snapshot clones a pointer instead of deep-copying
  every column's format. Indexing (`state.resolved_formats[i]`), `.len()`,
  and `.iter()` are unchanged via `Deref`; only code that reassigned the
  field or iterated `&state.resolved_formats` directly needs adjusting
  (`Arc::new(…)` / `.iter()`).
- Documented the negative-number accessibility contract on `NumberFormat`:
  `show_negative_red` is decorative, and the sign glyph (leading minus, or
  parentheses via `negative_parentheses`) is the color-blind-safe channel.

## [3.0.2] - 2026-07-16

### Changed
- The active-filter indicator is the 🔽 emoji in both views (the grid's
  hand-drawn funnel next to the sort button, and the `●` marker on the
  pivot sidebar's Filters-zone chips), rendered via the system color-emoji
  fallback.
- The pivot sidebar's Display and export section is easier to read and hit:
  16px checkboxes with an accent-filled ✓ checked state (knockout check in
  the theme's background color), 13px row labels with hover feedback and a
  larger click target, 12px buttons with real padding and hover states, and
  12px section labels.

## [3.0.1] - 2026-07-16

### Added
- `GridConfig::empty_text`: a hint painted centered in the data area when
  the grid has zero rows (default "No rows"). Host-supplied so it can be
  localized; set to an empty string to paint nothing. Note: adding this
  field is breaking for full struct-literal construction of `GridConfig`
  (use `..GridConfig::default()`).
- Hardening test suite (`tests/hardening.rs`): hostile text (emoji ZWJ
  sequences, CJK, RTL, 500-char values), `NaN`/`±inf` decimals, extreme
  integers, empty result sets, and zero-column frames all survive sort,
  filter, select-all, copy, and pointer sweeps without panicking.
- The sample app grows deliberately hostile narrative values (emoji, CJK,
  Arabic, an over-long label) and a `SQLLY_SAMPLE_ROWS` env override
  (`SQLLY_SAMPLE_ROWS=0` shows the empty-result state).

### Fixed
- Cell-text truncation slices are clamped to UTF-8 char boundaries in both
  painters; a mid-character byte index from the shaper would previously
  have panicked the paint pass on multi-byte input.
- The flat grid's quad painter skips zero/negative-size quads (parity with
  the pivot painter) instead of handing degenerate geometry to the renderer.

## [3.0.0] - 2026-07-16

### Added
- Two shipped theme families, each a light/dark `GridThemePair` that follows
  the OS window appearance: **Neutral** (chroma-free surfaces, restrained
  azure accent — the default) and **Signature** (teal-anchored tinted
  neutrals with a committed accent). All four palettes are designed in OKLCH
  and contrast-verified in unit tests: every text role meets WCAG AA
  (≥ 4.5:1) against every surface it is painted on.
- `GridThemePair` (exported at the crate root): a light/dark pair with
  `neutral()`, `signature()`, and `for_appearance(..)`. Hosts can supply a
  custom pair and keep automatic light/dark following.
- `SqllyDataTableBuilder::theme_family(..)` to pick the family at build time
  and `SqllyDataTable::set_theme_family(..)` to swap it at runtime; the
  matching variant is applied immediately and future OS appearance changes
  resolve against the new family. `GridState::theme_family` holds the pair.
- New `GridTheme` fields: `scrollbar_thumb` (was a hardcoded constant in the
  grid and pivot painters) and `overlay_scrim` (was a hardcoded translucent
  black behind the pivot format dialog). No color painted by the widget is
  hardcoded anymore.
- The sample app toolbar (replacing the placeholder 500px panel) with a
  Neutral/Signature theme switcher; the sample defaults to Signature.

### Changed
- `GridTheme::default()`/`light()`/`dark()` now alias the Neutral family
  palettes. Selection fills are opaque in all shipped palettes (previously
  50% alpha), so text contrast on selections is deterministic.
- Grid column-header labels and flat-grid group-header rows paint bold,
  matching the pivot's total styling, so structure leads the hierarchy.
- Sort buttons are quiet at rest: the outlined button and `-` cycle hint
  appear only while the column header is hovered, and a sorted column shows
  a bold accent `↑`/`↓` glyph instead. Hit targets are unchanged.
- The pivot's sort targets (innermost column headers, subtotal and
  grand-total columns, and the corner's row-label sort) now use the same
  affordance as the flat grid: a `-` hint on hover and a bold accent
  `↑`/`↓` glyph when sorted, replacing the plain `^`/`v` appended to the
  label text. The column-label sort (from the context menu) shows its glyph
  next to the column field caption.
- Sort arrows, hover hints, and the filter funnel paint one-third larger
  than cell text so state reads at a glance.
- Pivot sidebar field chips have a fixed 24px height and never flex-shrink;
  previously the scrollable list compressed each chip unevenly, so the
  nominal 3px gaps rendered as anything from 2px to 4px. Chip gaps are now
  a uniform 4px, with an 8px rhythm between sidebar sections.
- The drag-selection marquee paints a 1px accent outline (previously a fully
  transparent quad, i.e. invisible).
- Sample app: semibold toolbar title, wider default integer/boolean columns
  so header labels fit the bold face, and a corrected selection-summary
  menu line (it previously printed the cell count as the column count).

### Fixed
- Canvas-painted text (cells, headers, pivot, status bar) now requests a
  real monospace family per platform — Menlo on macOS, Consolas on Windows,
  DejaVu Sans Mono elsewhere, each with cross-platform fallbacks — instead
  of the generic `"monospace"`, which resolved to a single-face family on
  macOS and silently dropped the bold and italic variants. The pivot's bold
  grand totals (added in 2.3.0) and italic null placeholders now actually
  render, and the default `char_width` approximations derive from the real
  font's advance metrics.

### Deprecated
- `grid::menu::background()` — menu chrome is themed; use
  `GridTheme::menu_bg`.

## [2.3.0] - 2026-07-15

### Added
- Double-clicking any Rows / Columns / Filters / Values chip in the pivot
  sidebar opens a per-field format dialog: negative numbers in red, thousands
  separator, minus sign vs. parentheses for negatives, decimal count, and
  left/center/right alignment. Edits apply live; Reset reverts the field to
  its resolved default.
- Format edits are stored on `PivotConfig` (`field_formats` for label fields,
  the existing `value_format` for value cells), so hosts that persist the
  config — for example via the sidebar's save button — get the formats back
  when they pass the config into a fresh widget or a new data load. Axis
  group labels honor the configured alignment and paint negative numeric
  labels red; `PivotState::label_format` exposes the effective per-field
  format.

### Changed
- Pivot value cells are always right-aligned and always paint negative
  numbers red, regardless of the source column's kind or format. An explicit
  `PivotConfig::value_format` override can still choose otherwise.
- The pivot's grand-total row and grand-total column (cells, row label, and
  column header) are painted bold.

## [2.2.1] - 2026-07-15

### Changed
- The pivot sidebar's save-configuration button moved into the Layout section
  header, directly next to its title. The sidebar's collapsible sections are
  now rendered in-crate (visually unchanged) because the `gpui-ui-kit`
  accordion header cannot host extra controls.

## [2.2.0] - 2026-07-15

### Added
- Optional save-configuration button in the pivot controls sidebar, rendered
  as a small disk icon next to the Layout section. It only appears when a
  host wires up the action via `SqllyDataTableBuilder::pivot_save_config`,
  `SqllyDataTable::set_pivot_save_config`, or `PivotState::on_save_config`,
  and invokes the handler with the live `PivotConfig`.
- Sidebar chips (fields, filters, columns, rows, and values) show a hover
  tooltip with the full name whenever their label is chopped.

### Fixed
- Sidebar chip labels no longer extend past the chip boundary: text is
  ellipsized so the remove button — and, for values chips, the aggregation
  picker — always stay visible, even at the minimum sidebar width.

## [2.1.0] - 2026-07-15

### Added
- Flat-grid rows can be grouped by any column from the column-header context
  menu, with expandable and collapsible section headers. Grouping is also
  configurable through `GridState` and `SqllyDataTableBuilder`.

## [2.0.2] - 2026-07-14

### Added
- Collapsible accordion controls for the pivot view, with configurable left or
  right placement and a resizable `gpui-ui-kit` pane divider.
- Mouse-driven pivot row-height and value-column-width resizing. Initial sizes
  can be supplied through `SqllyDataTableBuilder::pivot_row_height` and
  `SqllyDataTableBuilder::pivot_column_width`, then read or updated through
  `PivotState`.

## [2.0.1] - 2026-07-14

### Added
- `SqllyDataTable::set_pivot_locked` keeps the Pivot tab visible while blocking
  activation and optionally displaying host-provided status text beside its
  title. This lets streaming hosts defer pivot snapshot work until all source
  rows have arrived.

## [2.0.0] - 2026-07-14

### Added
- Optional pivot tab, enabled with `SqllyDataTableBuilder::pivot` or at
  runtime through `SqllyDataTable::enable_pivot`. It provides a cross-tab view
  over a shared grid-data snapshot while preserving each view's state.
- Drag-and-drop pivot field sidebar for row, column, value, and filter zones;
  programmatic layout through `PivotConfig`; and `GridTab` APIs for switching
  views.
- Count, sum, average, minimum, and maximum aggregation; expandable row and
  column groups; subtotals and grand totals; sorting; source-value filters;
  CSV export; and value-cell drill-through to the source grid rows.
- Custom pivot context menus via `PivotContextMenuProvider`, including
  grouping paths, aggregated value, and driving source-row context.
- Public pivot API: `PivotState`, `PivotGrid`, `PivotSidebar`, `PivotResult`,
  `PivotConfig`, `PivotZone`, `PivotSortKey`, `AggregationFn`, and supporting
  context-menu types.
- Pivot-specific theme colors for group headers, totals, drop zones, and field
  chips in the light and dark `GridTheme` palettes.

## [1.8.0] - 2026-07-09

### Added
- Configurable null-value display (`NullFormat`): grid-wide default via
  `GridConfig::default_null`, per-column override via `ColumnOverride::null`.
  Built-in default renders italic `NULL` over a distinctive background; new
  `GridTheme::null_fg` / `null_bg` colors in both light and dark palettes.

### Changed
- Zebra striping, row-selection highlight, and horizontal grid lines now stop
  at the last column's right edge; the area past the columns stays blank.

### Fixed
- Scroll offset is re-clamped when the grid's allocated bounds change, so the
  visible rows and scrollbar geometry update immediately on resize instead of
  waiting for the next scroll event.

## [1.7.0] - 2026-07-09

### Added
- Multi-selection: drag across column headers to select a contiguous column
  range; cmd+click column headers, row headers, or individual cells to toggle
  them in and out of a discontiguous selection. A plain click replaces the
  selection with only the clicked item.
- New `Selection` variants: `Columns(Vec<usize>)`, `Rows(Vec<usize>)`, and
  `Cells(Vec<(usize, usize)>)`.
- Public accessors for host applications: `GridState::selected_rows`,
  `GridState::selected_columns`, and `GridState::selected_cells` return the
  resolved selection clamped to the current data dimensions.
- `GridState::handle_mouse_down_with_modifiers` carrying the cmd (platform)
  modifier; `handle_mouse_down` is unchanged for compatibility.

## [1.6.1] - 2026-07-09

### Added
- `CHANGELOG.md` documenting the full release history from v1.0.0 onward.

## [1.6.0] - 2026-07-08

### Added
- Windowed-row (virtual rows) mode for large datasets — only visible rows are
  painted, keeping frame times flat as row counts grow.

## [1.5.1] - 2026-07-07

### Changed
- Patch release.

## [1.5.0] - 2026-07-07

### Added
- `GridState::append_rows` streaming fast path. Appends rows in place —
  extends `data.rows`, the paint-path `data_rows` snapshot, and
  `display_indices` in O(new rows) when no sort/filter is active (recompute
  otherwise), preserving selection and scroll. Lets hosts paint query
  results as batches arrive instead of rebuilding the grid entity per batch
  (O(n²) over a stream).

## [1.4.2] - 2026-07-07

### Fixed
- Clipped grid painting to bounds.
- Added scrollbar gutter separators.

## [1.4.1] - 2026-07-04

### Added
- Exposed `ColumnContext` + added `ContextMenuRequest::for_test` constructor.

## [1.4.0] - 2026-07-03

### Changed
- `ContextMenuRequest` is now lazy (Arc-backed): building it on right-click
  is O(1) regardless of selection size, eliminating large-selection lag.
  **BREAKING:** accessors return owned values and fields are private. Adds
  `selected_cell_count` / `selected_row_count` helpers.

### Added
- Background task support: `BusyState { label, progress }` with
  `set_busy` / `set_busy_progress` / `clear_busy` / `is_busy` / `busy`
  helpers; determinate progress bar or animated indeterminate bar; blocks
  input while busy.
- Sample: menu labels use O(1) counts; "Copy selection to CSV" runs off
  thread via `spawn_background` and shows the loading overlay.

## [1.3.1] - 2026-07-03

### Changed
- Filter panel: auto-apply only (removed Auto Apply checkbox + Apply
  button), funnel filter icon, disabled Clear Filter when inactive, sort
  toggle-off, panel opens above column header, search no longer unchecks
  Select All.

### Performance
- Arc-wrap `data_rows` + `display_indices` (O(1) per-frame paint clones).
- Skip per-row snapshots for column-oriented context-menu targets (~11x
  faster right-click on wide/tall grids).

### Added
- Sample: 100k rows.

## [1.3.0] - 2026-07-03

### Added
- Rich per-column filter panel with operator predicates and value checklist.

## [1.2.1] - 2026-07-03

### Added
- Toggleable debug bar (off by default). `debug_bar_enabled` flag on
  `GridState` controls whether the status bar showing click position,
  scroll offset, and hovered cell is painted. Enable at build time via
  `SqllyDataTableBuilder::debug_bar(true)` or at runtime via
  `GridState::set_debug_bar_enabled(true)`.

### Fixed
- Sort-button clicks no longer change selection (only toggle sort).

## [1.2.0] - 2026-07-02

### Added
- Automatic OS light/dark theming: `GridTheme::light()` / `dark()` /
  `for_appearance()` palettes; the widget sets the initial theme from
  `window.appearance()` and observes appearance changes to swap the theme
  live. Builder `.theme()` now applies an override (and opts out of
  OS-following).
- Sort direction buttons now match the column header styling.

## [1.1.6] - 2026-07-02

### Added
- Deferred + anchored context-menu overlay.

## [1.1.5] - 2026-07-02

### Changed
- Style: applied `cargo fmt`.

## [1.1.4] - 2026-07-01

### Added
- Window-scoped context menu positioning: menu can render beyond the grid
  area but stays within the host application window; opens down by
  default, flips up when there is no room below.
- Slower, gentler edge-scroll acceleration: 3 bands spaced 30px (90px
  trigger zone) at 0.25 / 0.5 / 1 px/tick.
- Sample: 40 columns × 2000 rows of deterministic data, expanded
  right-click context menus, `run-sample.sh` helper.

## [1.1.3] - 2026-07-01

### Added
- Themed context-menu colors + visible hover state.

## [1.1.2] - 2026-07-01

### Fixed
- Normalized grid pointer coords to grid-relative frame.

## [1.1.1] - 2026-07-01

### Changed
- Bumped to v1.1.1 + clippy allow in integration tests.

## [1.1.0] - 2026-06-30

### Added
- `ContextMenuProvider` trait for custom right-click menus on cells, row
  headers, and column headers. Provider receives an owned
  `ContextMenuRequest` snapshot with display/source row mapping, selected
  cells, selected rows, and name-based value lookups. Built-in
  column-header menu preserved when no provider is registered; providers
  can compose built-ins via `standard_column_header_items()`.

## [1.0.2] - 2026-06-29

### Fixed
- Cargo package path-dep version.

## [1.0.0] - 2026-06-29

### Added
- Tooling, correctness fixes, modular split, tests, CI publish.
