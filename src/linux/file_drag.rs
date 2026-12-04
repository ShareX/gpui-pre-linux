//! ShareX patch (ShareX-Rust #422): dragging files out of an app's window to other programs, started by the app.
//!
//! GPUI starts an outbound drag on its own, from a div's `on_drag` with an `external_drag_payload`, once the pointer
//! leaves the window: on X11 it has none at all (`can_start_external_drag` is false), and on Wayland it offers copy
//! and move, so a file manager may move a file out of the app's folder. An app that runs its own press-and-move
//! gesture, as ShareX does on every system (its thresholds, only for items with files), calls [`start`] instead, from
//! the pointer move that passes its threshold while the left button is still down.
//!
//! - X11: an XDND source on GPUI's own X connection (`x11/drag_source.rs`), riding the implicit grab of the press.
//!   GPUI's window sees no pointer events until the drag is over.
//! - Wayland: `wl_data_device.start_drag` with the press's serial, offering `text/uri-list` and only `actions`.
//!
//! The drag offers the files as `text/uri-list` and nothing else.

use std::{cell::RefCell, path::PathBuf, rc::Rc};

use crate::linux::external_drop::DropWindow;

/// What the app lets a drop do with the files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragActions {
    /// Copy only.
    Copy,
    /// Copy, or move when the target or the user asks for it.
    CopyOrMove,
}

/// Called once when the drag is over: `true` when a program took the drop.
pub type OnEnd = Box<dyn FnOnce(bool)>;

type Starter = Rc<dyn Fn(DropWindow, &[PathBuf], DragActions, OnEnd) -> bool>;

thread_local! {
    static STARTER: RefCell<Option<Starter>> = const { RefCell::new(None) };
}

/// Set by the X11 or Wayland client when it connects.
pub(crate) fn register(starter: impl Fn(DropWindow, &[PathBuf], DragActions, OnEnd) -> bool + 'static) {
    STARTER.set(Some(Rc::new(starter)));
}

/// Starts dragging `paths` out of `window` with `actions`, and calls `on_end` once the drag is over. Call it on the main
/// thread, from a pointer move with the left button down. Returns false, without calling `on_end`, when no drag
/// started: no files, a drag is already running, the window isn't one of the platform's, or the button isn't down.
///
/// `on_end` runs inside the platform's event dispatch, so it must not call back into GPUI; queue it and handle it from
/// a task.
pub fn start(window: DropWindow, paths: Vec<PathBuf>, actions: DragActions, on_end: impl FnOnce(bool) + 'static) -> bool {
    if paths.is_empty() {
        return false;
    }
    let starter = STARTER.with_borrow(|s| s.clone());
    starter.is_some_and(|start| start(window, &paths, actions, Box::new(on_end)))
}
