//! Right-click menus: building the request snapshot, the item list, and
//! running built-in and custom actions.

use super::*;

impl GridState {
    pub(crate) fn open_context_menu(&mut self, col: usize, anchor: Point<Pixels>) {
        self.context_menu = Some(menu_mod::ContextMenu::standard(col, anchor));
        self.close_filter_panel();
    }

    /// Install (or clear) the per-row action icons and widen the row-number
    /// gutter to fit them. Widening `row_header_width` here — rather than
    /// computing an effective width at every call site — is what keeps the
    /// whole grid layout (columns, scrollbars, hit-test) shifted consistently,
    /// since every consumer already reads the single `row_header_width` field.
    /// Idempotent: the width is reset to the default before re-applying.
    pub(crate) fn set_row_actions(&mut self, handle: Option<RowActionsHandle>) {
        self.row_header_width = DEFAULT_ROW_HEADER_WIDTH;
        if let Some(h) = &handle {
            self.row_header_width += row_actions_gutter_extra(h.edit_enabled);
        }
        self.row_actions = handle;
    }

    /// Resolve a hit into a row-action dispatch: the tapped [`RowAction`], the
    /// **source** row index (mapped through the display order, matching the
    /// row-header context-menu target), and a cheap clone of the host handler.
    /// Returns `None` unless row actions are registered and the hit landed on
    /// an icon (Edit is gated on `edit_enabled`). The handler is cloned out so
    /// the caller can invoke it after releasing the `&self` borrow.
    #[allow(clippy::type_complexity)]
    pub(crate) fn row_action_dispatch(
        &self,
        hit: HitResult,
    ) -> Option<(
        RowAction,
        usize,
        std::rc::Rc<dyn Fn(RowAction, usize, &mut gpui::Window, &mut App)>,
    )> {
        let handle = self.row_actions.as_ref()?;
        let (action, display_row) = match hit {
            HitResult::RowHeaderView(dr) => (RowAction::View, dr),
            HitResult::RowHeaderEdit(dr) if handle.edit_enabled => (RowAction::Edit, dr),
            _ => return None,
        };
        let source_row = self
            .resident_row_for_display(display_row)
            .unwrap_or(display_row);
        Some((action, source_row, handle.handler.clone()))
    }

    /// Convert a hit-test result to a context-menu target. Returns `None`
    /// for hits that don't map to a meaningful right-click target.
    pub(crate) fn context_menu_target_from_hit(&self, hit: HitResult) -> Option<ContextMenuTarget> {
        match hit {
            HitResult::Cell(row, col) => {
                let source_row = self.resident_row_for_display(row).unwrap_or(row);
                Some(ContextMenuTarget::Cell {
                    display_row_index: row,
                    source_row_index: source_row,
                    column_index: col,
                })
            }
            HitResult::RowHeader(row) => {
                let source_row = self.resident_row_for_display(row).unwrap_or(row);
                Some(ContextMenuTarget::RowHeader {
                    display_row_index: row,
                    source_row_index: source_row,
                })
            }
            HitResult::ColumnHeader(col) => {
                Some(ContextMenuTarget::ColumnHeader { column_index: col })
            }
            HitResult::SortButton(col) => Some(ContextMenuTarget::SortButton { column_index: col }),
            _ => None,
        }
    }

    /// Compute the effective selection for a context-menu target. If the
    /// target is inside the current selection, the selection is preserved.
    /// If outside, the selection collapses to the target. Column-header
    /// targets do not change selection.
    pub(crate) fn effective_selection_for_context_target(
        &self,
        target: &ContextMenuTarget,
    ) -> Selection {
        match target {
            ContextMenuTarget::Cell {
                display_row_index,
                column_index,
                ..
            } => {
                if is_cell_selected(&self.selection, *display_row_index, *column_index) {
                    self.selection.clone()
                } else {
                    Selection::Cell(*display_row_index, *column_index)
                }
            }
            ContextMenuTarget::RowHeader {
                display_row_index, ..
            } => {
                if is_row_selected(&self.selection, *display_row_index) {
                    self.selection.clone()
                } else {
                    Selection::Row(*display_row_index)
                }
            }
            ContextMenuTarget::ColumnHeader { .. } | ContextMenuTarget::SortButton { .. } => {
                self.selection.clone()
            }
        }
    }

    /// Build a **lazy** snapshot of the right-click context. Construction is
    /// O(1): it clamps the selection bounds and clones three shared [`Arc`]
    /// handles (row data, display order, column metadata). No per-cell or
    /// per-row data is cloned here, so right-clicking a huge selection is
    /// instant; the owned snapshots are materialized on demand by
    /// [`ContextMenuRequest`]'s accessors (ideally off the UI thread via
    /// [`GridState::spawn_background`]).
    ///
    /// For column-oriented targets (`ColumnHeader`, `SortButton`, or an
    /// explicit `Selection::Column`), the request is flagged column-oriented so
    /// its row accessors stay empty (`clicked_row()` is `None`).
    pub(crate) fn build_context_menu_request(
        &mut self,
        target: ContextMenuTarget,
        selection: &Selection,
    ) -> ContextMenuRequest {
        // Windowed-row mode: the request's row data and display order cover
        // only the RESIDENT window, so translate the virtual display rows in
        // the target and selection into resident space (clamped to the
        // window). Right-clicks land on visible — hence resident — rows, so
        // this is lossless for the clicked cell; a selection reaching beyond
        // the window is clamped to its resident part.
        let mut target = target;
        let mut selection = selection.clone();
        if let Some(w) = self.window {
            let resident_last = self.data.rows.len().saturating_sub(1);
            let to_resident = |dr: usize| dr.saturating_sub(w.offset).min(resident_last);
            target = match target {
                ContextMenuTarget::Cell {
                    display_row_index,
                    source_row_index,
                    column_index,
                } => ContextMenuTarget::Cell {
                    display_row_index: to_resident(display_row_index),
                    source_row_index,
                    column_index,
                },
                ContextMenuTarget::RowHeader {
                    display_row_index,
                    source_row_index,
                } => ContextMenuTarget::RowHeader {
                    display_row_index: to_resident(display_row_index),
                    source_row_index,
                },
                other => other,
            };
            selection = match selection {
                Selection::Cell(r, c) => Selection::Cell(to_resident(r), c),
                Selection::Row(r) => Selection::Row(to_resident(r)),
                Selection::CellRange(r1, c1, r2, c2) => {
                    Selection::CellRange(to_resident(r1), c1, to_resident(r2), c2)
                }
                other => other,
            };
        }

        let request_display_indices = if self.grouped_column.is_some() && self.window.is_none() {
            let display_rows = self.grouped_rows.clone().unwrap_or_default();
            let mut row_map = vec![None; display_rows.len()];
            let mut indices = Vec::new();
            for (display_row, row) in display_rows.iter().enumerate() {
                if let GridDisplayRow::Data { source_row, .. } = row {
                    row_map[display_row] = Some(indices.len());
                    indices.push(*source_row);
                }
            }
            let map_row = |display_row: usize| {
                row_map
                    .get(display_row)
                    .copied()
                    .flatten()
                    .or_else(|| {
                        row_map
                            .iter()
                            .skip(display_row.saturating_add(1))
                            .flatten()
                            .copied()
                            .next()
                    })
                    .or_else(|| {
                        row_map
                            .iter()
                            .take(display_row)
                            .rev()
                            .flatten()
                            .copied()
                            .next()
                    })
                    .unwrap_or(0)
            };
            target = match target {
                ContextMenuTarget::Cell {
                    display_row_index,
                    source_row_index,
                    column_index,
                } => ContextMenuTarget::Cell {
                    display_row_index: map_row(display_row_index),
                    source_row_index,
                    column_index,
                },
                ContextMenuTarget::RowHeader {
                    display_row_index,
                    source_row_index,
                } => ContextMenuTarget::RowHeader {
                    display_row_index: map_row(display_row_index),
                    source_row_index,
                },
                other => other,
            };
            selection = match selection {
                Selection::Cell(row, col) => Selection::Cell(map_row(row), col),
                Selection::Row(row) => Selection::Row(map_row(row)),
                Selection::CellRange(r1, c1, r2, c2) => {
                    Selection::CellRange(map_row(r1), c1, map_row(r2), c2)
                }
                Selection::RowRange(r1, r2) => Selection::RowRange(map_row(r1), map_row(r2)),
                Selection::Rows(rows) => Selection::Rows(
                    rows.into_iter()
                        .filter_map(|row| row_map.get(row).copied().flatten())
                        .collect(),
                ),
                Selection::Cells(cells) => Selection::Cells(
                    cells
                        .into_iter()
                        .filter_map(|(row, col)| {
                            row_map.get(row).copied().flatten().map(|row| (row, col))
                        })
                        .collect(),
                ),
                other => other,
            };
            Arc::new(indices)
        } else {
            Arc::clone(&self.display_indices)
        };
        let selection = &selection;

        let nrows = request_display_indices.len();
        let ncols = self.data.columns.len();

        let (r1, c1, r2, c2) = match selection.normalized_bounds() {
            Some((r1, c1, r2, c2)) => {
                let r1 = r1.min(nrows.saturating_sub(1));
                let r2 = r2.min(nrows.saturating_sub(1));
                let c1 = c1.min(ncols.saturating_sub(1));
                let c2 = c2.min(ncols.saturating_sub(1));
                (r1, c1, r2, c2)
            }
            None => match &target {
                ContextMenuTarget::Cell {
                    display_row_index,
                    column_index,
                    ..
                } => (
                    *display_row_index,
                    *column_index,
                    *display_row_index,
                    *column_index,
                ),
                ContextMenuTarget::RowHeader {
                    display_row_index, ..
                } => (
                    *display_row_index,
                    0,
                    *display_row_index,
                    ncols.saturating_sub(1),
                ),
                ContextMenuTarget::ColumnHeader { column_index }
                | ContextMenuTarget::SortButton { column_index } => {
                    (0, *column_index, nrows.saturating_sub(1), *column_index)
                }
            },
        };

        let menu_selection = ContextMenuSelection {
            row_start: r1,
            row_end: r2,
            column_start: c1,
            column_end: c2,
        };

        // A column-oriented right-click (column header, sort button, or an
        // explicit whole-column selection) selects cells within one column,
        // not whole rows. `clicked_row()` is always `None` for these targets,
        // so the request's row accessors stay empty.
        let column_oriented =
            matches!(
                target,
                ContextMenuTarget::ColumnHeader { .. } | ContextMenuTarget::SortButton { .. }
            ) || matches!(selection, Selection::Column(_) | Selection::Columns(_));

        // An ordinary selection carries just the rows it reaches (plus the
        // clicked row); whole-column or very large selections share the
        // grid's row snapshot instead of copying that many rows per click.
        let target_row = target.display_row_index();
        let span = r2.saturating_sub(r1) + 1;
        let rows = if !column_oriented && span <= CONTEXT_MENU_SUBSET_ROWS {
            let mut subset = crate::fxhash::FxHashMap::default();
            for dr in (r1..=r2).chain(target_row) {
                if let Some(&source) = request_display_indices.get(dr) {
                    if let Some(row) = self.data.rows.get(source) {
                        subset.entry(source).or_insert_with(|| row.clone());
                    }
                }
            }
            RequestRows::Subset(Arc::new(subset))
        } else {
            RequestRows::All(self.rows_snapshot())
        };
        ContextMenuRequest::new(
            target,
            Some(menu_selection),
            rows,
            request_display_indices,
            Arc::clone(&self.column_meta),
            column_oriented,
        )
    }

    /// Execute a deferred custom context-menu action by invoking the
    /// provider. The provider handle is cloned before the call to avoid
    /// `&mut self` borrow conflicts.
    pub(crate) fn execute_custom_context_menu_action(
        &mut self,
        pending: PendingCustomContextMenuAction,
        cx: &mut App,
    ) {
        self.context_menu = None;
        self.close_filter_panel();

        let Some(provider) = self.context_menu_provider.clone() else {
            return;
        };

        provider.on_action(&pending.id, &pending.request, self, cx);
    }

    /// Convert public [`ContextMenuItem`]s to internal `MenuItem`s for the
    /// rendering pipeline.
    /// Submenus convert recursively, and the result is tidied (empty
    /// submenus dropped, stray separators removed).
    pub(crate) fn convert_context_menu_items(items: Vec<ContextMenuItem>) -> Vec<MenuItem> {
        fn convert(items: Vec<ContextMenuItem>) -> Vec<MenuItem> {
            items
                .into_iter()
                .map(|item| match item {
                    ContextMenuItem::BuiltIn(action) => MenuItem::Action(action),
                    ContextMenuItem::Action { id, label } => MenuItem::Custom { id, label },
                    ContextMenuItem::Separator => MenuItem::Separator,
                    ContextMenuItem::Submenu { label, items } => MenuItem::Submenu {
                        label,
                        items: convert(items),
                    },
                })
                .collect()
        }
        menu_mod::normalize_items(convert(items))
    }

    /// Run a row chosen in the context menu (by click or Enter) the same way
    /// at every menu level, then close the menu. The work is deferred to the
    /// next render, which has the `App` access clipboard actions need.
    pub(crate) fn activate_context_menu(&mut self, activation: menu_mod::MenuActivation) {
        let Some(menu) = self.context_menu.take() else {
            return;
        };
        match activation {
            menu_mod::MenuActivation::Builtin(action) => {
                self.pending_action = Some((action, menu.col));
            }
            menu_mod::MenuActivation::Custom(id) => {
                if let Some(request) = menu.request {
                    self.pending_custom_context_menu_action =
                        Some(PendingCustomContextMenuAction { id, request });
                }
            }
        }
    }

    pub fn execute_action(&mut self, action: MenuAction, col: usize, cx: &mut App) {
        match action {
            MenuAction::SelectColumn => {
                self.selection = Selection::Column(col);
            }
            MenuAction::CopyColumn => {
                let text = self.column_text(col);
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
            }
            MenuAction::CopyColumnWithHeaders => {
                let mut text = String::new();
                text.push_str(&self.data.columns[col].name);
                text.push('\n');
                text.push_str(&self.column_text(col));
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
            }
            MenuAction::SortAscending => {
                self.sort = Some((col, SortDirection::Ascending));
                self.recompute();
            }
            MenuAction::SortDescending => {
                self.sort = Some((col, SortDirection::Descending));
                self.recompute();
            }
            MenuAction::ClearSort => {
                self.sort = None;
                self.recompute();
            }
            MenuAction::GroupBy => self.set_grouped_column(Some(col)),
            MenuAction::ClearGrouping => self.set_grouped_column(None),
            MenuAction::FreezeToHere => {
                let n = self.display_index_of(col).map_or(0, |i| i + 1);
                self.set_frozen_columns(n);
            }
            MenuAction::UnfreezeColumns => self.set_frozen_columns(0),
            MenuAction::HideColumn => self.hide_column(col),
            MenuAction::ShowAllColumns => self.show_all_columns(),
            MenuAction::MoveColumnLeft => self.move_column(col, -1),
            MenuAction::MoveColumnRight => self.move_column(col, 1),
            MenuAction::FilterPrompt => {
                let anchor = self.context_menu.as_ref().map(|m| m.anchor);
                self.open_filter_panel(col, anchor);
            }
            MenuAction::ClearFilter => {
                if col < self.filters.len() {
                    self.filters[col] = ColumnFilter::default();
                    self.recompute();
                }
            }
        }
        self.context_menu = None;
    }
}
