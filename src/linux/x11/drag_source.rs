//! ShareX patch (ShareX-Rust #422): the source side of XDND, for files dragged out of an app with
//! [`crate::linux::file_drag::start`].
//!
//! Upstream GPUI has no outbound drag on X11 (`can_start_external_drag` is false). This follows Avalonia's
//! `X11DragSource`, which the C# ShareX runs on: the drag rides the implicit grab of the button press that started it,
//! offers `text/uri-list` only, sends `XdndEnter` to the `XdndAware` window under the pointer (or its `XdndProxy`),
//! keeps one `XdndPosition` outstanding until its `XdndStatus` comes, defers a release that comes while one is
//! outstanding, sends `XdndDrop` only when the target accepted and `XdndLeave` otherwise, and gives up when a status
//! or `XdndFinished` doesn't come within 5 seconds. Control asks for copy, Shift for move and Alt for link, within the
//! actions the app allows; with none held, copy is offered first.
//!
//! [`XdndSource`] is the protocol without the X connection: events go in, the messages to send come out.

/// The XDND version this source speaks.
pub(crate) const XDND_VERSION: u32 = 5;

/// The oldest XDND version a target may speak for this source to talk to it.
pub(crate) const MIN_XDND_VERSION: u32 = 3;

pub(crate) use crate::linux::file_drag::DragActions;

/// An XDND action, as the source names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Copy,
    Move,
    Link,
}

/// The modifier keys held during the drag, which choose the action.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Keys {
    pub control: bool,
    pub shift: bool,
    pub alt: bool,
}

impl DragActions {
    fn allows(self, action: Action) -> bool {
        match self {
            DragActions::Copy => action == Action::Copy,
            DragActions::CopyOrMove => matches!(action, Action::Copy | Action::Move),
        }
    }

    /// The action offered with `keys` held (`XdndActionHelper.EffectsToAction` of the effective allowed effects):
    /// copy before move before link, among what the keys ask for (all of them with none held) and the app allows.
    pub(crate) fn action(self, keys: Keys) -> Option<Action> {
        let asked: &[Action] = if keys.control {
            &[Action::Copy]
        } else if keys.shift {
            &[Action::Move]
        } else if keys.alt {
            &[Action::Link]
        } else {
            &[Action::Copy, Action::Move, Action::Link]
        };
        asked.iter().copied().find(|a| self.allows(*a))
    }
}

/// A window that takes XDND drops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    /// The window under the pointer that has `XdndAware`, or whose proxy has it.
    pub window: u32,
    /// Where the messages go: its `XdndProxy`, or the window itself.
    pub message_window: u32,
    /// The version both sides speak.
    pub version: u32,
}

impl Target {
    /// Whether a message naming `window` comes from this target: the window itself, or its proxy, which some
    /// toolkits name instead.
    fn names(&self, window: u32) -> bool {
        window == self.window || window == self.message_window
    }
}

/// A message for the X connection to send, or the end of the drag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Out {
    Enter(Target),
    Position { target: Target, root: (i16, i16), time: u32, action: Option<Action> },
    Leave(Target),
    Drop { target: Target, time: u32 },
    /// The drag is over: `true` when a target took the drop.
    Done(bool),
    /// Start (or restart) the 5 second timer for the answer now awaited.
    StartTimer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingPosition {
    root: (i16, i16),
    time: u32,
    action: Option<Action>,
}

/// The source side of one XDND drag.
#[derive(Debug)]
pub(crate) struct XdndSource {
    actions: DragActions,
    target: Option<Target>,
    /// An `XdndPosition` was sent and its `XdndStatus` hasn't come.
    waiting_status: bool,
    /// The newest position, held back while a status is awaited.
    pending_position: Option<PendingPosition>,
    /// The release came while a status was awaited: the drop goes out (or not) once it comes.
    pending_drop: Option<u32>,
    /// The last status accepted the drop.
    allows_drop: bool,
    /// `XdndDrop` went out: only `XdndFinished` (or the timer) ends the drag now.
    dropped: bool,
    done: bool,
}

impl XdndSource {
    pub(crate) fn new(actions: DragActions) -> Self {
        XdndSource {
            actions,
            target: None,
            waiting_status: false,
            pending_position: None,
            pending_drop: None,
            allows_drop: false,
            dropped: false,
            done: false,
        }
    }

    /// Whether the drag is over.
    #[cfg(test)]
    pub(crate) fn is_done(&self) -> bool {
        self.done
    }

    /// Whether the target under the pointer accepted the drop at its last status.
    pub(crate) fn allows_drop(&self) -> bool {
        self.allows_drop
    }

    /// Whether the pointer is still held: before the release, the drag follows the pointer.
    pub(crate) fn follows_pointer(&self) -> bool {
        !self.done && !self.dropped && self.pending_drop.is_none()
    }

    /// The pointer moved to `root`, over `target` (found by the caller), with `keys` held.
    pub(crate) fn moved(&mut self, target: Option<Target>, root: (i16, i16), time: u32, keys: Keys) -> Vec<Out> {
        let mut out = Vec::new();
        if !self.follows_pointer() {
            return out;
        }
        if self.target.map(|t| t.window) != target.map(|t| t.window) {
            if let Some(old) = self.target {
                out.push(Out::Leave(old));
            }
            self.target = target;
            self.waiting_status = false;
            self.pending_position = None;
            self.allows_drop = false;
            if let Some(new) = target {
                out.push(Out::Enter(new));
            }
        }
        if let Some(target) = self.target {
            let position = PendingPosition { root, time, action: self.actions.action(keys) };
            if self.waiting_status {
                self.pending_position = Some(position);
            } else {
                out.extend(self.send_position(target, position));
            }
        }
        out
    }

    fn send_position(&mut self, target: Target, p: PendingPosition) -> Vec<Out> {
        self.waiting_status = true;
        vec![Out::Position { target, root: p.root, time: p.time, action: p.action }, Out::StartTimer]
    }

    /// The button was released at `time`.
    pub(crate) fn released(&mut self, time: u32) -> Vec<Out> {
        if !self.follows_pointer() {
            return Vec::new();
        }
        let Some(target) = self.target else {
            return self.finish(false);
        };
        if self.waiting_status {
            self.pending_drop = Some(time);
            return Vec::new();
        }
        self.drop_or_leave(target, time)
    }

    fn drop_or_leave(&mut self, target: Target, time: u32) -> Vec<Out> {
        if self.allows_drop {
            self.dropped = true;
            vec![Out::Drop { target, time }, Out::StartTimer]
        } else {
            let mut out = vec![Out::Leave(target)];
            out.extend(self.finish(false));
            out
        }
    }

    /// `XdndStatus` naming `window` (the target, or its proxy): whether it accepts the drop, and with which action.
    /// An action the app doesn't allow, or one this source doesn't know, refuses it.
    pub(crate) fn status(&mut self, window: u32, accepted: bool, action: Option<Action>) -> Vec<Out> {
        let Some(target) = self.target else { return Vec::new() };
        if self.done || self.dropped || !target.names(window) || !self.waiting_status {
            return Vec::new();
        }
        self.waiting_status = false;
        self.allows_drop = accepted && action.is_some_and(|a| self.actions.allows(a));
        if let Some(time) = self.pending_drop.take() {
            return self.drop_or_leave(target, time);
        }
        if let Some(position) = self.pending_position.take() {
            return self.send_position(target, position);
        }
        Vec::new()
    }

    /// `XdndFinished` from `window`. Before version 5 it carries no result: the drop counts as taken.
    pub(crate) fn finished(&mut self, window: u32, accepted: bool) -> Vec<Out> {
        let Some(target) = self.target else { return Vec::new() };
        if self.done || !self.dropped || !target.names(window) {
            return Vec::new();
        }
        self.finish(target.version < 5 || accepted)
    }

    /// The timer ran out while a status or `XdndFinished` was awaited.
    pub(crate) fn timed_out(&mut self) -> Vec<Out> {
        if self.done {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let (Some(target), false) = (self.target, self.dropped) {
            out.push(Out::Leave(target));
        }
        out.extend(self.finish(false));
        out
    }

    fn finish(&mut self, taken: bool) -> Vec<Out> {
        self.done = true;
        self.target = None;
        vec![Out::Done(taken)]
    }
}

/// The `text/uri-list` for `paths`: `file://` URIs, each ended with CRLF (RFC 2483).
pub(crate) fn uri_list(paths: &[std::path::PathBuf]) -> Vec<u8> {
    let mut list = String::new();
    for path in paths {
        if let Ok(url) = url::Url::from_file_path(path) {
            list.push_str(url.as_str());
            list.push_str("\r\n");
        }
    }
    list.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Target = Target { window: 10, message_window: 10, version: 5 };
    const B: Target = Target { window: 20, message_window: 21, version: 4 };
    const NO_KEYS: Keys = Keys { control: false, shift: false, alt: false };

    fn position(target: Target, x: i16, time: u32) -> Out {
        Out::Position { target, root: (x, 0), time, action: Some(Action::Copy) }
    }

    #[test]
    fn actions_follow_the_keys_within_what_is_allowed() {
        let shift = Keys { shift: true, ..NO_KEYS };
        let control = Keys { control: true, ..NO_KEYS };
        let alt = Keys { alt: true, ..NO_KEYS };
        assert_eq!(DragActions::Copy.action(NO_KEYS), Some(Action::Copy));
        assert_eq!(DragActions::Copy.action(control), Some(Action::Copy));
        assert_eq!(DragActions::Copy.action(shift), None, "move isn't allowed: nothing is offered");
        assert_eq!(DragActions::Copy.action(alt), None);
        assert_eq!(DragActions::CopyOrMove.action(NO_KEYS), Some(Action::Copy));
        assert_eq!(DragActions::CopyOrMove.action(shift), Some(Action::Move));
    }

    #[test]
    fn a_status_or_finished_from_the_proxy_counts_and_a_disallowed_action_refuses() {
        let mut s = XdndSource::new(DragActions::Copy);
        s.moved(Some(B), (1, 0), 100, NO_KEYS);
        // Move wasn't allowed: the target can't take the drop with it.
        s.status(B.message_window, true, Some(Action::Move));
        assert!(!s.allows_drop());
        s.moved(Some(B), (2, 0), 101, NO_KEYS);
        s.status(B.message_window, true, Some(Action::Copy));
        assert!(s.allows_drop(), "the proxy's status counts");
        assert_eq!(s.released(150), [Out::Drop { target: B, time: 150 }, Out::StartTimer]);
        assert_eq!(s.finished(B.message_window, true), [Out::Done(true)]);
    }

    #[test]
    fn a_drop_on_an_accepting_target() {
        let mut s = XdndSource::new(DragActions::Copy);
        assert_eq!(s.moved(Some(A), (1, 0), 100, NO_KEYS), [Out::Enter(A), position(A, 1, 100), Out::StartTimer]);
        // One position at a time: the next waits for the status, and only the newest goes out.
        assert!(s.moved(Some(A), (2, 0), 101, NO_KEYS).is_empty());
        assert!(s.moved(Some(A), (3, 0), 102, NO_KEYS).is_empty());
        assert_eq!(s.status(A.window, true, Some(Action::Copy)), [position(A, 3, 102), Out::StartTimer]);
        assert!(s.status(A.window, true, Some(Action::Copy)).is_empty());
        assert_eq!(s.released(200), [Out::Drop { target: A, time: 200 }, Out::StartTimer]);
        assert!(s.moved(Some(B), (9, 0), 201, NO_KEYS).is_empty(), "after the drop the pointer doesn't matter");
        assert!(s.finished(B.window, true).is_empty(), "only the target finishes it");
        assert_eq!(s.finished(A.window, true), [Out::Done(true)]);
        assert!(s.is_done());
    }

    #[test]
    fn a_release_while_a_status_is_awaited_waits_for_it() {
        let mut s = XdndSource::new(DragActions::Copy);
        s.moved(Some(A), (1, 0), 100, NO_KEYS);
        assert!(s.released(150).is_empty());
        assert_eq!(s.status(A.window, true, Some(Action::Copy)), [Out::Drop { target: A, time: 150 }, Out::StartTimer]);
        let mut s = XdndSource::new(DragActions::Copy);
        s.moved(Some(A), (1, 0), 100, NO_KEYS);
        s.released(150);
        assert_eq!(s.status(A.window, false, None), [Out::Leave(A), Out::Done(false)]);
    }

    #[test]
    fn a_refusing_target_gets_a_leave_on_release() {
        let mut s = XdndSource::new(DragActions::Copy);
        s.moved(Some(A), (1, 0), 100, NO_KEYS);
        s.status(A.window, true, None);
        assert_eq!(s.released(150), [Out::Leave(A), Out::Done(false)]);
    }

    #[test]
    fn moving_between_targets_leaves_the_old_one() {
        let mut s = XdndSource::new(DragActions::Copy);
        s.moved(Some(A), (1, 0), 100, NO_KEYS);
        assert_eq!(s.moved(Some(B), (5, 0), 110, NO_KEYS), [Out::Leave(A), Out::Enter(B), position(B, 5, 110), Out::StartTimer]);
        assert!(s.status(A.window, true, Some(Action::Copy)).is_empty(), "a status from the old target is ignored");
        assert_eq!(s.moved(None, (7, 0), 120, NO_KEYS), [Out::Leave(B)]);
        assert_eq!(s.released(130), [Out::Done(false)], "released over no target");
    }

    #[test]
    fn timeouts_end_the_drag() {
        let mut s = XdndSource::new(DragActions::Copy);
        s.moved(Some(A), (1, 0), 100, NO_KEYS);
        assert_eq!(s.timed_out(), [Out::Leave(A), Out::Done(false)]);
        assert!(s.timed_out().is_empty());
        let mut s = XdndSource::new(DragActions::Copy);
        s.moved(Some(A), (1, 0), 100, NO_KEYS);
        s.status(A.window, true, Some(Action::Copy));
        s.released(150);
        assert_eq!(s.timed_out(), [Out::Done(false)], "no XdndFinished: no leave after a drop");
    }

    #[test]
    fn finished_before_version_5_counts_as_taken() {
        let mut s = XdndSource::new(DragActions::Copy);
        s.moved(Some(B), (1, 0), 100, NO_KEYS);
        s.status(B.window, true, Some(Action::Copy));
        s.released(150);
        assert_eq!(s.finished(B.window, false), [Out::Done(true)]);
    }

    #[test]
    fn uri_lists_end_lines_with_crlf() {
        let list = uri_list(&["/tmp/a b.png".into(), "/tmp/c.txt".into()]);
        assert_eq!(list, b"file:///tmp/a%20b.png\r\nfile:///tmp/c.txt\r\n");
    }
}
