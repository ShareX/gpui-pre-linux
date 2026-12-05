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
//! one maximizes a window that fast after resizing it. A window manager sends each geometry
//! twice (a real `ConfigureNotify` and a synthetic one in root coordinates), and GPUI turns
//! the pair into two different bounds (a resize keeps the old origin), so a maximize that
//! sends its geometry first leaves more than one maximized placement. The tracker keeps every
//! normal placement with the time it was first seen and, when the state follows a geometry,
//! goes back to the one the window had [`SAME_CHANGE`] before. A window dragged to a screen
//! edge that the window manager maximizes goes back to where the drag was then.

use gpui::{Bounds, Pixels, WindowBounds};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How close a configure and a state change must be to belong to one maximize or restore.
pub(crate) const SAME_CHANGE: Duration = Duration::from_millis(250);

/// How long a restored window waits for its normal geometry before the geometry it has is
/// taken as normal (a window manager that restores without resizing).
pub(crate) const GEOMETRY_WAIT: Duration = Duration::from_secs(1);

/// The most normal placements kept (a drag sends many).
const KEPT: usize = 64;

/// A window's bounds: as `window_bounds()` reports them, and as `inner_window_bounds()` does
/// (without the client-side decoration insets).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Placement {
    pub outer: Bounds<Pixels>,
    pub inner: Bounds<Pixels>,
}

#[derive(Debug, Default)]
pub(crate) struct Restore {
    /// Normal placements, oldest first, with when each was first seen (`None`: before any
    /// configure, or set by the app). The last one is where the window goes back to. Only the
    /// newest that is older than [`SAME_CHANGE`] and the ones after it are kept.
    normals: VecDeque<(Placement, Option<Instant>)>,
    /// The time of the last configure, and whether it was taken as normal.
    configured: Option<(Instant, bool)>,
    /// The last state reported: maximized (both ways) or full screen.
    zoomed: bool,
    /// When the window was restored, while its normal geometry hasn't come yet.
    awaiting_geometry: Option<Instant>,
}

fn old(at: Option<Instant>, now: Instant) -> bool {
    at.is_none_or(|at| now.saturating_duration_since(at) > SAME_CHANGE)
}

impl Restore {
    fn normal(&self) -> Option<Placement> {
        self.normals.back().map(|(p, _)| *p)
    }

    /// `placement` is the normal placement from `at` on.
    fn push(&mut self, placement: Placement, at: Option<Instant>, now: Instant) {
        if self.normal() == Some(placement) {
            return;
        }
        self.normals.push_back((placement, at));
        while self.normals.len() > KEPT || self.normals.get(1).is_some_and(|(_, at)| old(*at, now))
        {
            self.normals.pop_front();
        }
    }

    /// The normal placement is `placement`, whatever came before.
    fn set(&mut self, placement: Placement) {
        self.normals.clear();
        self.normals.push_back((placement, None));
    }

    fn awaiting(&self, now: Instant) -> bool {
        self.awaiting_geometry
            .is_some_and(|at| now.saturating_duration_since(at) <= GEOMETRY_WAIT)
    }

    /// The window was configured from `before` to `placement`.
    pub fn configured(&mut self, before: Placement, placement: Placement, now: Instant) {
        self.awaiting_geometry = None;
        let normal = !self.zoomed;
        if normal {
            // The first configure: where the window was created is its normal placement.
            if self.normals.is_empty() {
                self.normals.push_back((before, None));
            }
            // The same geometry again (the real and the synthetic configure) keeps its time.
            self.push(placement, Some(now), now);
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
                // The configures just before were the maximized geometry, taken as normal: go
                // back to the placement from before them.
                if let Some((_, true)) = recent
                    && let Some(i) = self.normals.iter().rposition(|(_, at)| old(*at, now))
                {
                    self.normals.truncate(i + 1);
                }
                // Never configured: the window is still where it was created.
                if self.normals.is_empty() {
                    self.normals.push_back((current, None));
                }
                self.awaiting_geometry = None;
            }
            (true, false) => match recent {
                // The normal geometry came first.
                Some((_, false)) => {
                    self.push(current, Some(now), now);
                    self.awaiting_geometry = None;
                }
                _ => self.awaiting_geometry = self.normal().map(|_| now),
            },
            _ => {}
        }
        if was != zoomed {
            self.configured = None;
        }
    }

    /// The app is about to maximize or full screen the window, which is normal now at `current`.
    pub fn zooming(&mut self, current: Placement, now: Instant) {
        if !self.zoomed && !self.awaiting(now) {
            self.set(current);
            self.configured = None;
        }
    }

    /// The placement the window goes back to, or `current` when none was seen.
    pub fn restore(&self, current: Placement) -> Placement {
        self.normal().unwrap_or(current)
    }

    /// The bounds of a window that isn't maximized or full screen: `current`, or the restore
    /// bounds while the window waits for its normal geometry (up to [`GEOMETRY_WAIT`]).
    pub fn windowed(&self, current: Placement, now: Instant) -> Placement {
        if self.awaiting(now) {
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
        now: Instant,
    ) -> WindowBounds {
        let pick = |p: Placement| if inner { p.inner } else { p.outer };
        if fullscreen {
            WindowBounds::Fullscreen(pick(self.restore(current)))
        } else if maximized {
            WindowBounds::Maximized(pick(self.restore(current)))
        } else {
            WindowBounds::Windowed(pick(self.windowed(current, now)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px, size};

    fn at(x: f32, y: f32, w: f32, h: f32) -> Placement {
        let outer = Bounds::new(point(px(x), px(y)), size(px(w), px(h)));
        Placement {
            outer,
            inner: outer,
        }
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
            r.window_bounds(p(MAX), true, false, false, ms(t, 99_000)),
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
            r.window_bounds(p(MAX), true, false, false, ms(t, 99_000)),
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
        r.zooming(p(NORMAL), t);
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
            r.window_bounds(p(MAX), false, false, false, ms(t, 3001)),
            WindowBounds::Windowed(p(NORMAL).outer)
        );
        let moved = at(120.0, 90.0, 800.0, 600.0);
        conf(&mut r, moved, ms(t, 3003));
        assert_eq!(
            r.window_bounds(moved, false, false, false, ms(t, 99_000)),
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
            r.window_bounds(back, false, false, false, ms(t, 99_000)),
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
        r.zooming(p(NORMAL), t);
        r.state(true, p(NORMAL), ms(t, 10));
        conf(&mut r, p(MAX), ms(t, 12));
        assert_eq!(
            r.window_bounds(p(MAX), false, true, false, ms(t, 99_000)),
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
            r.window_bounds(p(MAX), true, false, true, ms(t, 99_000)),
            WindowBounds::Maximized(inner)
        );
        assert_eq!(
            r.window_bounds(p(MAX), true, false, false, ms(t, 99_000)),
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
            r.window_bounds(p(MAX), true, false, false, Instant::now()),
            WindowBounds::Maximized(p(MAX).outer)
        );
    }

    /// What GPUI makes of a window manager's real and synthetic configure for one geometry:
    /// the real one resizes and keeps the old origin, the synthetic one moves.
    fn conf_pair(r: &mut Restore, from: Placement, to: Placement, now: Instant) {
        let resized = at(
            from.outer.origin.x.into(),
            from.outer.origin.y.into(),
            to.outer.size.width.into(),
            to.outer.size.height.into(),
        );
        r.configured(from, resized, now);
        r.configured(resized, to, now + Duration::from_millis(1));
    }

    #[test]
    fn maximized_with_a_real_and_a_synthetic_configure_first() {
        // The review probe: 440,300 400x300, real configure, synthetic configure, state, all
        // within 3 ms.
        let t = Instant::now();
        let normal = at(440.0, 300.0, 400.0, 300.0);
        let mut r = Restore::default();
        r.configured(normal, normal, t);
        conf_pair(&mut r, normal, p(MAX), ms(t, 5000));
        r.state(true, p(MAX), ms(t, 5003));
        assert_eq!(r.restore(p(MAX)), normal);
        assert_eq!(
            r.window_bounds(p(MAX), true, false, false, ms(t, 5004)),
            WindowBounds::Maximized(normal.outer)
        );
    }

    #[test]
    fn maximized_with_a_configure_pair_first_and_a_late_state() {
        let t = Instant::now();
        let mut r = opened(t);
        conf_pair(&mut r, p(NORMAL), p(MAX), ms(t, 5000));
        r.state(true, p(MAX), ms(t, 5150));
        assert_eq!(r.restore(p(MAX)), p(NORMAL));
    }

    #[test]
    fn restored_with_state_first_then_a_configure_pair() {
        let t = Instant::now();
        let mut r = opened(t);
        r.state(true, p(NORMAL), ms(t, 1000));
        conf_pair(&mut r, p(NORMAL), p(MAX), ms(t, 1002));
        r.state(false, p(MAX), ms(t, 3000));
        conf_pair(&mut r, p(MAX), p(NORMAL), ms(t, 3002));
        assert_eq!(r.restore(p(NORMAL)), p(NORMAL));
        // Maximized again later, geometry first: back to the normal placement, not to the
        // real configure's mix of the maximized origin and the normal size.
        conf_pair(&mut r, p(NORMAL), p(MAX), ms(t, 9000));
        r.state(true, p(MAX), ms(t, 9002));
        assert_eq!(r.restore(p(MAX)), p(NORMAL));
    }

    #[test]
    fn restored_without_new_geometry_reports_where_it_is_after_the_wait() {
        let t = Instant::now();
        let mut r = opened(t);
        r.state(true, p(NORMAL), ms(t, 1000));
        conf(&mut r, p(MAX), ms(t, 1002));
        r.state(false, p(MAX), ms(t, 3000));
        assert_eq!(r.windowed(p(MAX), ms(t, 3100)), p(NORMAL));
        assert_eq!(
            r.windowed(
                p(MAX),
                ms(t, 3000) + GEOMETRY_WAIT + Duration::from_millis(1)
            ),
            p(MAX)
        );
    }

    #[test]
    fn zooming_while_waiting_for_the_restored_geometry_keeps_the_restore_bounds() {
        let t = Instant::now();
        let mut r = opened(t);
        r.state(true, p(NORMAL), ms(t, 1000));
        conf(&mut r, p(MAX), ms(t, 1002));
        r.state(false, p(MAX), ms(t, 3000));
        r.zooming(p(MAX), ms(t, 3010));
        assert_eq!(r.restore(p(MAX)), p(NORMAL));
        // The window manager never resized it: after the wait, where it is counts.
        r.zooming(
            p(MAX),
            ms(t, 3000) + GEOMETRY_WAIT + Duration::from_millis(1),
        );
        assert_eq!(r.restore(p(MAX)), p(MAX));
    }

    #[test]
    fn dragged_to_an_edge_and_maximized_goes_back_to_where_the_drag_was_shortly_before() {
        let t = Instant::now();
        let mut r = opened(t);
        let drag = |n: u64| at(100.0 + n as f32, 80.0 - n as f32 / 10.0, 800.0, 600.0);
        for n in (4000..=4950).step_by(50) {
            conf(&mut r, drag(n - 4000), ms(t, n));
        }
        conf_pair(&mut r, drag(950), p(MAX), ms(t, 5000));
        r.state(true, p(MAX), ms(t, 5002));
        // The newest placement seen more than SAME_CHANGE before the state.
        assert_eq!(r.restore(p(MAX)), drag(750));
    }

    #[test]
    fn a_long_drag_keeps_few_placements() {
        let t = Instant::now();
        let mut r = opened(t);
        for n in 0..1000u64 {
            conf(
                &mut r,
                at(n as f32, 0.0, 800.0, 600.0),
                ms(t, 1000 + n * 10),
            );
        }
        assert!(r.normals.len() <= 27, "{}", r.normals.len());
    }
}
