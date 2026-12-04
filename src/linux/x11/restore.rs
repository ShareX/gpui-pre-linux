// ShareX patch: ShareX-Rust #803 (whole file)
//! The bounds an X11 window goes back to when it stops being maximized or full screen, for
//! `window_bounds()`'s `Maximized(restore)` and `Fullscreen(restore)`. X11 has no restore
//! rectangle: the window manager sends the new geometry (`ConfigureNotify`) and the new state
//! (`_NET_WM_STATE`) as separate events, in either order. So the tracker keeps the bounds seen
//! while the window was normal and settles the two orders:
//!
//! - maximized by the app (`zoom`, `toggle_fullscreen`): the bounds at that moment, exactly;
//! - geometry before state: a configure that comes shortly before the window turns maximized
//!   was the maximized geometry, so the normal bounds before it stay;
//! - state before geometry: a configure while maximized isn't normal;
//! - restored, state before geometry: until the next configure the window is still at its
//!   maximized geometry, so the restore bounds are reported as its bounds;
//! - restored, geometry before state: the configure that came shortly before is the normal one.
//!
//! "Shortly" is [`SAME_CHANGE`]: a window manager sends both within a few milliseconds, and no
//! one maximizes a window that fast after resizing it.

use gpui::{Bounds, Pixels, WindowBounds};
use std::time::{Duration, Instant};

/// How close a configure and a state change must be to belong to one maximize or restore.
pub(crate) const SAME_CHANGE: Duration = Duration::from_millis(250);

/// A window's bounds: as `window_bounds()` reports them, and as `inner_window_bounds()` does
/// (without the client-side decoration insets).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Placement {
    pub outer: Bounds<Pixels>,
    pub inner: Bounds<Pixels>,
}

#[derive(Debug, Default)]
pub(crate) struct Restore {
    /// The last normal placement.
    normal: Option<Placement>,
    /// The normal placement before the last configure, for a configure that turns out to be
    /// the maximized geometry.
    previous: Option<Placement>,
    /// The time of the last configure, and whether it was taken as normal.
    configured: Option<(Instant, bool)>,
    /// The last state reported: maximized (both ways) or full screen.
    zoomed: bool,
    /// The window was restored and its normal geometry hasn't come yet.
    awaiting_geometry: bool,
}

impl Restore {
    /// The window was configured from `before` to `placement`.
    pub fn configured(&mut self, before: Placement, placement: Placement, now: Instant) {
        self.awaiting_geometry = false;
        let normal = !self.zoomed;
        // The same geometry again (X11 sends a real and a synthetic ConfigureNotify for one change) keeps the one
        // before it.
        if normal && self.normal != Some(placement) {
            // The first configure: where the window was created is its normal placement.
            self.previous = self.normal.or(Some(before));
            self.normal = Some(placement);
        }
        self.configured = Some((now, normal));
    }

    /// The window's state changed to `zoomed` (maximized or full screen) or not; `current` is
    /// where it is now.
    pub fn state(&mut self, zoomed: bool, current: Placement, now: Instant) {
        let was = std::mem::replace(&mut self.zoomed, zoomed);
        let recent = self
            .configured
            .filter(|(at, _)| now.saturating_duration_since(*at) <= SAME_CHANGE);
        match (was, zoomed) {
            (false, true) => {
                // The configure just before was the maximized geometry, taken as normal.
                if let Some((_, true)) = recent
                    && self.normal == Some(current)
                    && self.previous.is_some()
                {
                    self.normal = self.previous;
                }
                // Never configured: the window is still where it was created.
                if self.normal.is_none() {
                    self.normal = Some(current);
                }
                self.awaiting_geometry = false;
            }
            (true, false) => match recent {
                // The normal geometry came first.
                Some((_, false)) => {
                    self.previous = self.normal;
                    self.normal = Some(current);
                    self.awaiting_geometry = false;
                }
                _ => self.awaiting_geometry = self.normal.is_some(),
            },
            _ => {}
        }
        if was != zoomed {
            self.configured = None;
        }
    }

    /// The app is about to maximize or full screen the window, which is normal now at `current`.
    pub fn zooming(&mut self, current: Placement) {
        if !self.zoomed && !self.awaiting_geometry {
            self.previous = self.normal;
            self.normal = Some(current);
            self.configured = None;
        }
    }

    /// The placement the window goes back to, or `current` when none was seen.
    pub fn restore(&self, current: Placement) -> Placement {
        self.normal.unwrap_or(current)
    }

    /// The bounds of a window that isn't maximized or full screen: `current`, or the restore
    /// bounds while the window waits for its normal geometry.
    pub fn windowed(&self, current: Placement) -> Placement {
        if self.awaiting_geometry {
            self.restore(current)
        } else {
            current
        }
    }

    /// `window_bounds()` (or `inner_window_bounds()` with `inner`).
    pub fn window_bounds(
        &self,
        current: Placement,
        maximized: bool,
        fullscreen: bool,
        inner: bool,
    ) -> WindowBounds {
        let pick = |p: Placement| if inner { p.inner } else { p.outer };
        if fullscreen {
            WindowBounds::Fullscreen(pick(self.restore(current)))
        } else if maximized {
            WindowBounds::Maximized(pick(self.restore(current)))
        } else {
            WindowBounds::Windowed(pick(self.windowed(current)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px, size};

    fn at(x: f32, y: f32, w: f32, h: f32) -> Placement {
        let outer = Bounds::new(point(px(x), px(y)), size(px(w), px(h)));
        Placement { outer, inner: outer }
    }

    const NORMAL: (f32, f32, f32, f32) = (100.0, 80.0, 800.0, 600.0);
    const MAX: (f32, f32, f32, f32) = (0.0, 0.0, 1280.0, 900.0);

    fn p(b: (f32, f32, f32, f32)) -> Placement {
        at(b.0, b.1, b.2, b.3)
    }

    fn opened(t: Instant) -> Restore {
        let mut r = Restore::default();
        r.configured(p(NORMAL), p(NORMAL), t);
        r
    }

    /// A configure after the first, which leaves `before` unused.
    fn conf(r: &mut Restore, placement: Placement, now: Instant) {
        r.configured(placement, placement, now);
    }

    fn ms(t: Instant, n: u64) -> Instant {
        t + Duration::from_millis(n)
    }

    #[test]
    fn maximized_with_state_first() {
        let t = Instant::now();
        let mut r = opened(t);
        r.state(true, p(NORMAL), ms(t, 5000));
        conf(&mut r, p(MAX), ms(t, 5003));
        assert_eq!(
            r.window_bounds(p(MAX), true, false, false),
            WindowBounds::Maximized(p(NORMAL).outer)
        );
    }

    #[test]
    fn maximized_with_geometry_first() {
        let t = Instant::now();
        let mut r = opened(t);
        conf(&mut r, p(MAX), ms(t, 5000));
        r.state(true, p(MAX), ms(t, 5004));
        assert_eq!(
            r.window_bounds(p(MAX), true, false, false),
            WindowBounds::Maximized(p(NORMAL).outer)
        );
    }

    #[test]
    fn maximized_with_geometry_first_sent_twice() {
        let t = Instant::now();
        let mut r = opened(t);
        conf(&mut r, p(MAX), ms(t, 5000));
        conf(&mut r, p(MAX), ms(t, 5001));
        r.state(true, p(MAX), ms(t, 5150));
        assert_eq!(r.restore(p(MAX)), p(NORMAL));
    }

    #[test]
    fn a_resize_long_before_maximizing_is_kept() {
        let t = Instant::now();
        let mut r = opened(t);
        let resized = at(50.0, 50.0, 640.0, 480.0);
        conf(&mut r, resized, ms(t, 1000));
        // State first: the window is still at the resized bounds when it turns maximized.
        r.state(true, resized, ms(t, 4000));
        conf(&mut r, p(MAX), ms(t, 4002));
        assert_eq!(r.restore(p(MAX)), resized);
    }

    #[test]
    fn maximized_by_the_app() {
        let t = Instant::now();
        let mut r = opened(t);
        r.zooming(p(NORMAL));
        conf(&mut r, p(MAX), ms(t, 10));
        r.state(true, p(MAX), ms(t, 12));
        assert_eq!(r.restore(p(MAX)), p(NORMAL));
    }

    #[test]
    fn restored_with_state_first_reports_the_restore_bounds_until_the_geometry_comes() {
        let t = Instant::now();
        let mut r = opened(t);
        r.state(true, p(NORMAL), ms(t, 1000));
        conf(&mut r, p(MAX), ms(t, 1002));
        r.state(false, p(MAX), ms(t, 3000));
        assert_eq!(
            r.window_bounds(p(MAX), false, false, false),
            WindowBounds::Windowed(p(NORMAL).outer)
        );
        let moved = at(120.0, 90.0, 800.0, 600.0);
        conf(&mut r, moved, ms(t, 3003));
        assert_eq!(
            r.window_bounds(moved, false, false, false),
            WindowBounds::Windowed(moved.outer)
        );
        assert_eq!(r.restore(moved), moved);
    }

    #[test]
    fn restored_with_geometry_first() {
        let t = Instant::now();
        let mut r = opened(t);
        r.state(true, p(NORMAL), ms(t, 1000));
        conf(&mut r, p(MAX), ms(t, 1002));
        let back = at(110.0, 85.0, 800.0, 600.0);
        conf(&mut r, back, ms(t, 3000));
        r.state(false, back, ms(t, 3003));
        assert_eq!(
            r.window_bounds(back, false, false, false),
            WindowBounds::Windowed(back.outer)
        );
        assert_eq!(r.restore(back), back);
    }

    #[test]
    fn maximized_again_after_a_restore_keeps_the_new_normal_bounds() {
        let t = Instant::now();
        let mut r = opened(t);
        conf(&mut r, p(MAX), ms(t, 1000));
        r.state(true, p(MAX), ms(t, 1001));
        r.state(false, p(MAX), ms(t, 2000));
        let back = at(110.0, 85.0, 700.0, 500.0);
        conf(&mut r, back, ms(t, 2002));
        conf(&mut r, p(MAX), ms(t, 6000));
        r.state(true, p(MAX), ms(t, 6001));
        assert_eq!(r.restore(p(MAX)), back);
    }

    #[test]
    fn full_screen_reports_the_restore_bounds() {
        let t = Instant::now();
        let mut r = opened(t);
        r.zooming(p(NORMAL));
        r.state(true, p(NORMAL), ms(t, 10));
        conf(&mut r, p(MAX), ms(t, 12));
        assert_eq!(
            r.window_bounds(p(MAX), false, true, false),
            WindowBounds::Fullscreen(p(NORMAL).outer)
        );
    }

    #[test]
    fn inner_bounds_come_from_the_same_placement() {
        let t = Instant::now();
        let outer = at(100.0, 80.0, 820.0, 620.0).outer;
        let inner = at(110.0, 90.0, 800.0, 600.0).outer;
        let mut r = Restore::default();
        conf(&mut r, Placement { outer, inner }, t);
        r.state(true, Placement { outer, inner }, ms(t, 1000));
        conf(&mut r, p(MAX), ms(t, 1001));
        assert_eq!(
            r.window_bounds(p(MAX), true, false, true),
            WindowBounds::Maximized(inner)
        );
        assert_eq!(
            r.window_bounds(p(MAX), true, false, false),
            WindowBounds::Maximized(outer)
        );
    }

    #[test]
    fn maximized_before_any_configure_restores_to_where_it_was_created() {
        let t = Instant::now();
        let mut r = Restore::default();
        // X11 keeps the origin on a resize-only configure.
        let grown = at(NORMAL.0, NORMAL.1, MAX.2, MAX.3);
        r.configured(p(NORMAL), grown, ms(t, 1000));
        r.state(true, grown, ms(t, 1002));
        assert_eq!(r.restore(grown), p(NORMAL));
    }

    #[test]
    fn maximized_state_first_before_any_configure() {
        let t = Instant::now();
        let mut r = Restore::default();
        r.state(true, p(NORMAL), ms(t, 1000));
        conf(&mut r, p(MAX), ms(t, 1002));
        assert_eq!(r.restore(p(MAX)), p(NORMAL));
    }

    #[test]
    fn a_window_never_seen_normal_restores_to_where_it_is() {
        let r = Restore::default();
        assert_eq!(
            r.window_bounds(p(MAX), true, false, false),
            WindowBounds::Maximized(p(MAX).outer)
        );
    }
}
