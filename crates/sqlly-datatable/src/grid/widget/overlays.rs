//! Overlays drawn above the grid canvas: the context menu, the column filter
//! popover, header tooltips, and the busy scrim.

use super::*;

/// Build the context-menu overlay as a `deferred` + `anchored` element so it
/// paints — and receives mouse events — on top of everything, including
/// regions outside the grid widget's own layout bounds. Returns `None` when no
/// menu is open.
///
/// Positioning reuses [`menu::ContextMenu::resolved_position`] (window-viewport
/// aware: flips up when there's no room below, shifts left at the right edge),
/// then converts to absolute window coordinates for `anchored().position(..)`.
/// Each selectable row carries its own `on_mouse_down` (dispatch) and
/// `on_mouse_move` (hover highlight) handlers; a full-screen backdrop behind
/// the menu dismisses it on any outside click.
pub(super) fn render_context_menu_overlay(
    state: &Entity<GridState>,
    cx: &mut Context<SqllyDataTable>,
) -> Vec<gpui::AnyElement> {
    let s = state.read(cx);
    let Some(menu) = s.context_menu.clone() else {
        return Vec::new();
    };
    let theme = s.theme.clone();
    let animations = s.config.animations;
    let cw = s.char_width;
    let grid_ox = f32::from(s.bounds.origin.x);
    let grid_oy = f32::from(s.bounds.origin.y);
    let viewport = s.window_viewport;
    let vw = f32::from(viewport.width);
    let vh = f32::from(viewport.height);

    let rects = menu.level_rects(grid_ox, grid_oy, vw, vh, cw);
    let mut panels: Vec<gpui::AnyElement> = Vec::with_capacity(rects.len());
    for (level, rect) in rects.iter().enumerate() {
        let Some(items) = menu.level_items(level) else {
            break;
        };
        let highlighted = menu.highlighted_row(level);
        let open_row = menu.open.get(level).map(|o| o.row);
        let mut rows: Vec<gpui::AnyElement> = Vec::with_capacity(items.len());
        for (row_idx, item) in items.iter().enumerate() {
            if matches!(item, MenuItem::Separator) {
                rows.push(
                    div()
                        .h(px(menu::MENU_ITEM_HEIGHT))
                        .flex()
                        .items_center()
                        .child(div().mx(px(4.0)).h(px(1.0)).w_full().bg(theme.grid_line))
                        .into_any_element(),
                );
                continue;
            }
            let label = item.label().unwrap_or_default();
            let is_submenu = item.is_submenu();
            let lit = highlighted == Some(row_idx) || open_row == Some(row_idx);

            let state_click = state.clone();
            let state_hover = state.clone();
            let mut row = div()
                .h(px(menu::MENU_ITEM_HEIGHT))
                .px(px(menu::MENU_PADDING_X))
                .flex()
                .items_center()
                .text_color(theme.menu_fg)
                .text_size(px(menu::MENU_FONT_SIZE))
                .child(div().flex_1().child(label))
                .on_mouse_move(move |_e: &MouseMoveEvent, _window, cx| {
                    state_hover.update(cx, |s, cx| {
                        hover_context_menu_row(s, level, row_idx, is_submenu, cx);
                    });
                })
                .on_mouse_down(
                    MouseButton::Left,
                    move |_e: &MouseDownEvent, _window, cx| {
                        state_click.update(cx, |s, cx| {
                            let activation = s
                                .context_menu
                                .as_ref()
                                .and_then(|m| m.activation_at(level, row_idx));
                            match activation {
                                Some(activation) => s.activate_context_menu(activation),
                                None => {
                                    if let Some(m) = s.context_menu.as_mut() {
                                        m.open_submenu(level, row_idx);
                                        m.hover_gen += 1;
                                    }
                                }
                            }
                            cx.notify();
                        });
                    },
                );
            if is_submenu {
                row = row.child(
                    div()
                        .pl(px(8.0))
                        .text_color(theme.menu_fg)
                        .child(menu::SUBMENU_ARROW),
                );
            }
            if lit {
                row = row.bg(theme.menu_hover_bg);
            }
            rows.push(row.into_any_element());
        }

        let menu_body = div()
            .flex()
            .flex_col()
            .w(px(rect.w))
            .py(px(menu::MENU_INNER_PAD))
            .bg(theme.menu_bg)
            .border_1()
            .border_color(theme.grid_line)
            .children(rows);

        let mut panel = div().occlude().child(if level == 0 {
            crate::grid::motion::pop_in(menu_body, "grid-context-menu", animations)
                .into_any_element()
        } else {
            menu_body.into_any_element()
        });
        if level == 0 {
            // A press outside every open level dismisses the menu. Submenus
            // are separate overlays, so a press inside one is "outside" the
            // top level and must be checked against all of them.
            let state_backdrop = state.clone();
            let all_rects = rects.clone();
            panel = panel.on_mouse_down_out(move |e: &MouseDownEvent, _window, cx| {
                let (x, y) = (f32::from(e.position.x), f32::from(e.position.y));
                if all_rects.iter().any(|r| r.contains(x, y)) {
                    return;
                }
                state_backdrop.update(cx, |s, cx| {
                    if s.context_menu.is_some() {
                        s.context_menu = None;
                        s.close_filter_panel();
                        cx.notify();
                    }
                });
            });
        }
        panels.push(
            deferred(
                anchored()
                    .position(point(px(rect.x), px(rect.y)))
                    .child(panel),
            )
            .with_priority(CONTEXT_MENU_PRIORITY + level)
            .into_any_element(),
        );
    }
    panels
}

/// Pointer moved onto `row` at menu `level`. Highlights it. A submenu row
/// opens its submenu at once when nothing deeper is open; when another
/// submenu is open, switching to this row (or closing it, for an action row)
/// waits [`menu::SUBMENU_HOVER_DELAY_MS`] so the pointer can cut across
/// sibling rows on its way into the open child without it collapsing.
pub(super) fn hover_context_menu_row(
    s: &mut GridState,
    level: usize,
    row: usize,
    is_submenu: bool,
    cx: &mut Context<GridState>,
) {
    let Some(m) = s.context_menu.as_mut() else {
        return;
    };
    if m.highlighted_row(level) == Some(row) && m.open.len() <= level + 1 {
        return;
    }
    m.set_highlight(level, row);
    m.hover_gen += 1;
    let gen = m.hover_gen;
    let child_open = m.open.len() > level;
    let this_open = m.open.get(level).map(|o| o.row) == Some(row);
    if this_open {
        // Back on the row whose submenu is showing: keep it, close anything
        // deeper that a sibling inside it had opened.
        m.close_below(level + 1);
    } else if is_submenu && !child_open {
        m.open_submenu(level, row);
    } else if child_open {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(
                    menu::SUBMENU_HOVER_DELAY_MS,
                ))
                .await;
            let _ = this.update(cx, |s, cx| {
                let Some(m) = s.context_menu.as_mut() else {
                    return;
                };
                if m.hover_gen != gen {
                    return;
                }
                if is_submenu {
                    m.open_submenu(level, row);
                } else {
                    m.close_below(level);
                }
                cx.notify();
            });
        })
        .detach();
    }
    cx.notify();
}

/// Fixed width of the filter popover, in pixels.
pub(super) const FILTER_PANEL_WIDTH: f32 = 300.0;
/// Max number of distinct value rows rendered at once (search narrows the set).
pub(super) const FILTER_PANEL_MAX_ROWS: usize = 200;

/// Build the Numbers-style per-column filter popover as a `deferred` +
/// `anchored` overlay, using the exact mechanism as
/// [`render_context_menu_overlay`] so it paints and receives events outside the
/// grid's own layout bounds. Returns `None` when no panel is open.
#[allow(clippy::too_many_lines)]
pub(super) fn render_filter_panel_overlay(
    state: &Entity<GridState>,
    cx: &mut Context<SqllyDataTable>,
) -> Option<impl IntoElement> {
    let s = state.read(cx);
    let full_panel = s.filter_panel.as_ref()?;
    // The value list can hold every distinct value of a large column; read
    // only the rows that will be shown (and the match count) here instead of
    // cloning the whole list every render.
    let (shown_values, visible_count) = full_panel.visible_values(FILTER_PANEL_MAX_ROWS);
    let all_checked = full_panel.all_checked();
    let panel = full_panel.clone_without_values();
    let theme = s.theme.clone();
    let animations = s.config.animations;
    let col = panel.col;
    let current_sort = s.sort;
    let filter_active = s.filters.get(col).is_some_and(|f| f.is_active());
    let grid_ox = f32::from(s.bounds.origin.x);
    let grid_oy = f32::from(s.bounds.origin.y);

    // Anchor (grid-relative) -> absolute window coords. The default
    // `SwitchAnchor` fit mode on `anchored()` handles viewport-edge flipping
    // automatically using the actual rendered height, so we don't need a
    // manual estimate or flip calculation here.
    let abs_x = grid_ox + f32::from(panel.anchor.x);
    let abs_y = grid_oy + f32::from(panel.anchor.y);

    // Palette (all `Hsla` are `Copy`, so they move freely into closures).
    let c_bg = theme.menu_bg;
    let c_line = theme.grid_line;
    let c_fg = theme.menu_fg;
    let c_accent = theme.sort_indicator;
    let c_hover = theme.menu_hover_bg;
    let c_muted = theme.muted_text;

    let checkbox = {
        let theme = theme.clone();
        move |checked: bool| crate::grid::checkbox(checked, &theme)
    };

    // --- Sort row -----------------------------------------------------------
    let (asc_active, desc_active) = match current_sort {
        Some((c, SortDirection::Ascending)) if c == col => (true, false),
        Some((c, SortDirection::Descending)) if c == col => (false, true),
        _ => (false, false),
    };
    let st_asc = state.clone();
    let st_desc = state.clone();
    let sort_row = div()
        .flex()
        .gap(px(6.0))
        .child(
            div()
                .flex_1()
                .h(px(26.0))
                .flex()
                .items_center()
                .justify_center()
                .border_1()
                .border_color(c_line)
                .bg(if asc_active { c_accent } else { c_hover })
                .cursor_pointer()
                .child(crate::localization::text(
                    "datatable.grid.filter_panel.sort_ascending",
                ))
                .on_mouse_down(MouseButton::Left, move |_e: &MouseDownEvent, _w, cx| {
                    st_asc.update(cx, |s, cx| {
                        s.set_panel_sort(SortDirection::Ascending);
                        cx.notify();
                    });
                }),
        )
        .child(
            div()
                .flex_1()
                .h(px(26.0))
                .flex()
                .items_center()
                .justify_center()
                .border_1()
                .border_color(c_line)
                .bg(if desc_active { c_accent } else { c_hover })
                .cursor_pointer()
                .child(crate::localization::text(
                    "datatable.grid.filter_panel.sort_descending",
                ))
                .on_mouse_down(MouseButton::Left, move |_e: &MouseDownEvent, _w, cx| {
                    st_desc.update(cx, |s, cx| {
                        s.set_panel_sort(SortDirection::Descending);
                        cx.notify();
                    });
                }),
        );

    // --- Operator dropdown --------------------------------------------------
    let st_op_toggle = state.clone();
    let op_button = div()
        .h(px(26.0))
        .px(px(8.0))
        .flex()
        .items_center()
        .border_1()
        .border_color(c_line)
        .bg(c_bg)
        .cursor_pointer()
        .child(panel.current_op_label())
        .on_mouse_down(MouseButton::Left, move |_e: &MouseDownEvent, _w, cx| {
            st_op_toggle.update(cx, |s, cx| {
                s.toggle_filter_op_menu();
                cx.notify();
            });
        });

    let op_menu = panel.op_menu_open.then(|| {
        let mut items: Vec<gpui::AnyElement> = Vec::new();
        for (i, label) in panel.op_labels().iter().enumerate() {
            let selected = i == panel.op_index;
            let st_pick = state.clone();
            items.push(
                div()
                    .h(px(24.0))
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .bg(if selected { c_accent } else { c_bg })
                    .cursor_pointer()
                    .child(label.clone())
                    .on_mouse_down(MouseButton::Left, move |_e: &MouseDownEvent, _w, cx| {
                        st_pick.update(cx, |s, cx| {
                            s.set_filter_operator(i);
                            cx.notify();
                        });
                    })
                    .into_any_element(),
            );
        }
        div()
            .flex()
            .flex_col()
            .border_1()
            .border_color(c_line)
            .bg(c_bg)
            .children(items)
    });

    // --- Operand field(s) ---------------------------------------------------
    let operand_field = |value: &str, focused: bool, placeholder: &str, input: FilterInput| {
        let st_focus = state.clone();
        let (text, is_placeholder) = if value.is_empty() {
            (placeholder.to_owned(), true)
        } else {
            (value.to_owned(), false)
        };
        div()
            .h(px(26.0))
            .px(px(6.0))
            .flex()
            .items_center()
            .gap(px(2.0))
            .border_1()
            .border_color(if focused { c_accent } else { c_line })
            .bg(c_bg)
            .cursor_pointer()
            .child(
                div()
                    .text_color(if is_placeholder { c_muted } else { c_fg })
                    .child(text),
            )
            .children(focused.then(|| div().w(px(1.0)).h(px(14.0)).bg(c_accent)))
            .on_mouse_down(MouseButton::Left, move |_e: &MouseDownEvent, _w, cx| {
                st_focus.update(cx, |s, cx| {
                    s.set_filter_focus(input);
                    cx.notify();
                });
            })
    };

    let operand_placeholder = if panel.kind == crate::data::ColumnKind::Date {
        crate::localization::text("datatable.grid.filter_panel.date_operand_placeholder")
    } else if crate::filter::uses_number_ops(panel.kind) {
        crate::localization::text("datatable.grid.filter_panel.number_operand_placeholder")
    } else if panel.is_regex_operator() {
        crate::localization::text("datatable.grid.filter_panel.regex_operand_placeholder")
    } else {
        crate::localization::text("datatable.grid.filter_panel.text_operand_placeholder")
    };
    let operands = panel.needs_operand().then(|| {
        let mut row = div().flex().flex_col().gap(px(4.0)).child(operand_field(
            &panel.operand_a.value,
            panel.focus == FilterInput::OperandA,
            &operand_placeholder,
            FilterInput::OperandA,
        ));
        if panel.needs_second_operand() {
            row = row
                .child(div().text_color(c_muted).text_size(px(11.0)).child(
                    crate::localization::text("datatable.grid.filter_panel.second_operand_and"),
                ))
                .child(operand_field(
                    &panel.operand_b.value,
                    panel.focus == FilterInput::OperandB,
                    &operand_placeholder,
                    FilterInput::OperandB,
                ));
        }
        row
    });

    // --- Search box ---------------------------------------------------------
    let st_search = state.clone();
    let search_focused = panel.focus == FilterInput::Search;
    let (search_text, search_is_ph) = if panel.search.value.is_empty() {
        (
            crate::localization::text("datatable.grid.filter_panel.search_placeholder"),
            true,
        )
    } else {
        (panel.search.value.clone(), false)
    };
    let search_box = div()
        .h(px(26.0))
        .px(px(6.0))
        .flex()
        .items_center()
        .gap(px(2.0))
        .border_1()
        .border_color(if search_focused { c_accent } else { c_line })
        .bg(c_bg)
        .cursor_pointer()
        .child(
            div()
                .text_color(if search_is_ph { c_muted } else { c_fg })
                .child(search_text),
        )
        .children(search_focused.then(|| div().w(px(1.0)).h(px(14.0)).bg(c_accent)))
        .on_mouse_down(MouseButton::Left, move |_e: &MouseDownEvent, _w, cx| {
            st_search.update(cx, |s, cx| {
                s.set_filter_focus(FilterInput::Search);
                cx.notify();
            });
        });

    // --- (Select All) + value checklist ------------------------------------
    let st_all = state.clone();
    let select_all_row = div()
        .id("filter-select-all")
        .h(px(24.0))
        .flex()
        .items_center()
        .gap(px(6.0))
        .px(px(4.0))
        .rounded(px(4.0))
        .cursor_pointer()
        .hover(move |style| style.bg(c_hover))
        .child(checkbox(all_checked))
        .child(crate::localization::text(
            "datatable.grid.filter_panel.select_all",
        ))
        .on_mouse_down(MouseButton::Left, move |_e: &MouseDownEvent, _w, cx| {
            st_all.update(cx, |s, cx| {
                s.toggle_filter_select_all();
                cx.notify();
            });
        });

    let mut value_rows: Vec<gpui::AnyElement> = Vec::new();
    for (idx, row) in shown_values {
        let st_val = state.clone();
        value_rows.push(
            div()
                .id(("filter-value", idx))
                .h(px(22.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .px(px(4.0))
                .rounded(px(4.0))
                .cursor_pointer()
                .hover(move |style| style.bg(c_hover))
                .child(checkbox(row.checked))
                .child(div().text_color(c_fg).child(row.label))
                .on_mouse_down(MouseButton::Left, move |_e: &MouseDownEvent, _w, cx| {
                    st_val.update(cx, |s, cx| {
                        s.toggle_filter_value(idx);
                        cx.notify();
                    });
                })
                .into_any_element(),
        );
    }
    let truncated = visible_count > FILTER_PANEL_MAX_ROWS;
    let value_list = div()
        .id("filter-value-list")
        .flex()
        .flex_col()
        .max_h(px(180.0))
        .overflow_y_scroll()
        .children(value_rows)
        .children(truncated.then(|| {
            div()
                .text_color(c_muted)
                .text_size(px(11.0))
                .child(crate::localization::text(
                    "datatable.grid.filter_panel.refine_search",
                ))
        }));

    // --- Clear (left, disabled when no active filter) + Close (right) -----
    let st_clear = state.clone();
    let st_close = state.clone();
    let clear_bg = if filter_active { c_hover } else { c_bg };
    let clear_fg = if filter_active { c_fg } else { c_muted };
    let clear_border = if filter_active { c_line } else { c_muted };
    let buttons_row = div()
        .flex()
        .gap(px(6.0))
        .child(
            div()
                .flex_1()
                .h(px(28.0))
                .flex()
                .items_center()
                .justify_center()
                .border_1()
                .border_color(clear_border)
                .bg(clear_bg)
                .text_color(clear_fg)
                .cursor_pointer()
                .child(crate::localization::text(
                    "datatable.grid.filter_panel.clear_filter",
                ))
                .on_mouse_down(MouseButton::Left, move |_e: &MouseDownEvent, _w, cx| {
                    if !filter_active {
                        return;
                    }
                    st_clear.update(cx, |s, cx| {
                        s.clear_filter_panel();
                        cx.notify();
                    });
                }),
        )
        .child(
            div()
                .flex_1()
                .h(px(28.0))
                .flex()
                .items_center()
                .justify_center()
                .border_1()
                .border_color(c_line)
                .bg(c_hover)
                .cursor_pointer()
                .child(crate::localization::text(
                    "datatable.grid.filter_panel.close",
                ))
                .on_mouse_down(MouseButton::Left, move |_e: &MouseDownEvent, _w, cx| {
                    st_close.update(cx, |s, cx| {
                        s.close_filter_panel();
                        cx.notify();
                    });
                }),
        );

    let panel_body = div()
        .flex()
        .flex_col()
        .w(px(FILTER_PANEL_WIDTH))
        .p(px(10.0))
        .gap(px(8.0))
        .bg(c_bg)
        .border_1()
        .border_color(c_line)
        .text_color(c_fg)
        .text_size(px(13.0))
        .child(
            div()
                .text_color(c_muted)
                .text_size(px(11.0))
                .child(crate::localization::text(
                    "datatable.grid.filter_panel.sort_heading",
                )),
        )
        .child(sort_row)
        .child(
            div()
                .text_color(c_muted)
                .text_size(px(11.0))
                .child(crate::localization::text(
                    "datatable.grid.filter_panel.filter_heading",
                )),
        )
        .child(op_button)
        .children(op_menu)
        .children(operands)
        .child(search_box)
        .child(select_all_row)
        .child(value_list)
        .child(buttons_row);

    let st_backdrop = state.clone();
    let overlay = deferred(
        anchored()
            .anchor(Anchor::BottomLeft)
            .position(point(px(abs_x), px(abs_y)))
            .child(
                div()
                    .occlude()
                    .child(crate::grid::motion::pop_in(
                        panel_body,
                        "grid-filter-panel",
                        animations,
                    ))
                    .on_mouse_down_out(move |_e: &MouseDownEvent, _window, cx| {
                        st_backdrop.update(cx, |s, cx| {
                            if s.filter_panel.is_some() {
                                s.close_filter_panel();
                                cx.notify();
                            }
                        });
                    }),
            ),
    )
    .with_priority(CONTEXT_MENU_PRIORITY);

    Some(overlay)
}

/// Build the header-tooltip overlay: a small `deferred` + `anchored` card
/// just below the header row at the pointer's x, shown once the pointer has
/// rested on a header for the process-wide tooltip delay and the host
/// configured `ColumnOverride::header_tooltip` text for that column. Hidden
/// while a context menu, filter popover, or busy scrim owns the surface.
pub(super) fn render_header_tooltip_overlay(
    state: &Entity<GridState>,
    cx: &mut Context<SqllyDataTable>,
) -> Option<impl IntoElement> {
    let s = state.read(cx);
    if s.context_menu.is_some() || s.filter_panel.is_some() || s.busy.is_some() {
        return None;
    }
    let (_col, text) = s.header_tooltip_ready()?;
    let text = text.to_string();
    let theme = s.theme.clone();
    let pos = s.last_mouse_pos?;
    let x = f32::from(pos.x) + 6.0;
    let y = f32::from(s.bounds.origin.y) + s.header_height + 4.0;

    let overlay = deferred(
        anchored().position(point(px(x), px(y))).child(
            div()
                .px(px(8.0))
                .py(px(5.0))
                .max_w(px(420.0))
                .rounded(px(4.0))
                .bg(theme.menu_bg)
                .border_1()
                .border_color(theme.grid_line)
                .text_color(theme.menu_fg)
                .text_size(px(12.0))
                .child(text),
        ),
    );
    Some(overlay)
}

/// Renders the loading overlay while a background task runs. Returns `None`
/// when the grid is not busy. Painted as an absolute, input-occluding scrim
/// over the whole grid area with a centered card showing the task label and a
/// progress bar (determinate when progress is known, otherwise an animated
/// indeterminate bar).
pub(super) fn render_busy_overlay(
    state: &Entity<GridState>,
    cx: &mut Context<SqllyDataTable>,
) -> Option<impl IntoElement> {
    let s = state.read(cx);
    let busy = s.busy.clone()?;
    let theme = s.theme.clone();
    let animations = s.config.animations;
    let track = theme.grid_line;
    let accent = theme.sort_indicator;

    let bar: gpui::AnyElement = if let Some(p) = busy.progress {
        let p = p.clamp(0.0, 1.0);
        div()
            .h_full()
            .w(relative(p))
            .rounded(px(3.0))
            .bg(accent)
            .into_any_element()
    } else {
        div()
            .h_full()
            .w(relative(0.3))
            .rounded(px(3.0))
            .bg(accent)
            .with_animation(
                "busy-indeterminate",
                Animation::new(std::time::Duration::from_millis(900))
                    .repeat()
                    .with_easing(pulsating_between(0.15, 0.85)),
                |el, delta| el.w(relative(delta)),
            )
            .into_any_element()
    };

    let card = div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .p(px(16.0))
        .min_w(px(220.0))
        .rounded(px(8.0))
        .bg(theme.menu_bg)
        .border_1()
        .border_color(theme.grid_line)
        .child(
            div()
                .text_color(theme.menu_fg)
                .text_size(px(14.0))
                .child(busy.label.clone()),
        )
        .child(
            div()
                .w_full()
                .h(px(6.0))
                .rounded(px(3.0))
                .bg(track)
                .child(bar),
        );

    let overlay = div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme.overlay_scrim)
        .child(card);

    Some(crate::grid::motion::fade_in(
        overlay,
        "grid-busy-overlay",
        crate::grid::motion::SCRIM_ENTER_MS,
        animations,
    ))
}
