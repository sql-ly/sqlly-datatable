//! Scrolling: content extent, wheel input and scroll physics, paced
//! repaints, and scrollbar geometry and dragging.

use super::*;

impl GridState {
    pub(super) fn content_size(&self) -> (f32, f32) {
        let cw: f32 = self.display_content_width();
        let ch = self.display_row_count() as f32 * self.row_height;
        (cw, ch)
    }

    pub(crate) fn max_scroll(&self) -> (f32, f32) {
        let (cw, ch) = self.content_size();
        let (rw, rh) = self.scrollbar_reserved();
        let vw: f32 = self.bounds.size.width.into();
        let vh: f32 = self.bounds.size.height.into();
        let frozen_w = self.frozen_width();
        let vw = (vw - self.row_header_width - rw - frozen_w).max(0.0);
        let vh = vh - self.header_height - rh;
        let scrollable_w = (cw - frozen_w).max(0.0);
        ((scrollable_w - vw).max(0.0), (ch - vh).max(0.0))
    }

    /// Route a wheel event through the scroll physics: normal scrolling plus
    /// macOS-style rubber-band overscroll (trackpad) and smooth glide
    /// (discrete wheel). `delta` is in px with the existing sign convention
    /// (`new = scroll - delta`); `precise` is true for pixel-precise deltas.
    pub(crate) fn handle_wheel(&mut self, delta: (f32, f32), precise: bool, phase: TouchPhase) {
        let (mx, my) = self.max_scroll();
        let s = self.scroll_handle.offset();
        let (nx, ny) = self.scroll_physics.on_wheel(
            delta,
            precise,
            phase,
            (f32::from(s.x), f32::from(s.y)),
            (mx, my),
            self.config.animations,
            scroll_now(),
        );
        self.scroll_handle.set_offset(Point {
            x: px(nx),
            y: px(ny),
        });
        if self.drag_start.is_some() {
            self.handle_scroll_drag();
        }
    }

    /// How long the widget should wait before repainting for the scroll
    /// input just applied: `None` means repaint now. Paces repaints to
    /// `config.scroll_repaint_interval` — the first event of a burst paints
    /// immediately and the ones inside the interval wait for its end, so a
    /// 120 Hz event stream paints at the configured rate while the scroll
    /// offset itself always reflects the latest event.
    pub(crate) fn scroll_repaint_delay(&mut self) -> Option<std::time::Duration> {
        let interval = self.config.scroll_repaint_interval?;
        let now = scroll_now();
        if let Some(last) = self.last_scroll_notify {
            let since = now.saturating_duration_since(last);
            if since < interval {
                return Some(interval - since);
            }
        }
        self.last_scroll_notify = Some(now);
        None
    }

    /// Request a repaint for scroll input or scroll physics: immediately when
    /// unpaced, otherwise at most once per `config.scroll_repaint_interval`,
    /// with one deferred notify covering every request inside the interval.
    pub(crate) fn request_scroll_repaint(&mut self, cx: &mut gpui::Context<Self>) {
        match self.scroll_repaint_delay() {
            None => cx.notify(),
            Some(_) if self.scroll_notify_pending => {}
            Some(delay) => {
                self.scroll_notify_pending = true;
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(delay).await;
                    let _ = this.update(cx, |s, cx| {
                        s.scroll_notify_pending = false;
                        s.last_scroll_notify = Some(scroll_now());
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    /// Advance the scroll physics one frame (bounce-back springs and wheel
    /// glide). Returns `(changed, active)`: `changed` says something visible
    /// moved (repaint), `active` says more frames are needed. A held rubber
    /// pull is active-but-unchanged — the widget's timer loop keeps ticking
    /// for the release watchdog without repainting a static frame.
    pub(crate) fn step_scroll_physics(&mut self) -> (bool, bool) {
        let (mx, my) = self.max_scroll();
        let s = self.scroll_handle.offset();
        let before = (f32::from(s.x), f32::from(s.y));
        let before_shift = self.scroll_overscroll_shift();
        let ((nx, ny), active) = self.scroll_physics.step(before, (mx, my), scroll_now());
        self.scroll_handle.set_offset(Point {
            x: px(nx),
            y: px(ny),
        });
        let changed = (nx, ny) != before || self.scroll_overscroll_shift() != before_shift;
        (changed, active)
    }

    /// Displayed overscroll translation for paint, in px added to the grid's
    /// paint origin.
    pub(crate) fn scroll_overscroll_shift(&self) -> (f32, f32) {
        self.scroll_physics.display_shift((
            f32::from(self.bounds.size.width),
            f32::from(self.bounds.size.height),
        ))
    }

    /// Re-clamp the scroll offset after the grid's layout bounds change
    /// (e.g. the host resizes the area allocated to the grid). Without this
    /// the offset can sit beyond the new maximum until the next scroll event,
    /// leaving the painted rows and scrollbar geometry stale. Called only
    /// when bounds actually change, so it adds no per-frame cost.
    pub(crate) fn clamp_scroll_to_bounds(&mut self) {
        let (mx, my) = self.max_scroll();
        let s = self.scroll_handle.offset();
        let nx = f32::from(s.x).clamp(0.0, mx);
        let ny = f32::from(s.y).clamp(0.0, my);
        if nx != f32::from(s.x) || ny != f32::from(s.y) {
            self.scroll_handle.set_offset(Point {
                x: px(nx),
                y: px(ny),
            });
        }
    }

    pub(super) fn scrollbar_reserved(&self) -> (f32, f32) {
        let (cw, ch) = self.content_size();
        let vw: f32 = self.bounds.size.width.into();
        let vh: f32 = self.bounds.size.height.into();
        let vw = vw - self.row_header_width;
        let vh = vh - self.header_height;
        let reserved_w = if ch > vh { SCROLLBAR_SIZE } else { 0.0 };
        let reserved_h =
            if (cw - self.frozen_width()).max(0.0) > (vw - self.frozen_width()).max(0.0) {
                SCROLLBAR_SIZE
            } else {
                0.0
            };
        (reserved_w, reserved_h)
    }

    pub(super) fn vbar_geom(&self) -> Option<(f32, f32, f32, f32, f32)> {
        let (_, ch) = self.content_size();
        let (_, rh) = self.scrollbar_reserved();
        let vh: f32 = self.bounds.size.height.into();
        let vh = vh - self.header_height - rh;
        if ch <= vh {
            return None;
        }
        // Grid-relative track geometry (matches the grid-relative mouse coords
        // passed to `scroll_to_vbar`).
        let sw: f32 = self.bounds.size.width.into();
        let sh: f32 = self.bounds.size.height.into();
        let track_x = sw - SCROLLBAR_SIZE;
        let track_y = self.header_height;
        let track_h = sh - self.header_height - rh;
        let thumb_h = ((track_h * (vh / ch)).max(20.0)).min(track_h);
        Some((track_x, track_y, SCROLLBAR_SIZE, track_h, thumb_h))
    }

    pub(super) fn hbar_geom(&self) -> Option<(f32, f32, f32, f32, f32)> {
        let (cw, _) = self.content_size();
        let (rw, _) = self.scrollbar_reserved();
        let vw: f32 = self.bounds.size.width.into();
        let vw = vw - self.row_header_width - rw;
        if cw <= vw {
            return None;
        }
        // Grid-relative track geometry (matches the grid-relative mouse coords
        // passed to `scroll_to_hbar`).
        let sw: f32 = self.bounds.size.width.into();
        let sh: f32 = self.bounds.size.height.into();
        let track_x = self.row_header_width;
        let track_y = sh - SCROLLBAR_SIZE;
        let track_w = sw - self.row_header_width - rw;
        let thumb_w = ((track_w * (vw / cw)).max(20.0)).min(track_w);
        Some((track_x, track_y, track_w, SCROLLBAR_SIZE, thumb_w))
    }

    pub(crate) fn scroll_to_vbar(&mut self, mouse_y: f32) {
        // A thumb drag is direct position control: cancel any wheel glide or
        // bounce so stale physics can't fight the pointer.
        self.scroll_physics.reset();
        if let Some((_, track_y, _, track_h, thumb_h)) = self.vbar_geom() {
            let (_, max_y) = self.max_scroll();
            let range = (track_h - thumb_h).max(0.0);
            let rel = (mouse_y - track_y - thumb_h * 0.5).clamp(0.0, range);
            let frac = if range > 0.0 { rel / range } else { 0.0 };
            let new_y = frac * max_y;
            let x = self.scroll_handle.offset().x;
            self.scroll_handle.set_offset(Point { x, y: px(new_y) });
        }
    }

    pub(crate) fn scroll_to_hbar(&mut self, mouse_x: f32) {
        self.scroll_physics.reset();
        if let Some((track_x, _, track_w, _, thumb_w)) = self.hbar_geom() {
            let (max_x, _) = self.max_scroll();
            let range = (track_w - thumb_w).max(0.0);
            let rel = (mouse_x - track_x - thumb_w * 0.5).clamp(0.0, range);
            let frac = if range > 0.0 { rel / range } else { 0.0 };
            let new_x = frac * max_x;
            let y = self.scroll_handle.offset().y;
            self.scroll_handle.set_offset(Point { x: px(new_x), y });
        }
    }

    pub(crate) fn scroll_one_edge_tick(&mut self, dx: f32, dy: f32) {
        let (mx, my) = self.max_scroll();
        let s = self.scroll_handle.offset();
        let new_x: f32 = (f32::from(s.x) + dx).clamp(0.0, mx);
        let new_y: f32 = (f32::from(s.y) + dy).clamp(0.0, my);
        self.scroll_handle.set_offset(Point {
            x: px(new_x),
            y: px(new_y),
        });
    }
}
