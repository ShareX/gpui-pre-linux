use anyhow::{Context as _, anyhow};
use ashpd::WindowIdentifier;
use calloop::{
    LoopHandle, RegistrationToken,
    generic::{FdWrapper, Generic},
};
use collections::HashMap;
use core::str;
use gpui::{Capslock, GraphicalEnvironment};
use gpui_util::ResultExt as _;
use http_client::Url;
use log::Level;
use smallvec::SmallVec;
use std::{
    cell::{RefCell, RefMut},
    collections::{BTreeMap, HashSet},
    ops::Deref,
    path::PathBuf,
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

use x11rb::{
    connection::{Connection, RequestConnection},
    cursor,
    errors::ConnectionError,
    protocol::randr::ConnectionExt as _,
    protocol::xinput::ConnectionExt,
    protocol::xkb::ConnectionExt as _,
    protocol::xproto::{
        AtomEnum, ChangeWindowAttributesAux, ClientMessageData, ClientMessageEvent,
        ConnectionExt as _, EventMask, Visibility,
    },
    protocol::{Event, dri3, randr, render, xinput, xkb, xproto},
    resource_manager::Database,
    wrapper::ConnectionExt as _,
    xcb_ffi::XCBConnection,
};
use xim::{AttributeName, Client, InputStyle, x11rb::X11rbClient};
use xkbc::x11::ffi::{XKB_X11_MIN_MAJOR_XKB_VERSION, XKB_X11_MIN_MINOR_XKB_VERSION};
use xkbcommon::xkb::{self as xkbc, STATE_LAYOUT_EFFECTIVE};

use super::{
    ButtonOrScroll, ScrollDirection, X11Display, X11WindowStatePtr, XcbAtoms, XimCallbackEvent,
    XimHandler, button_or_scroll_from_event_detail, check_reply,
    clipboard::{self, Clipboard},
    get_reply, get_valuator_axis_index, handle_connection_error, modifiers_from_state,
    pressed_button_from_mask, xcb_flush,
};

use crate::linux::{
    DEFAULT_CURSOR_ICON_NAME, capslock_from_xkb, cursor_style_to_icon_names, get_xkb_compose_state,
    is_within_click_distance, keystroke_from_xkb, keystroke_underlying_dead_key,
    log_cursor_icon_warning, modifiers_from_xkb, new_xkb_context, open_uri_internal,
    platform::{DOUBLE_CLICK_INTERVAL, SCROLL_LINES},
    reveal_path_internal,
    xdg_desktop_portal::{Event as XDPEvent, XDPEventSource},
};
use crate::linux::{LinuxCommon, LinuxKeyboardLayout, X11Window, modifiers_from_xinput_info};
use crate::linux::external_drop::{self, DropWindow, ExternalDropEvent}; // ShareX patch: #436
use crate::linux::file_drag::{self, DragActions, OnEnd}; // ShareX patch: #422
use super::drag_source::{self, Action, Keys, Out as DragOut, Target as DragTarget, XdndSource}; // ShareX patch: #422

use gpui::{
    AnyWindowHandle, Bounds, ClipboardItem, CursorStyle, FileDropEvent, FrameRequestSource,
    Keystroke, Modifiers, ModifiersChangedEvent, MouseButton, Pixels, PlatformDisplay,
    PlatformFrameSignal, PlatformInput, PlatformKeyboardLayout, PlatformWindow, Point,
    RequestFrameOptions, ScrollDelta, Size, TouchPhase, WindowButtonLayout, WindowParams,
    WindowVisibility, point, px,
};
use gpui_wgpu::{CompositorGpuHint, GpuContext};

/// Value for DeviceId parameters which selects all devices.
pub(crate) const XINPUT_ALL_DEVICES: xinput::DeviceId = 0;

/// Value for DeviceId parameters which selects all device groups. Events that
/// occur within the group are emitted by the group itself.
///
/// In XInput 2's interface, these are referred to as "master devices", but that
/// terminology is both archaic and unclear.
pub(crate) const XINPUT_ALL_DEVICE_GROUPS: xinput::DeviceId = 1;

const GPUI_X11_SCALE_FACTOR_ENV: &str = "GPUI_X11_SCALE_FACTOR";

pub(crate) struct WindowRef {
    window: X11WindowStatePtr,
    refresh_state: Option<RefreshState>,
    last_visibility: Visibility,
    is_mapped: bool,
}

impl WindowRef {
    pub fn handle(&self) -> AnyWindowHandle {
        self.window.state.borrow().handle
    }

    /// Whether the X server is presenting this window. Compositing window
    /// managers rarely report `FULLY_OBSCURED`, so under them this is the
    /// mapped state alone.
    fn visibility(&self) -> WindowVisibility {
        if self.is_mapped && !matches!(self.last_visibility, Visibility::FULLY_OBSCURED) {
            WindowVisibility::Visible
        } else {
            WindowVisibility::Hidden
        }
    }
}

impl Deref for WindowRef {
    type Target = X11WindowStatePtr;

    fn deref(&self) -> &Self::Target {
        &self.window
    }
}

enum RefreshState {
    Hidden {
        refresh_rate: Duration,
    },
    PeriodicRefresh {
        refresh_rate: Duration,
        event_loop_token: RegistrationToken,
    },
}

#[derive(Debug)]
#[non_exhaustive]
pub enum EventHandlerError {
    XCBConnectionError(ConnectionError),
    XIMClientError(xim::ClientError),
}

impl std::error::Error for EventHandlerError {}

impl std::fmt::Display for EventHandlerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EventHandlerError::XCBConnectionError(err) => err.fmt(f),
            EventHandlerError::XIMClientError(err) => err.fmt(f),
        }
    }
}

impl From<ConnectionError> for EventHandlerError {
    fn from(err: ConnectionError) -> Self {
        EventHandlerError::XCBConnectionError(err)
    }
}

impl From<xim::ClientError> for EventHandlerError {
    fn from(err: xim::ClientError) -> Self {
        EventHandlerError::XIMClientError(err)
    }
}

#[derive(Debug, Default)]
pub struct Xdnd {
    other_window: xproto::Window,
    drag_type: u32,
    retrieved: bool,
    position: Point<Pixels>,
    /// The first of the external drop handler's types the drag offers, as an atom. // ShareX patch: #436
    wanted: Option<(u32, String)>, // ShareX patch: #436
    /// The drag goes to the external drop handler: `drag_type` is `wanted`. // ShareX patch: #436
    external: bool, // ShareX patch: #436
    /// The handler was told the drag entered. // ShareX patch: #436
    entered: bool, // ShareX patch: #436
    /// The time of the one request for the handler's type, whose answer is the only one read. // ShareX patch: #436
    requested: Option<u32>, // ShareX patch: #436
    /// The drag was dropped before its data came, at this position: the drop waits for it. // ShareX patch: #436
    pending_drop: Option<Point<Pixels>>, // ShareX patch: #436
    /// The window the drag is over, when the handler may take it: the only requestor whose answer is read. // ShareX patch: #436
    target: xproto::Window, // ShareX patch: #436
    /// The property the outstanding request asked the answer to be put in. // ShareX patch: #436
    property: u32, // ShareX patch: #436
    /// The answer sent in parts (`INCR`) being put together, with the `SelectionNotify` that started it. // ShareX patch: #254
    incr: Option<(xproto::SelectionNotifyEvent, XdndIncr)>, // ShareX patch: #254
    /// The first of the handler's extra types the drag offers, as an atom: read after the handler's type. // ShareX patch: #1255
    extra: Option<(u32, String)>, // ShareX patch: #1255
    /// The handler's type, read, while the extra type is being read. // ShareX patch: #1255
    read: Option<Vec<u8>>, // ShareX patch: #1255
}

// ShareX patch: #254
/// Data a drag's source sends in parts (ICCCM's `INCR`): each part is written to the property, read and deleted, and
/// an empty part ends it. Kept to [`XDND_MAX_DATA`] bytes.
#[derive(Debug, Default)]
struct XdndIncr {
    data: Vec<u8>,
}

// ShareX patch: #254
/// What a part of an `INCR` transfer leaves.
#[derive(Debug, PartialEq)]
enum XdndIncrStep {
    /// More parts follow.
    More,
    /// The empty part came: this is all the data.
    Done(Vec<u8>),
    /// Past [`XDND_MAX_DATA`]: the transfer is given up.
    TooLarge,
}

// ShareX patch: #254
/// The most drag data read, as a file list or the external drop handler's type: 64 MiB.
const XDND_MAX_DATA: usize = 64 << 20;

// ShareX patch: #254
impl XdndIncr {
    fn push(&mut self, part: &[u8]) -> XdndIncrStep {
        if part.is_empty() {
            return XdndIncrStep::Done(std::mem::take(&mut self.data));
        }
        if self.data.len() + part.len() > XDND_MAX_DATA {
            self.data = Vec::new();
            return XdndIncrStep::TooLarge;
        }
        self.data.extend_from_slice(part);
        XdndIncrStep::More
    }
}

// ShareX patch: #436
impl Xdnd {
    /// GPUI gets the drag's events: there is no handler for it, or its file list has come and has local files. Until
    /// then a drag the handler may take sends GPUI nothing.
    fn gpui_owns(&self) -> bool {
        !self.external && (self.wanted.is_none() || self.retrieved)
    }

    // ShareX patch: #254
    /// No one takes the drag: its data couldn't be read ([`xdnd_refuse`]), or it offers nothing that can be.
    fn refused(&self) -> bool {
        self.external && self.retrieved && !self.entered
    }
}

#[derive(Debug)]
struct PointerDeviceState {
    horizontal: ScrollAxisState,
    vertical: ScrollAxisState,
}

#[derive(Debug, Default)]
struct ScrollAxisState {
    /// Valuator number for looking up this axis's scroll value.
    valuator_number: Option<u16>,
    /// Conversion factor from scroll units to lines.
    multiplier: f32,
    /// Last scroll value for calculating scroll delta.
    ///
    /// This gets set to `None` whenever it might be invalid - when devices change or when window focus changes.
    /// The logic errs on the side of invalidating this, since the consequence is just skipping the delta of one scroll event.
    /// The consequence of not invalidating it can be large invalid deltas, which are much more user visible.
    scroll_value: Option<f32>,
}

// ShareX patch: #422
/// A drag of files out of one of this client's windows ([`file_drag::start`]).
pub(crate) struct OutboundDrag {
    source: XdndSource,
    /// The window the drag comes from, which owns `XdndSelection` and gets the target's messages.
    window: xproto::Window,
    /// The files, as `text/uri-list`.
    data: Vec<u8>,
    on_end: Option<OnEnd>,
    /// Which timer is current: a newer one makes older ones do nothing.
    timer: u64,
}

pub struct X11ClientState {
    /// A drag of files out of a window, while it lasts. // ShareX patch: #422
    pub(crate) drag_source: Option<OutboundDrag>, // ShareX patch: #422
    /// A weak pointer to this state, for event-loop callbacks registered by its methods.
    this: X11ClientStatePtr,
    pub(crate) loop_handle: LoopHandle<'static, ()>,
    /// Long-lived sources this client registered on the loop, removed when its
    /// [`X11Connection`] drops.
    registrations: Vec<RegistrationToken>,
    /// The environment this connection was made in, without its activation token.
    graphical_environment: GraphicalEnvironment,

    pub(crate) last_click: Instant,
    pub(crate) last_mouse_button: Option<MouseButton>,
    pub(crate) last_location: Point<Pixels>,
    pub(crate) current_count: usize,
    pub(crate) pinch_scale: f32,

    pub(crate) gpu_context: GpuContext,
    pub(crate) compositor_gpu: Option<CompositorGpuHint>,

    pub(crate) scale_factor: f32,

    xkb_context: xkbc::Context,
    pub(crate) xcb_connection: Rc<XCBConnection>,
    xkb_device_id: i32,
    client_side_decorations_supported: bool,
    pub(crate) x_root_index: usize,
    pub(crate) resource_database: Database,
    pub(crate) atoms: XcbAtoms,
    pub(crate) windows: HashMap<xproto::Window, WindowRef>,
    pub(crate) mouse_focused_window: Option<xproto::Window>,
    pub(crate) keyboard_focused_window: Option<xproto::Window>,
    pub(crate) xkb: xkbc::State,
    keyboard_layout: LinuxKeyboardLayout,
    pub(crate) ximc: Option<X11rbClient<Rc<XCBConnection>>>,
    pub(crate) xim_handler: Option<XimHandler>,
    pub modifiers: Modifiers,
    pub capslock: Capslock,
    // TODO: Can the other updates to `modifiers` be removed so that this is unnecessary?
    // capslock logic was done analog to modifiers
    pub last_modifiers_changed_event: Modifiers,
    pub last_capslock_changed_event: Capslock,

    pub(crate) compose_state: Option<xkbc::compose::State>,
    pub(crate) pre_edit_text: Option<String>,
    pub(crate) composing: bool,
    pub(crate) pre_key_char_down: Option<Keystroke>,
    pub(crate) cursor_handle: cursor::Handle,
    pub(crate) cursor_styles: HashMap<xproto::Window, CursorStyle>,
    pub(crate) cursor_cache: HashMap<CursorStyle, Option<xproto::Cursor>>,
    pub(crate) invisible_cursor_cache: Option<xproto::Cursor>,
    pub(crate) cursor_hidden_window: Option<xproto::Window>,

    pointer_device_states: BTreeMap<xinput::DeviceId, PointerDeviceState>,

    pub(crate) supports_xinput_gestures: bool,

    pub(crate) common: Rc<RefCell<LinuxCommon>>,
    pub(crate) clipboard: Clipboard,
    pub(crate) clipboard_item: Option<ClipboardItem>,
    pub(crate) xdnd_state: Xdnd,
}

#[derive(Clone)]
pub struct X11ClientStatePtr(pub Weak<RefCell<X11ClientState>>);

impl X11ClientStatePtr {
    pub fn get_client(&self) -> Option<X11Client> {
        self.0.upgrade().map(X11Client)
    }

    pub fn drop_window(&self, x_window: u32) {
        let Some(client) = self.get_client() else {
            return;
        };
        let mut state = client.0.borrow_mut();

        if let Some(window_ref) = state.windows.remove(&x_window)
            && let Some(RefreshState::PeriodicRefresh {
                event_loop_token, ..
            }) = window_ref.refresh_state
        {
            state.loop_handle.remove(event_loop_token);
        }
        if state.mouse_focused_window == Some(x_window) {
            state.mouse_focused_window = None;
        }
        if state.keyboard_focused_window == Some(x_window) {
            state.keyboard_focused_window = None;
        }
        if state.cursor_hidden_window == Some(x_window) {
            state.cursor_hidden_window = None;
        }
        state.cursor_styles.remove(&x_window);
        // A drag the external drop handler may take over a closing window is over, and a drop waiting there refused. // ShareX patch: #436
        if state.xdnd_state.other_window != x11rb::NONE && state.xdnd_state.target == x_window { // ShareX patch: #436, #254 (every drag)
            if state.xdnd_state.pending_drop.is_some() { // ShareX patch: #436
                xdnd_refuse(&mut state); // ShareX patch: #436
            } // ShareX patch: #436
            state.xdnd_state = Xdnd::default(); // ShareX patch: #436
        } // ShareX patch: #436
        xdnd_forget_window(x_window); // ShareX patch: #436
        // A drag of files out of the closing window is over: its target hears it left. // ShareX patch: #422
        let drag_closing = state.drag_source.as_ref().is_some_and(|d| d.window == x_window); // ShareX patch: #422
        drop(state); // ShareX patch: #422
        if drag_closing { // ShareX patch: #422
            let out = client.with_drag(|d| d.timed_out()); // ShareX patch: #422
            client.apply_drag(out); // ShareX patch: #422
        } // ShareX patch: #422
    }

    pub fn update_ime_position(&self, bounds: Bounds<Pixels>) {
        let Some(client) = self.get_client() else {
            return;
        };
        let mut state = client.0.borrow_mut();
        if state.composing || state.ximc.is_none() {
            return;
        }

        let Some(mut ximc) = state.ximc.take() else {
            log::error!("bug: xim connection not set");
            return;
        };
        let Some(xim_handler) = state.xim_handler.take() else {
            log::error!("bug: xim handler not set");
            state.ximc = Some(ximc);
            return;
        };
        let scaled_bounds = bounds.scale(state.scale_factor);
        let ic_attributes = ximc
            .build_ic_attributes()
            .push(
                xim::AttributeName::InputStyle,
                xim::InputStyle::PREEDIT_CALLBACKS,
            )
            .push(xim::AttributeName::ClientWindow, xim_handler.window)
            .push(xim::AttributeName::FocusWindow, xim_handler.window)
            .nested_list(xim::AttributeName::PreeditAttributes, |b| {
                b.push(
                    xim::AttributeName::SpotLocation,
                    xim::Point {
                        x: u32::from(scaled_bounds.origin.x + scaled_bounds.size.width) as i16,
                        y: u32::from(scaled_bounds.origin.y + scaled_bounds.size.height) as i16,
                    },
                );
            })
            .build();
        let _ = ximc
            .set_ic_values(xim_handler.im_id, xim_handler.ic_id, ic_attributes)
            .log_err();
        state.ximc = Some(ximc);
        state.xim_handler = Some(xim_handler);
    }
}

/// A connection to an X server.
///
/// Not `Clone`: dropping it removes the connection's event-loop sources and forgets its windows.
/// The X connection itself closes once the last [`X11Client`] handle is gone.
pub(crate) struct X11Connection(X11Client);

impl std::ops::Deref for X11Connection {
    type Target = X11Client;

    fn deref(&self) -> &X11Client {
        &self.0
    }
}

impl Drop for X11Connection {
    fn drop(&mut self) {
        let mut state = self.0.0.borrow_mut();
        state.common.borrow_mut().after_runnable = None;
        for token in std::mem::take(&mut state.registrations) {
            state.loop_handle.remove(token);
        }
        let refresh_tokens = state
            .windows
            .values_mut()
            .filter_map(|window| match window.refresh_state.take() {
                Some(RefreshState::PeriodicRefresh {
                    event_loop_token, ..
                }) => Some(event_loop_token),
                _ => None,
            })
            .collect::<Vec<_>>();
        for token in refresh_tokens {
            state.loop_handle.remove(token);
        }
        let windows = std::mem::take(&mut state.windows);
        drop(state);
        drop(windows);
    }
}

impl X11Connection {
    /// Connects to the X server `environment` names and registers its event sources on
    /// `handle`.
    ///
    /// Dropping the connection removes those sources, leaving the loop and `common` usable
    /// without X11.
    pub(crate) fn attach(
        handle: LoopHandle<'static, ()>,
        common: Rc<RefCell<LinuxCommon>>,
        environment: &GraphicalEnvironment,
    ) -> anyhow::Result<Self> {
        let display = environment
            .x11_display
            .as_ref()
            .filter(|display| !display.is_empty())
            .context("DISPLAY is not set")?
            .to_str()
            .context("DISPLAY is not valid UTF-8")?;
        let display_name =
            std::ffi::CString::new(display).context("X display name contains a NUL byte")?;
        let (xcb_connection, x_root_index) = XCBConnection::connect(Some(&display_name))
            .with_context(|| format!("failed to connect to X server {display:?}"))?;
        xcb_connection.prefetch_extension_information(xkb::X11_EXTENSION_NAME)?;
        xcb_connection.prefetch_extension_information(randr::X11_EXTENSION_NAME)?;
        xcb_connection.prefetch_extension_information(render::X11_EXTENSION_NAME)?;
        xcb_connection.prefetch_extension_information(xinput::X11_EXTENSION_NAME)?;

        // Announce to X server that XInput up to 2.4 is supported.
        // Version 2.4 is needed for gesture events (GesturePinchBegin/Update/End).
        // The server responds with the highest version it supports; if < 2.4,
        // we must not request gesture event masks in XISelectEvents.
        let xinput_version = get_reply(
            || "XInput XiQueryVersion failed",
            xcb_connection.xinput_xi_query_version(2, 4),
        )?;
        anyhow::ensure!(
            xinput_version.major_version >= 2,
            "XInput version >= 2 required."
        );
        let supports_xinput_gestures = xinput_version.major_version > 2
            || (xinput_version.major_version == 2 && xinput_version.minor_version >= 4);
        log::info!(
            "XInput version: {}.{}, gesture support: {}",
            xinput_version.major_version,
            xinput_version.minor_version,
            supports_xinput_gestures,
        );

        let pointer_device_states =
            current_pointer_device_states(&xcb_connection, &BTreeMap::new()).unwrap_or_default();

        let atoms = XcbAtoms::new(&xcb_connection)
            .context("Failed to get XCB atoms")?
            .reply()
            .context("Failed to get XCB atoms")?;

        let root = xcb_connection.setup().roots[0].root;
        let compositor_present = check_compositor_present(&xcb_connection, root);
        let gtk_frame_extents_supported =
            check_gtk_frame_extents_supported(&xcb_connection, &atoms, root);
        let client_side_decorations_supported = compositor_present && gtk_frame_extents_supported;
        log::info!(
            "x11: compositor present: {}, gtk_frame_extents_supported: {}",
            compositor_present,
            gtk_frame_extents_supported
        );

        let xkb = get_reply(
            || "Failed to initialize XKB extension",
            xcb_connection
                .xkb_use_extension(XKB_X11_MIN_MAJOR_XKB_VERSION, XKB_X11_MIN_MINOR_XKB_VERSION),
        )?;
        anyhow::ensure!(xkb.supported, "X server does not support XKB");

        let events = xkb::EventType::STATE_NOTIFY
            | xkb::EventType::MAP_NOTIFY
            | xkb::EventType::NEW_KEYBOARD_NOTIFY;
        let map_notify_parts = xkb::MapPart::KEY_TYPES
            | xkb::MapPart::KEY_SYMS
            | xkb::MapPart::MODIFIER_MAP
            | xkb::MapPart::EXPLICIT_COMPONENTS
            | xkb::MapPart::KEY_ACTIONS
            | xkb::MapPart::KEY_BEHAVIORS
            | xkb::MapPart::VIRTUAL_MODS
            | xkb::MapPart::VIRTUAL_MOD_MAP;
        check_reply(
            || "Failed to select XKB events",
            xcb_connection.xkb_select_events(
                xkb::ID::USE_CORE_KBD.into(),
                0u8.into(),
                events,
                map_notify_parts,
                map_notify_parts,
                &xkb::SelectEventsAux::new(),
            ),
        )?;

        let xkb_context = new_xkb_context()?;
        let xkb_device_id = xkbc::x11::get_core_keyboard_device_id(&xcb_connection);
        let xkb_state = {
            let xkb_keymap = xkbc::x11::keymap_new_from_device(
                &xkb_context,
                &xcb_connection,
                xkb_device_id,
                xkbc::KEYMAP_COMPILE_NO_FLAGS,
            );
            xkbc::x11::state_new_from_device(&xkb_keymap, &xcb_connection, xkb_device_id)
        };
        let compose_state = get_xkb_compose_state(&xkb_context);
        let layout_idx = xkb_state.serialize_layout(STATE_LAYOUT_EFFECTIVE);
        let layout_name = xkb_state
            .get_keymap()
            .layout_get_name(layout_idx)
            .to_string();
        let keyboard_layout = LinuxKeyboardLayout::new(layout_name.into());

        let resource_database = x11rb::resource_manager::new_from_default(&xcb_connection)
            .context("Failed to create resource database")?;
        let scale_factor = get_scale_factor(&xcb_connection, &resource_database, x_root_index);
        let cursor_handle = cursor::Handle::new(&xcb_connection, x_root_index, &resource_database)
            .context("Failed to initialize cursor theme handler")?
            .reply()
            .context("Failed to initialize cursor theme handler")?;

        let clipboard = Clipboard::new(display).context("Failed to initialize clipboard")?;

        let screen = &xcb_connection.setup().roots[x_root_index];
        let compositor_gpu = detect_compositor_gpu(&xcb_connection, screen);

        let xcb_connection = Rc::new(xcb_connection);

        let ximc = X11rbClient::init(Rc::clone(&xcb_connection), x_root_index, None).ok();
        let xim_handler = if ximc.is_some() {
            Some(XimHandler::new())
        } else {
            None
        };

        let background_executor = common.borrow().background_executor.clone();
        let connection = X11Connection(X11Client(Rc::new_cyclic(|this| {
            RefCell::new(X11ClientState {
                this: X11ClientStatePtr(this.clone()),
                registrations: Vec::new(),
                graphical_environment: GraphicalEnvironment {
                    activation_token: None,
                    ..environment.clone()
                },
                modifiers: Modifiers::default(),
                capslock: Capslock::default(),
                last_modifiers_changed_event: Modifiers::default(),
                last_capslock_changed_event: Capslock::default(),
                loop_handle: handle.clone(),
                common,
                last_click: Instant::now(),
                last_mouse_button: None,
                last_location: Point::new(px(0.0), px(0.0)),
                current_count: 0,
                pinch_scale: 1.0,
                gpu_context: Rc::new(RefCell::new(None)),
                compositor_gpu,
                scale_factor,

                xkb_context,
                xcb_connection,
                xkb_device_id,
                client_side_decorations_supported,
                x_root_index,
                resource_database,
                atoms,
                windows: HashMap::default(),
                mouse_focused_window: None,
                keyboard_focused_window: None,
                xkb: xkb_state,
                keyboard_layout,
                ximc,
                xim_handler,

                compose_state,
                pre_edit_text: None,
                pre_key_char_down: None,
                composing: false,

                cursor_handle,
                cursor_styles: HashMap::default(),
                cursor_cache: HashMap::default(),
                cursor_hidden_window: None,
                invisible_cursor_cache: None,

                pointer_device_states,

                supports_xinput_gestures,

                clipboard,
                clipboard_item: None,
                xdnd_state: Xdnd::default(),
                drag_source: None, // ShareX patch: #422
            })
        })));
        // From here on, `Drop` removes whatever was registered if a later step fails.
        connection.register_sources(&handle, background_executor)?;
        let xcb_connection = connection.0.0.borrow().xcb_connection.clone();
        xcb_flush(&xcb_connection);
        Ok(connection)
    }
}

#[derive(Clone)]
pub(crate) struct X11Client(pub(crate) Rc<RefCell<X11ClientState>>);

impl X11Client {
    fn register_sources(
        &self,
        handle: &LoopHandle<'static, ()>,
        background_executor: gpui::BackgroundExecutor,
    ) -> anyhow::Result<()> {
        let this = self.0.borrow().this.clone();
        let xcb_connection = self.0.borrow().xcb_connection.clone();
        // Dragging files out of a window. // ShareX patch: #422
        file_drag::register({ // ShareX patch: #422
            let this = this.clone(); // ShareX patch: #422
            move |window, paths, actions, on_end| { // ShareX patch: #422
                let DropWindow::X11(window) = window else { return false }; // ShareX patch: #422
                this.get_client().is_some_and(|client| client.start_file_drag(window, paths, actions, on_end)) // ShareX patch: #422
            } // ShareX patch: #422
        }); // ShareX patch: #422

        // Safety: Safe if xcb::Connection always returns a valid fd
        let fd = unsafe { FdWrapper::new(Rc::clone(&xcb_connection)) };
        let token = handle
            .insert_source(
                Generic::new_with_error::<EventHandlerError>(
                    fd,
                    calloop::Interest::READ,
                    calloop::Mode::Level,
                ),
                {
                    let this = this.clone();
                    let xcb_connection = xcb_connection.clone();
                    move |_readiness, _, _| {
                        if let Some(client) = this.get_client() {
                            client.process_x11_events(&xcb_connection)?;
                        }
                        Ok(calloop::PostAction::Continue)
                    }
                },
            )
            .map_err(|err| anyhow!("Failed to initialize X11 event source: {err:?}"))?;
        self.0.borrow_mut().registrations.push(token);

        let token = handle
            .insert_source(XDPEventSource::new(&background_executor), {
                let this = this.clone();
                move |event, _, _| {
                    let Some(client) = this.get_client() else {
                        return;
                    };
                    match event {
                        XDPEvent::WindowAppearance(appearance) => {
                            client.with_common(|common| common.appearance = appearance);
                            for window in client.0.borrow_mut().windows.values_mut() {
                                window.window.set_appearance(appearance);
                            }
                        }
                        XDPEvent::ButtonLayout(layout_str) => {
                            let layout = WindowButtonLayout::parse(&layout_str)
                                .log_err()
                                .unwrap_or_else(WindowButtonLayout::linux_default);
                            client.with_common(|common| common.button_layout = layout);
                            for window in client.0.borrow_mut().windows.values_mut() {
                                window.window.set_button_layout();
                            }
                        }
                        XDPEvent::CursorTheme(_) | XDPEvent::CursorSize(_) => {
                            // noop, X11 manages this for us.
                        }
                        XDPEvent::TextScaleFactor(_) => {
                            // noop, the desktop already folds this into `Xft.dpi`, which
                            // the scale factor comes from.
                        }
                    }
                }
            })
            .map_err(|err| anyhow!("Failed to initialize XDP event source: {err:?}"))?;
        self.0.borrow_mut().registrations.push(token);

        // Runnables' requests can read events into xcb's queue, where they don't wake the loop.
        let common = self.0.borrow().common.clone();
        common.borrow_mut().after_runnable = Some(Rc::new(move || {
            if let Some(client) = this.get_client() {
                client.process_x11_events(&xcb_connection).log_err();
            }
        }));
        Ok(())
    }

    pub(crate) fn has_windows(&self) -> bool {
        !self.0.borrow().windows.is_empty()
    }

    pub(crate) fn graphical_environment(&self) -> GraphicalEnvironment {
        self.0.borrow().graphical_environment.clone()
    }

    pub fn process_x11_events(
        &self,
        xcb_connection: &XCBConnection,
    ) -> Result<(), EventHandlerError> {
        loop {
            let mut events = Vec::new();
            let mut windows_to_refresh = HashSet::new();

            let mut last_key_release = None;

            // event handlers for new keyboard / remapping refresh the state without using event
            // details, this deduplicates them.
            let mut last_keymap_change_event: Option<Event> = None;

            loop {
                match xcb_connection.poll_for_event() {
                    Ok(Some(event)) => {
                        match event {
                            Event::Expose(expose_event) => {
                                windows_to_refresh.insert(expose_event.window);
                            }
                            Event::KeyRelease(_) => {
                                if let Some(last_keymap_change_event) =
                                    last_keymap_change_event.take()
                                {
                                    if let Some(last_key_release) = last_key_release.take() {
                                        events.push(last_key_release);
                                    }
                                    events.push(last_keymap_change_event);
                                }

                                last_key_release = Some(event);
                            }
                            Event::KeyPress(key_press) => {
                                if let Some(last_keymap_change_event) =
                                    last_keymap_change_event.take()
                                {
                                    if let Some(last_key_release) = last_key_release.take() {
                                        events.push(last_key_release);
                                    }
                                    events.push(last_keymap_change_event);
                                }

                                if let Some(Event::KeyRelease(key_release)) =
                                    last_key_release.take()
                                {
                                    // We ignore that last KeyRelease if it's too close to this KeyPress,
                                    // suggesting that it's auto-generated by X11 as a key-repeat event.
                                    if key_release.detail != key_press.detail
                                        || key_press.time.saturating_sub(key_release.time) > 20
                                    {
                                        events.push(Event::KeyRelease(key_release));
                                    }
                                }
                                events.push(Event::KeyPress(key_press));
                            }
                            Event::XkbNewKeyboardNotify(_) | Event::XkbMapNotify(_) => {
                                if let Some(release_event) = last_key_release.take() {
                                    events.push(release_event);
                                }
                                last_keymap_change_event = Some(event);
                            }
                            _ => {
                                if let Some(release_event) = last_key_release.take() {
                                    events.push(release_event);
                                }
                                events.push(event);
                            }
                        }
                    }
                    Ok(None) => {
                        break;
                    }
                    Err(err @ ConnectionError::IoError(..)) => {
                        return Err(EventHandlerError::from(err));
                    }
                    Err(err) => {
                        let err = handle_connection_error(err);
                        log::warn!("error while polling for X11 events: {err:?}");
                        break;
                    }
                }
            }

            if let Some(release_event) = last_key_release.take() {
                events.push(release_event);
            }
            if let Some(keymap_change_event) = last_keymap_change_event.take() {
                events.push(keymap_change_event);
            }

            if events.is_empty() && windows_to_refresh.is_empty() {
                break;
            }

            for event in events.into_iter() {
                let mut state = self.0.borrow_mut();
                if !state.has_xim() {
                    drop(state);
                    self.handle_event(event);
                    continue;
                }

                let Some((mut ximc, mut xim_handler)) = state.take_xim() else {
                    continue;
                };
                let xim_connected = xim_handler.connected;
                drop(state);

                let xim_filtered = ximc.filter_event(&event, &mut xim_handler);
                let xim_callback_event = xim_handler.last_callback_event.take();

                let mut state = self.0.borrow_mut();
                state.restore_xim(ximc, xim_handler);
                drop(state);

                if let Some(event) = xim_callback_event {
                    self.handle_xim_callback_event(event);
                }

                match xim_filtered {
                    Ok(handled) => {
                        if handled {
                            continue;
                        }
                        if xim_connected {
                            self.xim_handle_event(event);
                        } else {
                            self.handle_event(event);
                        }
                    }
                    Err(err) => {
                        // this might happen when xim server crashes on one of the events
                        // we do lose 1-2 keys when crash happens since there is no reliable way to get that info
                        // luckily, x11 sends us window not found error when xim server crashes upon further key press
                        // hence we fall back to handle_event
                        log::error!("XIMClientError: {}", err);
                        let mut state = self.0.borrow_mut();
                        state.take_xim();
                        drop(state);
                        self.handle_event(event);
                    }
                }
            }

            for x_window in windows_to_refresh {
                let window = self
                    .0
                    .borrow()
                    .windows
                    .get(&x_window)
                    .and_then(|window| window.is_mapped.then(|| window.window.clone()));
                if let Some(window) = window {
                    window.refresh(RequestFrameOptions {
                        require_presentation: true,
                        force_render: false,
                        signal_at: PlatformFrameSignal::capture(Instant::now),
                        signal_source: FrameRequestSource::NativeCallback,
                    });
                }
            }
        }
        Ok(())
    }

    pub fn enable_ime(&self) {
        let mut state = self.0.borrow_mut();
        if !state.has_xim() {
            return;
        }

        let Some((mut ximc, xim_handler)) = state.take_xim() else {
            return;
        };
        let mut ic_attributes = ximc
            .build_ic_attributes()
            .push(AttributeName::InputStyle, InputStyle::PREEDIT_CALLBACKS)
            .push(AttributeName::ClientWindow, xim_handler.window)
            .push(AttributeName::FocusWindow, xim_handler.window);

        let window_id = state.keyboard_focused_window;
        drop(state);
        if let Some(window_id) = window_id {
            let Some(window) = self.get_window(window_id) else {
                log::error!("Failed to get window for IME positioning");
                let mut state = self.0.borrow_mut();
                state.ximc = Some(ximc);
                state.xim_handler = Some(xim_handler);
                return;
            };
            if let Some(scaled_area) = window.get_ime_area() {
                ic_attributes =
                    ic_attributes.nested_list(xim::AttributeName::PreeditAttributes, |b| {
                        b.push(
                            xim::AttributeName::SpotLocation,
                            xim::Point {
                                x: u32::from(scaled_area.origin.x + scaled_area.size.width) as i16,
                                y: u32::from(scaled_area.origin.y + scaled_area.size.height) as i16,
                            },
                        );
                    });
            }
        }
        ximc.create_ic(xim_handler.im_id, ic_attributes.build())
            .ok();
        let mut state = self.0.borrow_mut();
        state.restore_xim(ximc, xim_handler);
    }

    pub fn reset_ime(&self) {
        let mut state = self.0.borrow_mut();
        state.composing = false;
        if let Some(mut ximc) = state.ximc.take() {
            if let Some(xim_handler) = state.xim_handler.as_ref() {
                ximc.reset_ic(xim_handler.im_id, xim_handler.ic_id).ok();
            } else {
                log::error!("bug: xim handler not set in reset_ime");
            }
            state.ximc = Some(ximc);
        }
    }

    // ShareX patch: #436
    /// The answer to a request for the data of a drag the external drop handler may take: its file list, which goes
    /// to GPUI when it has a local file, else the handler's type. Only the answer to the drag's one outstanding
    /// request, for the window it is over, is read.
    ///
    /// ShareX patch: #254: every drag's data is read here, GPUI's file drags too, so a file list is read whole (it
    /// was cut at 4 KiB), also when sent in parts (`INCR`), an answer that comes after its drag left is dropped, and a
    /// drop that comes before the file list waits for it.
    fn xdnd_handler_reply(&self, window: X11WindowStatePtr, event: xproto::SelectionNotifyEvent) -> Option<()> {
        let mut state = self.0.borrow_mut();
        let x = &state.xdnd_state;
        if x.other_window == x11rb::NONE // ShareX patch: #254
            || x.retrieved
            || event.requestor != x.target
            || event.selection != state.atoms.XdndSelection
            || event.target != x.drag_type
            || x.requested != Some(event.time)
            || (event.property != x11rb::NONE && event.property != x.property)
        {
            xdnd_discard_answer(&state.xcb_connection, event.requestor, event.property);
            return Some(());
        }
        let data = if event.property == x11rb::NONE {
            None
        } else {
            match xdnd_read_data(&state.xcb_connection, event.requestor, event.property) { // ShareX patch: #254
                XdndData::Read(data) => Some(data), // ShareX patch: #254
                XdndData::Missing => None, // ShareX patch: #254
                // Sent in parts: deleting the property asks for the first one, and the drag waits for the last. // ShareX patch: #254
                XdndData::Incr => { // ShareX patch: #254
                    log::debug!("X11 drag data sent in parts (INCR): reading"); // ShareX patch: #254
                    xdnd_keep_property(event.property, event.requestor); // ShareX patch: #254
                    state.xdnd_state.incr = Some((event, XdndIncr::default())); // ShareX patch: #254
                    check_reply(|| "Failed to delete the drag's data", state.xcb_connection.delete_property(event.requestor, event.property)).log_err(); // ShareX patch: #254
                    return Some(()); // ShareX patch: #254
                } // ShareX patch: #254
            }
        };
        self.xdnd_data(state, window, event, data) // ShareX patch: #254
    }

    // ShareX patch: #254
    /// A part of an `INCR` answer to the current drag's request came (`PropertyNotify`, `NewValue`): it is read, and
    /// once the empty part comes the whole data goes on as one answer. Returns false for any other property change.
    fn xdnd_incr_part(&self, event: &xproto::PropertyNotifyEvent) -> bool {
        let mut state = self.0.borrow_mut();
        let Some((answer, _)) = state.xdnd_state.incr.as_ref() else { return false };
        let answer = *answer;
        if event.window != answer.requestor || event.atom != answer.property {
            return false;
        }
        if event.state != xproto::Property::NEW_VALUE {
            return true;
        }
        let part = get_reply(
            || "Failed to get a part of the drag's data",
            state.xcb_connection.get_property(true, answer.requestor, answer.property, AtomEnum::ANY, 0, (XDND_MAX_DATA / 4) as u32),
        )
        .log_err();
        let step = match part {
            Some(part) if part.format == 8 || part.value.is_empty() => {
                state.xdnd_state.incr.as_mut().map(|(_, incr)| incr.push(&part.value)).unwrap_or(XdndIncrStep::TooLarge)
            }
            _ => XdndIncrStep::TooLarge,
        };
        let data = match step {
            XdndIncrStep::More => return true,
            XdndIncrStep::Done(data) => Some(data),
            XdndIncrStep::TooLarge => {
                log::warn!("drag data sent in parts was over 64 MiB or unreadable: it is not read");
                None
            }
        };
        state.xdnd_state.incr = None;
        // The transfer is over, so the property is free again, unless it was given up and the source may still write.
        if data.is_some() {
            xdnd_release_property(answer.property);
        }
        drop(state);
        if let Some(window) = self.get_window(answer.requestor) {
            let state = self.0.borrow_mut();
            self.xdnd_data(state, window, answer, data);
        }
        true
    }

    // ShareX patch: #436, #254 (split out of `xdnd_handler_reply`, so an `INCR` answer comes here once complete)
    /// The data that answers the current drag's request, or `None` when the source refused or it couldn't be read.
    fn xdnd_data(
        &self,
        mut state: std::cell::RefMut<'_, X11ClientState>,
        window: X11WindowStatePtr,
        event: xproto::SelectionNotifyEvent,
        data: Option<Vec<u8>>,
    ) -> Option<()> {
        let position = state.xdnd_state.position;
        let pending_drop = state.xdnd_state.pending_drop;

        if !state.xdnd_state.external {
            let Some(file_list) = data.and_then(|d| String::from_utf8(d).ok()) else {
                xdnd_refuse(&mut state);
                return Some(());
            };
            // No local file, as a link from a browser: the handler's type.
            if state.xdnd_state.wanted.is_some() && external_drop::has_no_local_file(&file_list) { // ShareX patch: #254
                let wanted = state.xdnd_state.wanted.as_ref()?.0;
                state.xdnd_state.drag_type = wanted;
                state.xdnd_state.external = true;
                let property = xdnd_free_property(&state.xcb_connection, &state.atoms);
                let converted = check_reply(
                    || "Failed to convert selection for drag and drop",
                    state.xcb_connection.convert_selection(
                        event.requestor,
                        state.atoms.XdndSelection,
                        wanted,
                        property,
                        event.time,
                    ),
                )
                .log_err();
                match converted {
                    Some(()) => {
                        xdnd_reserve_property(property, (event.requestor, wanted, event.time));
                        state.xdnd_state.requested = Some(event.time);
                        state.xdnd_state.property = property;
                    }
                    None => xdnd_refuse(&mut state),
                }
                return Some(());
            }
            // Local files go to GPUI, with a drop that waited for them.
            let paths: SmallVec<[_; 2]> = file_list
                .lines()
                .filter(|line| !line.starts_with('#')) // ShareX patch: #254 (comment lines, RFC 2483)
                .filter_map(|path| Url::parse(path.trim()).log_err()) // ShareX patch: #254
                .filter_map(|url| url.to_file_path().ok())
                .collect();
            state.xdnd_state.retrieved = true;
            if pending_drop.is_some() {
                let x = &state.xdnd_state;
                xdnd_send_finished(&state.xcb_connection, &state.atoms, x.target, x.other_window, !paths.is_empty()); // ShareX patch: #254
                state.xdnd_state = Xdnd::default();
            }
            drop(state);
            window.handle_input(PlatformInput::FileDrop(FileDropEvent::Entered { position, paths: gpui::ExternalPaths(paths) }));
            if let Some(position) = pending_drop {
                window.handle_input(PlatformInput::FileDrop(FileDropEvent::Submit { position }));
            }
            return Some(());
        }

        // The handler's type, then its extra type when the drag offers one. // ShareX patch: #1255
        let (data, extra) = match state.xdnd_state.read.take() { // ShareX patch: #1255
            // The extra type's answer: without it (refused, unreadable or empty), the drag comes with the handler's type alone. // ShareX patch: #1255
            Some(read) => (read, data.filter(|d| !d.is_empty()).and_then(|d| state.xdnd_state.extra.clone().map(|e| (e.1, d)))), // ShareX patch: #1255
            None => { // ShareX patch: #1255
                let Some(data) = data else {
                    xdnd_refuse(&mut state);
                    return Some(());
                };
                if let Some((extra, _)) = state.xdnd_state.extra { // ShareX patch: #1255
                    if xdnd_request(&mut state, event.requestor, extra, event.time) { // ShareX patch: #1255
                        state.xdnd_state.read = Some(data); // ShareX patch: #1255
                        return Some(()); // ShareX patch: #1255
                    } // ShareX patch: #1255
                } // ShareX patch: #1255
                (data, None) // ShareX patch: #1255
            } // ShareX patch: #1255
        }; // ShareX patch: #1255
        let mime_type = state.xdnd_state.wanted.clone().map(|w| w.1).unwrap_or_default();
        state.xdnd_state.retrieved = true;
        state.xdnd_state.entered = true;
        if pending_drop.is_some() {
            let x = &state.xdnd_state;
            xdnd_send_finished(&state.xcb_connection, &state.atoms, x.target, x.other_window, true);
            state.xdnd_state = Xdnd::default();
        }
        drop(state);
        let target = DropWindow::X11(event.requestor);
        external_drop::emit(target, ExternalDropEvent::Entered { position, mime_type, data, extra }); // ShareX patch: #1255 (extra)
        if let Some(position) = pending_drop {
            external_drop::emit(target, ExternalDropEvent::Dropped { position });
        }
        Some(())
    }

    // ShareX patch: #422
    /// Starts dragging `paths` out of `window` ([`file_drag::start`]): `window` owns `XdndSelection` and lists
    /// `text/uri-list` in its `XdndTypeList`, and the drag rides the implicit grab of the press that is still held.
    fn start_file_drag(&self, window: xproto::Window, paths: &[std::path::PathBuf], actions: DragActions, on_end: OnEnd) -> bool {
        let data = drag_source::uri_list(paths);
        let mut state = self.0.borrow_mut();
        if data.is_empty() || state.drag_source.is_some() || !state.windows.contains_key(&window) {
            return false;
        }
        // The left button must still be down: its implicit grab sends the pointer to `window` wherever it goes.
        let pressed = get_reply(|| "Failed to query the pointer", state.xcb_connection.query_pointer(window))
            .log_err()
            .is_some_and(|reply| u16::from(reply.mask) & u16::from(xproto::KeyButMask::BUTTON1) != 0);
        if !pressed {
            return false;
        }
        let atoms = state.atoms;
        let owned = check_reply(
            || "Failed to own the drag selection",
            state.xcb_connection.set_selection_owner(window, atoms.XdndSelection, x11rb::CURRENT_TIME),
        )
        .log_err()
        .is_some();
        if !owned {
            return false;
        }
        check_reply(
            || "Failed to set XdndTypeList",
            state.xcb_connection.change_property32(xproto::PropMode::REPLACE, window, atoms.XdndTypeList, AtomEnum::ATOM, &[atoms.TextUriList]),
        )
        .log_err();
        state.drag_source = Some(OutboundDrag { source: XdndSource::new(actions), window, data, on_end: Some(on_end), timer: 0 });
        drag_set_cursor(&mut state, window, CursorStyle::DragCopy);
        state.xcb_connection.flush().log_err();
        log::debug!("X11 file drag started from {window}");
        true
    }

    // ShareX patch: #422
    /// While a drag of files out of a window lasts, the pointer events its grab brings, the target's `XdndStatus` and
    /// `XdndFinished`, and requests for its data are the drag's: `None` when the event was taken. Requests for
    /// `XdndSelection` with no drag are refused.
    fn file_drag_event(&self, event: Event) -> Option<Event> {
        let state = self.0.borrow();
        let atoms = state.atoms;
        if let Event::SelectionRequest(request) = &event {
            if request.selection == atoms.XdndSelection {
                let request = *request;
                drop(state);
                self.answer_drag_request(request);
                return None;
            }
            return Some(event);
        }
        let Some(drag) = state.drag_source.as_ref() else { return Some(event) };
        let source_window = drag.window;
        let root = state.xcb_connection.setup().roots[state.x_root_index].root;
        drop(state);
        let keys = |mods: xinput::ModifierInfo| {
            let m = modifiers_from_xinput_info(mods);
            Keys { control: m.control, shift: m.shift, alt: m.alt }
        };
        let fixed = |v: i32| (v >> 16) as i16;
        let out = match &event {
            Event::XinputMotion(e) => {
                let position = (fixed(e.root_x), fixed(e.root_y));
                if !self.0.borrow().drag_source.as_ref().is_some_and(|d| d.source.follows_pointer()) {
                    return None;
                }
                let target = self.drag_target(root, position, source_window);
                self.with_drag(|d| d.moved(target, position, e.time, keys(e.mods)))
            }
            Event::XinputButtonPress(_) => return None,
            // Only the left button's release drops; the wheel and the other buttons are the drag's too.
            Event::XinputButtonRelease(e) if e.detail == 1 => self.with_drag(|d| d.released(e.time)),
            Event::XinputButtonRelease(_) => return None,
            Event::ClientMessage(e) if e.window == source_window && e.type_ == atoms.XdndStatus => {
                let [target, flags, _, _, action] = e.data.as_data32();
                let action = [
                    (atoms.XdndActionCopy, Action::Copy),
                    (atoms.XdndActionMove, Action::Move),
                    (atoms.XdndActionLink, Action::Link),
                ]
                .into_iter()
                .find(|(atom, _)| *atom == action)
                .map(|(_, a)| a);
                self.with_drag(|d| d.status(target, flags & 1 == 1, action))
            }
            Event::ClientMessage(e) if e.window == source_window && e.type_ == atoms.XdndFinished => {
                let [target, flags, _, _, _] = e.data.as_data32();
                self.with_drag(|d| d.finished(target, flags & 1 == 1))
            }
            _ => return Some(event),
        };
        self.apply_drag(out);
        None
    }

    // ShareX patch: #422
    fn with_drag(&self, f: impl FnOnce(&mut XdndSource) -> Vec<DragOut>) -> Vec<DragOut> {
        self.0.borrow_mut().drag_source.as_mut().map(|d| f(&mut d.source)).unwrap_or_default()
    }

    // ShareX patch: #422
    /// Sends what the drag's protocol asks for, and ends the drag when it is over.
    fn apply_drag(&self, out: Vec<DragOut>) {
        let mut state = self.0.borrow_mut();
        let Some(source) = state.drag_source.as_ref().map(|d| d.window) else { return };
        let atoms = state.atoms;
        let mut ended = None;
        for out in out {
            let message = match out {
                DragOut::Enter(t) => {
                    log::debug!("X11 file drag entered {t:?}");
                    Some((t, atoms.XdndEnter, [source, t.version << 24, atoms.TextUriList, 0, 0]))
                }
                DragOut::Position { target: t, root, time, action } => {
                    let action = match action {
                        Some(drag_source::Action::Copy) => atoms.XdndActionCopy,
                        Some(drag_source::Action::Move) => atoms.XdndActionMove,
                        Some(drag_source::Action::Link) => atoms.XdndActionLink,
                        None => x11rb::NONE,
                    };
                    let root = ((root.0 as u16 as u32) << 16) | root.1 as u16 as u32;
                    Some((t, atoms.XdndPosition, [source, 0, root, time, action]))
                }
                DragOut::Leave(t) => Some((t, atoms.XdndLeave, [source, 0, 0, 0, 0])),
                DragOut::Drop { target: t, time } => Some((t, atoms.XdndDrop, [source, 0, time, 0, 0])),
                DragOut::StartTimer => {
                    drag_start_timer(&mut state);
                    None
                }
                DragOut::Done(taken) => {
                    ended = Some(taken);
                    None
                }
            };
            if let Some((target, type_, data)) = message {
                let event = ClientMessageEvent {
                    format: 32,
                    window: target.message_window,
                    type_,
                    data: ClientMessageData::from(data),
                    sequence: 0,
                    response_type: xproto::CLIENT_MESSAGE_EVENT,
                };
                check_reply(
                    || "Failed to send an XDnD message",
                    state.xcb_connection.send_event(false, target.message_window, EventMask::NO_EVENT, event),
                )
                .log_err();
            }
        }
        // The cursor tells whether the target under the pointer takes the drop.
        if let Some(drag) = state.drag_source.as_ref().filter(|d| d.source.follows_pointer()) {
            let style = if drag.source.allows_drop() { CursorStyle::DragCopy } else { CursorStyle::OperationNotAllowed };
            let window = drag.window;
            drag_set_cursor(&mut state, window, style);
        }
        let on_end = ended.and_then(|_| {
            let drag = state.drag_source.take()?;
            let owner = get_reply(|| "Failed to get the drag selection's owner", state.xcb_connection.get_selection_owner(atoms.XdndSelection))
                .log_err()
                .map(|r| r.owner);
            if owner == Some(drag.window) {
                check_reply(
                    || "Failed to give up the drag selection",
                    state.xcb_connection.set_selection_owner(x11rb::NONE, atoms.XdndSelection, x11rb::CURRENT_TIME),
                )
                .log_err();
            }
            check_reply(|| "Failed to delete XdndTypeList", state.xcb_connection.delete_property(drag.window, atoms.XdndTypeList)).log_err();
            drag_set_cursor(&mut state, drag.window, CursorStyle::Arrow);
            drag.on_end
        });
        state.xcb_connection.flush().log_err();
        drop(state);
        if let (Some(on_end), Some(taken)) = (on_end, ended) {
            log::debug!("X11 file drag over: taken {taken}");
            on_end(taken);
        }
    }

    // ShareX patch: #422
    /// The window under `position` (root coordinates) that takes XDND drops: the first one from the root down that has
    /// `XdndAware`, itself or through its `XdndProxy` (Avalonia's `FindXdndTarget`).
    fn drag_target(&self, root: xproto::Window, position: (i16, i16), _source: xproto::Window) -> Option<DragTarget> {
        let state = self.0.borrow();
        let conn = &state.xcb_connection;
        let atoms = state.atoms;
        let window_property = |window: u32, property: u32, type_: u32| {
            get_reply(|| "Failed to read an XDnD property", conn.get_property(false, window, property, type_, 0, 1))
                .ok()
                .and_then(|reply| reply.value32().and_then(|mut v| v.next()))
        };
        let mut current = root;
        for _ in 0..64 {
            let proxy = window_property(current, atoms.XdndProxy, AtomEnum::WINDOW.into())
                .filter(|&proxy| proxy != 0 && window_property(proxy, atoms.XdndProxy, AtomEnum::WINDOW.into()) == Some(proxy));
            let message_window = proxy.unwrap_or(current);
            // Any type: GPUI's own windows set it as the atom named `XA_ATOM`, not `ATOM`.
            if let Some(version) = window_property(message_window, atoms.XdndAware, AtomEnum::ANY.into())
                && (drag_source::MIN_XDND_VERSION..=255).contains(&version)
            {
                return Some(DragTarget { window: current, message_window, version: version.min(drag_source::XDND_VERSION) });
            }
            let child = get_reply(|| "Failed to translate coordinates", conn.translate_coordinates(root, current, position.0, position.1))
                .ok()?
                .child;
            if child == x11rb::NONE {
                return None;
            }
            current = child;
        }
        None
    }

    // ShareX patch: #422
    /// Answers a request for `XdndSelection`: the drag's files as `text/uri-list`, or the types it has (`TARGETS`).
    /// Anything else, or a request with no drag, is refused.
    fn answer_drag_request(&self, request: xproto::SelectionRequestEvent) {
        let state = self.0.borrow();
        let atoms = state.atoms;
        let conn = &state.xcb_connection;
        let property = if request.property == x11rb::NONE { request.target } else { request.property };
        let drag = state.drag_source.as_ref().filter(|d| d.window == request.owner);
        let answered = match drag {
            Some(drag) if request.target == atoms.TextUriList => check_reply(
                || "Failed to answer a drag data request",
                conn.change_property8(xproto::PropMode::REPLACE, request.requestor, property, atoms.TextUriList, &drag.data),
            )
            .log_err()
            .is_some(),
            Some(_) if request.target == atoms.TARGETS => check_reply(
                || "Failed to answer a drag targets request",
                conn.change_property32(xproto::PropMode::REPLACE, request.requestor, property, AtomEnum::ATOM, &[atoms.TARGETS, atoms.TextUriList]),
            )
            .log_err()
            .is_some(),
            _ => false,
        };
        let notify = xproto::SelectionNotifyEvent {
            response_type: xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property: if answered { property } else { x11rb::NONE },
        };
        check_reply(
            || "Failed to send a drag selection notify",
            conn.send_event(false, request.requestor, EventMask::NO_EVENT, notify),
        )
        .log_err();
        conn.flush().log_err();
    }

    pub(crate) fn get_window(&self, win: xproto::Window) -> Option<X11WindowStatePtr> {
        let state = self.0.borrow();
        state
            .windows
            .get(&win)
            .map(|window_reference| window_reference.window.clone())
    }

    fn handle_event(&self, event: Event) -> Option<()> {
        // A drag of files out of a window takes the pointer, the target's answers and its data requests. // ShareX patch: #422
        let Some(event) = self.file_drag_event(event) else { return Some(()) }; // ShareX patch: #422
        match event {
            Event::UnmapNotify(event) => {
                let mut state = self.0.borrow_mut();
                if let Some(window_ref) = state.windows.get_mut(&event.window) {
                    window_ref.is_mapped = false;
                }
                handle_visibility_changed(state, event.window);
            }
            Event::MapNotify(event) => {
                let mut state = self.0.borrow_mut();
                if let Some(window_ref) = state.windows.get_mut(&event.window) {
                    window_ref.is_mapped = true;
                }
                handle_visibility_changed(state, event.window);
            }
            Event::VisibilityNotify(event) => {
                let mut state = self.0.borrow_mut();
                if let Some(window_ref) = state.windows.get_mut(&event.window) {
                    window_ref.last_visibility = event.state;
                }
                handle_visibility_changed(state, event.window);
            }
            Event::ClientMessage(event) => {
                let window = self.get_window(event.window)?;
                let [atom, arg1, arg2, arg3, arg4] = event.data.as_data32();
                let delete_window_atom = self.0.borrow().atoms.WM_DELETE_WINDOW;

                if atom == delete_window_atom {
                    if window.should_close() {
                        // window "x" button clicked by user
                        // Rest of the close logic is handled in drop_window()
                        window.close();
                    }
                    return Some(());
                }

                // The external drop handler's types for the window a drag comes over, asked with no borrow held. // ShareX patch: #436
                let is_enter = event.type_ == self.0.borrow().atoms.XdndEnter; // ShareX patch: #436
                let (wanted_types, extra_types) = if is_enter { external_drop::wanted_types(DropWindow::X11(event.window)) } else { Default::default() }; // ShareX patch: #436, #1255 (extra)
                let mut state = self.0.borrow_mut();
                if atom == state.atoms._NET_WM_SYNC_REQUEST {
                    window.state.borrow_mut().last_sync_counter =
                        Some(x11rb::protocol::sync::Int64 {
                            lo: arg2,
                            hi: arg3 as i32,
                        })
                }

                if event.type_ == state.atoms.XdndEnter {
                    // An earlier drag that never left is over, and the new one starts afresh: a drop still waiting for // ShareX patch: #436
                    // its data is refused, and the handler hears its drag left. // ShareX patch: #436
                    let mut exited = None; // ShareX patch: #436
                    let mut gpui_exited = None; // ShareX patch: #254
                    let x = &state.xdnd_state; // ShareX patch: #436
                    if x.pending_drop.is_some() { // ShareX patch: #436
                        xdnd_send_finished(&state.xcb_connection, &state.atoms, x.target, x.other_window, false); // ShareX patch: #436
                    } else if x.external && x.entered { // ShareX patch: #436
                        exited = Some(DropWindow::X11(x.target)); // ShareX patch: #436
                    } else if x.other_window != x11rb::NONE && x.gpui_owns() && x.retrieved { // ShareX patch: #254
                        // GPUI holds the files of a drag that never left: it hears that drag is over, or the new // ShareX patch: #254
                        // drag's `Entered` would find its drag still active and keep the old files. // ShareX patch: #254
                        gpui_exited = Some(x.target); // ShareX patch: #254
                    } // ShareX patch: #436
                    state.xdnd_state = Xdnd::default(); // ShareX patch: #436
                    state.xdnd_state.target = event.window; // ShareX patch: #254
                    state.xdnd_state.other_window = atom;
                    if (arg1 & 0x1) == 0x1 {
                        state.xdnd_state.drag_type = xdnd_get_supported_atom(
                            &state.xcb_connection,
                            &state.atoms,
                            state.xdnd_state.other_window,
                        );
                    } else {
                        if let Some(atom) = [arg2, arg3, arg4]
                            .into_iter()
                            .find(|atom| xdnd_is_atom_supported(*atom, &state.atoms))
                        {
                            state.xdnd_state.drag_type = atom;
                        }
                    }
                    // Files go to GPUI. Without a file list, a type the handler takes over this window goes to it. // ShareX patch: #436
                    if !wanted_types.is_empty() { // ShareX patch: #436
                        let offered = xdnd_offered_atoms(&state.xcb_connection, &state.atoms, atom, arg1, [arg2, arg3, arg4]); // ShareX patch: #436
                        let wanted = xdnd_wanted_type(&state.xcb_connection, &offered, wanted_types); // ShareX patch: #436
                        if let Some((wanted_atom, _)) = &wanted { // ShareX patch: #436
                            if offered.contains(&state.atoms.TextUriList) { // ShareX patch: #436
                                state.xdnd_state.drag_type = state.atoms.TextUriList; // ShareX patch: #436
                            } else { // ShareX patch: #436
                                state.xdnd_state.drag_type = *wanted_atom; // ShareX patch: #436
                                state.xdnd_state.external = true; // ShareX patch: #436
                            } // ShareX patch: #436
                            state.xdnd_state.target = event.window; // ShareX patch: #436
                            state.xdnd_state.extra = xdnd_wanted_type(&state.xcb_connection, &offered, extra_types); // ShareX patch: #1255
                        } // ShareX patch: #436
                        state.xdnd_state.wanted = wanted; // ShareX patch: #436
                    } // ShareX patch: #436
                    // Nothing it offers can be read: no one takes it, and its drop is refused. // ShareX patch: #254
                    if state.xdnd_state.drag_type == x11rb::NONE { // ShareX patch: #254
                        state.xdnd_state.external = true; // ShareX patch: #254
                        state.xdnd_state.retrieved = true; // ShareX patch: #254
                    } // ShareX patch: #254
                    log::debug!(target: "gpui_linux::external_drop", "X11 drag entered {}: handler type {:?}, extra {:?}, external {}", event.window, state.xdnd_state.wanted, state.xdnd_state.extra, state.xdnd_state.external); // ShareX patch: #436, #1255 (extra)
                    drop(state); // ShareX patch: #254
                    if let Some(exited) = exited { // ShareX patch: #436
                        external_drop::emit(exited, ExternalDropEvent::Exited); // ShareX patch: #436
                    } // ShareX patch: #436
                    if let Some(old) = gpui_exited.and_then(|w| self.get_window(w)) { // ShareX patch: #254
                        old.handle_input(PlatformInput::FileDrop(FileDropEvent::Exited)); // ShareX patch: #254
                    } // ShareX patch: #254
                } else if state.xdnd_state.other_window != x11rb::NONE // ShareX patch: #436, #254 (every drag)
                    && [state.atoms.XdndLeave, state.atoms.XdndPosition, state.atoms.XdndDrop].contains(&event.type_) // ShareX patch: #436
                    && (atom != state.xdnd_state.other_window || event.window != state.xdnd_state.target) // ShareX patch: #436
                { // ShareX patch: #436
                    // A drag the handler may take only listens to its own source, over its own window. // ShareX patch: #436
                } else if event.type_ == state.atoms.XdndLeave {
                    let position = state.xdnd_state.position;
                    let (gpui_owns, entered) = (state.xdnd_state.gpui_owns(), state.xdnd_state.entered); // ShareX patch: #436
                    drop(state);
                    if gpui_owns { // ShareX patch: #436
                    window
                        .handle_input(PlatformInput::FileDrop(FileDropEvent::Pending { position }));
                    window.handle_input(PlatformInput::FileDrop(FileDropEvent::Exited {}));
                    } else if entered { // ShareX patch: #436
                        external_drop::emit(DropWindow::X11(event.window), ExternalDropEvent::Exited); // ShareX patch: #436
                    } // ShareX patch: #436
                    self.0.borrow_mut().xdnd_state = Xdnd::default();
                } else if event.type_ == state.atoms.XdndPosition {
                    if let Ok(pos) = get_reply(
                        || "Failed to query pointer position",
                        state.xcb_connection.query_pointer(event.window),
                    ) {
                        state.xdnd_state.position = Point::new(
                            px(pos.win_x as f32 / state.scale_factor),
                            px(pos.win_y as f32 / state.scale_factor),
                        );
                    }
                    // A drag the handler may take asks for its file list, and then its data, once each. // ShareX patch: #436
                    // ShareX patch: #254: GPUI's file drags too, so an answer for an earlier drag is never read as theirs.
                    if !state.xdnd_state.retrieved
                        && state.xdnd_state.requested.is_none() // ShareX patch: #436, #254
                    {
                        // Into a property of its own, so a late answer for an earlier drag can't overwrite it. // ShareX patch: #436
                        let property = xdnd_free_property(&state.xcb_connection, &state.atoms); // ShareX patch: #436, #254
                        let converted = check_reply( // ShareX patch: #436
                            || "Failed to convert selection for drag and drop",
                            state.xcb_connection.convert_selection(
                                event.window,
                                state.atoms.XdndSelection,
                                state.xdnd_state.drag_type,
                                property, // ShareX patch: #436
                                arg3,
                            ),
                        )
                        .log_err();
                        if converted.is_some() { // ShareX patch: #436, #254
                            xdnd_reserve_property(property, (event.window, state.xdnd_state.drag_type, arg3)); // ShareX patch: #436
                            state.xdnd_state.requested = Some(arg3); // ShareX patch: #436
                            state.xdnd_state.property = property; // ShareX patch: #436
                        } // ShareX patch: #436
                    }
                    xdnd_send_status(
                        &state.xcb_connection,
                        &state.atoms,
                        event.window,
                        state.xdnd_state.other_window,
                        // ShareX patch: #254: a refused drag is told so on every move, not accepted as a copy.
                        if state.xdnd_state.refused() { x11rb::NONE } else if state.xdnd_state.external { state.atoms.XdndActionCopy } else { arg4 }, // ShareX patch: #436, #254
                    );
                    let position = state.xdnd_state.position;
                    let (gpui_owns, entered) = (state.xdnd_state.gpui_owns(), state.xdnd_state.entered); // ShareX patch: #436
                    drop(state);
                    if gpui_owns { // ShareX patch: #436
                    window
                        .handle_input(PlatformInput::FileDrop(FileDropEvent::Pending { position }));
                    } else if entered { // ShareX patch: #436
                        external_drop::emit(DropWindow::X11(event.window), ExternalDropEvent::Moved { position }); // ShareX patch: #436
                    } // ShareX patch: #436
                } else if event.type_ == state.atoms.XdndDrop {
                    // A drag whose data was asked for and hasn't come is dropped once it has. // ShareX patch: #436
                    let gpui_owns = state.xdnd_state.gpui_owns(); // ShareX patch: #436
                    // ShareX patch: #254: GPUI's file drags too; GPUI got no `Entered`, so its drop would take nothing.
                    if !state.xdnd_state.retrieved && state.xdnd_state.requested.is_some() { // ShareX patch: #436, #254
                        state.xdnd_state.pending_drop = Some(state.xdnd_state.position); // ShareX patch: #436
                        log::debug!(target: "gpui_linux::external_drop", "X11 drop before its data: waiting"); // ShareX patch: #436
                        xdnd_refuse_later(&state); // ShareX patch: #436
                        return Some(()); // ShareX patch: #436
                    } // ShareX patch: #436
                    xdnd_send_finished(
                        &state.xcb_connection,
                        &state.atoms,
                        event.window,
                        state.xdnd_state.other_window,
                        gpui_owns || state.xdnd_state.entered, // ShareX patch: #436
                    );
                    let position = state.xdnd_state.position;
                    let entered = state.xdnd_state.entered; // ShareX patch: #436
                    drop(state);
                    if gpui_owns { // ShareX patch: #436
                    window
                        .handle_input(PlatformInput::FileDrop(FileDropEvent::Submit { position }));
                    } else if entered { // ShareX patch: #436
                        external_drop::emit(DropWindow::X11(event.window), ExternalDropEvent::Dropped { position }); // ShareX patch: #436
                    } // ShareX patch: #436
                    self.0.borrow_mut().xdnd_state = Xdnd::default();
                }
            }
            Event::SelectionNotify(event) => {
                let window = self.get_window(event.requestor)?;
                // A drag the external drop handler may take, or a late answer (or refusal) for an earlier one. // ShareX patch: #436
                // ShareX patch: #254: GPUI's own file drags come here too. Upstream read at most 4 KiB of the file list
                // from `XDND_DATA` and took any answer, also one that came after its drag had left.
                xdnd_handler_answer(&event); // ShareX patch: #436, #254
                return self.xdnd_handler_reply(window, event); // ShareX patch: #436, #254
            }
            Event::ConfigureNotify(event) => {
                let bounds = Bounds {
                    origin: Point {
                        x: event.x.into(),
                        y: event.y.into(),
                    },
                    size: Size {
                        width: event.width.into(),
                        height: event.height.into(),
                    },
                };
                let window = self.get_window(event.window)?;
                window
                    .set_bounds(bounds)
                    .context("X11: Failed to set window bounds")
                    .log_err();
            }
            Event::PropertyNotify(event) => {
                if self.xdnd_incr_part(&event) { // ShareX patch: #254
                    return Some(()); // ShareX patch: #254
                } // ShareX patch: #254
                let window = self.get_window(event.window)?;
                window
                    .property_notify(event)
                    .context("X11: Failed to handle property notify")
                    .log_err();
            }
            Event::FocusIn(event) => {
                let window = self.get_window(event.event)?;
                window.set_active(true);
                let mut state = self.0.borrow_mut();
                state.keyboard_focused_window = Some(event.event);
                if let Some(handler) = state.xim_handler.as_mut() {
                    handler.window = event.event;
                }
                drop(state);
                self.enable_ime();
            }
            Event::FocusOut(event) => {
                let window = self.get_window(event.event)?;
                window.set_active(false);
                let mut state = self.0.borrow_mut();
                // Set last scroll values to `None` so that a large delta isn't created if scrolling is done outside the window (the valuator is global)
                reset_all_pointer_device_scroll_positions(&mut state.pointer_device_states);
                state.keyboard_focused_window = None;
                if let Some(compose_state) = state.compose_state.as_mut() {
                    compose_state.reset();
                }
                state.pre_edit_text.take();
                state.restore_cursor_after_hide();
                drop(state);
                self.reset_ime();
                window.handle_ime_delete();
            }
            Event::XkbNewKeyboardNotify(_) | Event::XkbMapNotify(_) => {
                let mut state = self.0.borrow_mut();
                let xkb_state = {
                    let xkb_keymap = xkbc::x11::keymap_new_from_device(
                        &state.xkb_context,
                        &state.xcb_connection,
                        state.xkb_device_id,
                        xkbc::KEYMAP_COMPILE_NO_FLAGS,
                    );
                    xkbc::x11::state_new_from_device(
                        &xkb_keymap,
                        &state.xcb_connection,
                        state.xkb_device_id,
                    )
                };
                state.xkb = xkb_state;
                drop(state);
                self.handle_keyboard_layout_change();
            }
            Event::XkbStateNotify(event) => {
                let mut state = self.0.borrow_mut();
                let old_layout = state.xkb.serialize_layout(STATE_LAYOUT_EFFECTIVE);
                let new_layout = u32::from(event.group);
                state.xkb.update_mask(
                    event.base_mods.into(),
                    event.latched_mods.into(),
                    event.locked_mods.into(),
                    event.base_group as u32,
                    event.latched_group as u32,
                    event.locked_group.into(),
                );
                let modifiers = modifiers_from_xkb(&state.xkb);
                let capslock = capslock_from_xkb(&state.xkb);
                if state.last_modifiers_changed_event == modifiers
                    && state.last_capslock_changed_event == capslock
                {
                    drop(state);
                } else {
                    let focused_window_id = state.keyboard_focused_window?;
                    state.modifiers = modifiers;
                    state.last_modifiers_changed_event = modifiers;
                    state.capslock = capslock;
                    state.last_capslock_changed_event = capslock;
                    drop(state);

                    let focused_window = self.get_window(focused_window_id)?;
                    focused_window.handle_input(PlatformInput::ModifiersChanged(
                        ModifiersChangedEvent {
                            modifiers,
                            capslock,
                        },
                    ));
                }

                if new_layout != old_layout {
                    self.handle_keyboard_layout_change();
                }
            }
            Event::KeyPress(event) => {
                let window = self.get_window(event.event)?;
                let mut state = self.0.borrow_mut();

                let modifiers = modifiers_from_state(event.state);
                state.modifiers = modifiers;
                state.pre_key_char_down.take();
                let key_event_state = xkb_state_for_key_event(&state.xkb, event.state);

                let keystroke = {
                    let code = event.detail.into();
                    let mut keystroke = keystroke_from_xkb(&key_event_state, modifiers, code);
                    let keysym = key_event_state.key_get_one_sym(code);

                    if keysym.is_modifier_key() {
                        return Some(());
                    }

                    if let Some(mut compose_state) = state.compose_state.take() {
                        compose_state.feed(keysym);
                        match compose_state.status() {
                            xkbc::Status::Composed => {
                                state.pre_edit_text.take();
                                keystroke.key_char = compose_state.utf8();
                                if let Some(keysym) = compose_state.keysym() {
                                    keystroke.key = xkbc::keysym_get_name(keysym);
                                }
                            }
                            xkbc::Status::Composing => {
                                keystroke.key_char = None;
                                state.pre_edit_text = compose_state
                                    .utf8()
                                    .or(keystroke_underlying_dead_key(keysym));
                                let pre_edit =
                                    state.pre_edit_text.clone().unwrap_or(String::default());
                                drop(state);
                                window.handle_ime_preedit(pre_edit);
                                state = self.0.borrow_mut();
                            }
                            xkbc::Status::Cancelled => {
                                let pre_edit = state.pre_edit_text.take();
                                drop(state);
                                if let Some(pre_edit) = pre_edit {
                                    window.handle_ime_commit(pre_edit);
                                }
                                if let Some(current_key) = keystroke_underlying_dead_key(keysym) {
                                    window.handle_ime_preedit(current_key);
                                }
                                state = self.0.borrow_mut();
                                compose_state.feed(keysym);
                            }
                            _ => {}
                        }
                        state.compose_state = Some(compose_state);
                    }
                    keystroke
                };
                drop(state);
                window.handle_input(PlatformInput::KeyDown(gpui::KeyDownEvent {
                    keystroke,
                    is_held: false,
                    prefer_character_input: false,
                }));
            }
            Event::KeyRelease(event) => {
                let window = self.get_window(event.event)?;
                let mut state = self.0.borrow_mut();

                let modifiers = modifiers_from_state(event.state);
                state.modifiers = modifiers;
                let key_event_state = xkb_state_for_key_event(&state.xkb, event.state);

                let keystroke = {
                    let code = event.detail.into();
                    let keystroke = keystroke_from_xkb(&key_event_state, modifiers, code);
                    let keysym = key_event_state.key_get_one_sym(code);

                    if keysym.is_modifier_key() {
                        return Some(());
                    }

                    keystroke
                };
                drop(state);
                window.handle_input(PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke }));
            }
            Event::XinputButtonPress(event) => {
                let window = self.get_window(event.event)?;
                let mut state = self.0.borrow_mut();

                let modifiers = modifiers_from_xinput_info(event.mods);
                state.modifiers = modifiers;

                let position = point(
                    px(event.event_x as f32 / u16::MAX as f32 / state.scale_factor),
                    px(event.event_y as f32 / u16::MAX as f32 / state.scale_factor),
                );

                if state.composing && state.ximc.is_some() {
                    drop(state);
                    self.reset_ime();
                    window.handle_ime_unmark();
                    state = self.0.borrow_mut();
                } else if let Some(text) = state.pre_edit_text.take() {
                    if let Some(compose_state) = state.compose_state.as_mut() {
                        compose_state.reset();
                    }
                    drop(state);
                    window.handle_ime_commit(text);
                    state = self.0.borrow_mut();
                }
                match button_or_scroll_from_event_detail(event.detail) {
                    Some(ButtonOrScroll::Button(button)) => {
                        let click_elapsed = state.last_click.elapsed();
                        if click_elapsed < DOUBLE_CLICK_INTERVAL
                            && state
                                .last_mouse_button
                                .is_some_and(|prev_button| prev_button == button)
                            && is_within_click_distance(state.last_location, position)
                        {
                            state.current_count += 1;
                        } else {
                            state.current_count = 1;
                        }

                        state.last_click = Instant::now();
                        state.last_mouse_button = Some(button);
                        state.last_location = position;
                        let current_count = state.current_count;

                        drop(state);
                        window.handle_input(PlatformInput::MouseDown(gpui::MouseDownEvent {
                            button,
                            position,
                            modifiers,
                            click_count: current_count,
                            first_mouse: false,
                        }));
                    }
                    Some(ButtonOrScroll::Scroll(direction)) => {
                        drop(state);
                        // Emulated scroll button presses are sent simultaneously with smooth scrolling XinputMotion events.
                        // Since handling those events does the scrolling, they are skipped here.
                        if !event
                            .flags
                            .contains(xinput::PointerEventFlags::POINTER_EMULATED)
                        {
                            let scroll_delta = match direction {
                                ScrollDirection::Up => Point::new(0.0, SCROLL_LINES),
                                ScrollDirection::Down => Point::new(0.0, -SCROLL_LINES),
                                ScrollDirection::Left => Point::new(SCROLL_LINES, 0.0),
                                ScrollDirection::Right => Point::new(-SCROLL_LINES, 0.0),
                            };
                            window.handle_input(PlatformInput::Scroll(make_scroll_wheel_event(
                                position,
                                scroll_delta,
                                modifiers,
                            )));
                        }
                    }
                    None => {
                        log::error!("Unknown x11 button: {}", event.detail);
                    }
                }
            }
            Event::XinputButtonRelease(event) => {
                let window = self.get_window(event.event)?;
                let mut state = self.0.borrow_mut();
                let modifiers = modifiers_from_xinput_info(event.mods);
                state.modifiers = modifiers;

                let position = point(
                    px(event.event_x as f32 / u16::MAX as f32 / state.scale_factor),
                    px(event.event_y as f32 / u16::MAX as f32 / state.scale_factor),
                );
                match button_or_scroll_from_event_detail(event.detail) {
                    Some(ButtonOrScroll::Button(button)) => {
                        let click_count = state.current_count;
                        drop(state);
                        window.handle_input(PlatformInput::MouseUp(gpui::MouseUpEvent {
                            button,
                            position,
                            modifiers,
                            click_count,
                        }));
                    }
                    Some(ButtonOrScroll::Scroll(_)) => {}
                    None => {}
                }
            }
            Event::XinputMotion(event) => {
                let window = self.get_window(event.event)?;
                let mut state = self.0.borrow_mut();
                state.restore_cursor_after_hide();
                if window.is_blocked() {
                    // We want to set the cursor to the default arrow
                    // when the window is blocked
                    let style = CursorStyle::Arrow;

                    let current_style = state
                        .cursor_styles
                        .get(&window.x_window)
                        .unwrap_or(&CursorStyle::Arrow);
                    if *current_style != style
                        && let Some(cursor) = state.get_cursor_icon(style)
                    {
                        state.cursor_styles.insert(window.x_window, style);
                        check_reply(
                            || "Failed to set cursor style",
                            state.xcb_connection.change_window_attributes(
                                window.x_window,
                                &ChangeWindowAttributesAux {
                                    cursor: Some(cursor),
                                    ..Default::default()
                                },
                            ),
                        )
                        .log_err();
                        state.xcb_connection.flush().log_err();
                    };
                }
                let pressed_button = pressed_button_from_mask(event.button_mask[0]);
                let position = point(
                    px(event.event_x as f32 / u16::MAX as f32 / state.scale_factor),
                    px(event.event_y as f32 / u16::MAX as f32 / state.scale_factor),
                );
                let modifiers = modifiers_from_xinput_info(event.mods);
                state.modifiers = modifiers;
                drop(state);

                if event.valuator_mask[0] & 3 != 0 {
                    window.handle_input(PlatformInput::MouseMove(gpui::MouseMoveEvent {
                        position,
                        pressed_button,
                        modifiers,
                    }));
                }

                state = self.0.borrow_mut();
                if let Some(pointer) = state.pointer_device_states.get_mut(&event.sourceid) {
                    let scroll_delta = get_scroll_delta_and_update_state(pointer, &event);
                    drop(state);
                    if let Some(scroll_delta) = scroll_delta {
                        window.handle_input(PlatformInput::Scroll(make_scroll_wheel_event(
                            position,
                            scroll_delta,
                            modifiers,
                        )));
                    }
                }
            }
            Event::XinputEnter(event) if event.mode == xinput::NotifyMode::NORMAL => {
                let window = self.get_window(event.event)?;
                window.set_hovered(true);
                let mut state = self.0.borrow_mut();
                state.mouse_focused_window = Some(event.event);
                state.restore_cursor_after_hide();
            }
            Event::XinputLeave(event) if event.mode == xinput::NotifyMode::NORMAL => {
                let mut state = self.0.borrow_mut();

                // Set last scroll values to `None` so that a large delta isn't created if scrolling is done outside the window (the valuator is global)
                reset_all_pointer_device_scroll_positions(&mut state.pointer_device_states);
                state.mouse_focused_window = None;
                let pressed_button = pressed_button_from_mask(event.buttons[0]);
                let position = point(
                    px(event.event_x as f32 / u16::MAX as f32 / state.scale_factor),
                    px(event.event_y as f32 / u16::MAX as f32 / state.scale_factor),
                );
                let modifiers = modifiers_from_xinput_info(event.mods);
                state.modifiers = modifiers;
                drop(state);

                let window = self.get_window(event.event)?;
                window.handle_input(PlatformInput::MouseExited(gpui::MouseExitEvent {
                    pressed_button,
                    position,
                    modifiers,
                }));
                window.set_hovered(false);
            }
            Event::XinputHierarchy(event) => {
                let mut state = self.0.borrow_mut();
                // Temporarily use `state.pointer_device_states` to only store pointers that still have valid scroll values.
                // Any change to a device invalidates its scroll values.
                for info in event.infos {
                    if is_pointer_device(info.type_) {
                        state.pointer_device_states.remove(&info.deviceid);
                    }
                }
                if let Some(pointer_device_states) = current_pointer_device_states(
                    &state.xcb_connection,
                    &state.pointer_device_states,
                ) {
                    state.pointer_device_states = pointer_device_states;
                }
            }
            Event::XinputDeviceChanged(event) => {
                let mut state = self.0.borrow_mut();
                if let Some(pointer) = state.pointer_device_states.get_mut(&event.sourceid) {
                    reset_pointer_device_scroll_positions(pointer);
                }
            }
            Event::XinputGesturePinchBegin(event) => {
                let window = self.get_window(event.event)?;
                let mut state = self.0.borrow_mut();
                state.pinch_scale = 1.0;
                let modifiers = modifiers_from_xinput_info(event.mods);
                state.modifiers = modifiers;
                let position = point(
                    px(event.event_x as f32 / u16::MAX as f32 / state.scale_factor),
                    px(event.event_y as f32 / u16::MAX as f32 / state.scale_factor),
                );
                drop(state);
                window.handle_input(PlatformInput::Pinch(gpui::PinchEvent {
                    position,
                    delta: 0.0,
                    modifiers,
                    phase: gpui::TouchPhase::Started,
                }));
            }
            Event::XinputGesturePinchUpdate(event) => {
                let window = self.get_window(event.event)?;
                let mut state = self.0.borrow_mut();
                let modifiers = modifiers_from_xinput_info(event.mods);
                state.modifiers = modifiers;
                let position = point(
                    px(event.event_x as f32 / u16::MAX as f32 / state.scale_factor),
                    px(event.event_y as f32 / u16::MAX as f32 / state.scale_factor),
                );
                // scale is in FP16.16 format: divide by 65536 to get the float value
                let new_absolute_scale = event.scale as f32 / 65536.0;
                let previous_scale = state.pinch_scale;
                let zoom_delta = new_absolute_scale - previous_scale;
                state.pinch_scale = new_absolute_scale;
                drop(state);
                window.handle_input(PlatformInput::Pinch(gpui::PinchEvent {
                    position,
                    delta: zoom_delta,
                    modifiers,
                    phase: gpui::TouchPhase::Moved,
                }));
            }
            Event::XinputGesturePinchEnd(event) => {
                let window = self.get_window(event.event)?;
                let mut state = self.0.borrow_mut();
                state.pinch_scale = 1.0;
                let modifiers = modifiers_from_xinput_info(event.mods);
                state.modifiers = modifiers;
                let position = point(
                    px(event.event_x as f32 / u16::MAX as f32 / state.scale_factor),
                    px(event.event_y as f32 / u16::MAX as f32 / state.scale_factor),
                );
                drop(state);
                window.handle_input(PlatformInput::Pinch(gpui::PinchEvent {
                    position,
                    delta: 0.0,
                    modifiers,
                    phase: gpui::TouchPhase::Ended,
                }));
            }
            _ => {}
        };

        Some(())
    }

    fn handle_xim_callback_event(&self, event: XimCallbackEvent) {
        match event {
            XimCallbackEvent::XimXEvent(event) => {
                self.handle_event(event);
            }
            XimCallbackEvent::XimCommitEvent(window, text) => {
                self.xim_handle_commit(window, text);
            }
            XimCallbackEvent::XimPreeditEvent(window, text) => {
                self.xim_handle_preedit(window, text);
            }
        };
    }

    fn xim_handle_event(&self, event: Event) -> Option<()> {
        match event {
            Event::KeyPress(event) | Event::KeyRelease(event) => {
                let mut state = self.0.borrow_mut();
                state.pre_key_char_down = Some(keystroke_from_xkb(
                    &state.xkb,
                    state.modifiers,
                    event.detail.into(),
                ));
                let (mut ximc, mut xim_handler) = state.take_xim()?;
                drop(state);
                xim_handler.window = event.event;
                ximc.forward_event(
                    xim_handler.im_id,
                    xim_handler.ic_id,
                    xim::ForwardEventFlag::empty(),
                    &event,
                )
                .context("X11: Failed to forward XIM event")
                .log_err();
                let mut state = self.0.borrow_mut();
                state.restore_xim(ximc, xim_handler);
                drop(state);
            }
            event => {
                self.handle_event(event);
            }
        }
        Some(())
    }

    fn xim_handle_commit(&self, window: xproto::Window, text: String) -> Option<()> {
        let Some(window) = self.get_window(window) else {
            log::error!("bug: Failed to get window for XIM commit");
            return None;
        };
        let mut state = self.0.borrow_mut();
        state.composing = false;
        drop(state);
        window.handle_ime_commit(text);
        Some(())
    }

    fn xim_handle_preedit(&self, window: xproto::Window, text: String) -> Option<()> {
        let Some(window) = self.get_window(window) else {
            log::error!("bug: Failed to get window for XIM preedit");
            return None;
        };

        let mut state = self.0.borrow_mut();
        let (mut ximc, xim_handler) = state.take_xim()?;
        state.composing = !text.is_empty();
        drop(state);
        window.handle_ime_preedit(text);

        if let Some(scaled_area) = window.get_ime_area() {
            let ic_attributes = ximc
                .build_ic_attributes()
                .push(
                    xim::AttributeName::InputStyle,
                    xim::InputStyle::PREEDIT_CALLBACKS,
                )
                .push(xim::AttributeName::ClientWindow, xim_handler.window)
                .push(xim::AttributeName::FocusWindow, xim_handler.window)
                .nested_list(xim::AttributeName::PreeditAttributes, |b| {
                    b.push(
                        xim::AttributeName::SpotLocation,
                        xim::Point {
                            x: u32::from(scaled_area.origin.x + scaled_area.size.width) as i16,
                            y: u32::from(scaled_area.origin.y + scaled_area.size.height) as i16,
                        },
                    );
                })
                .build();
            ximc.set_ic_values(xim_handler.im_id, xim_handler.ic_id, ic_attributes)
                .ok();
        }
        let mut state = self.0.borrow_mut();
        state.restore_xim(ximc, xim_handler);
        drop(state);
        Some(())
    }

    fn handle_keyboard_layout_change(&self) {
        let mut state = self.0.borrow_mut();
        let layout_idx = state.xkb.serialize_layout(STATE_LAYOUT_EFFECTIVE);
        let keymap = state.xkb.get_keymap();
        let layout_name = keymap.layout_get_name(layout_idx);
        if layout_name != state.keyboard_layout.name() {
            state.keyboard_layout = LinuxKeyboardLayout::new(layout_name.to_string().into());
            let callback = state
                .common
                .borrow_mut()
                .callbacks
                .keyboard_layout_change
                .take();
            if let Some(mut callback) = callback {
                drop(state);
                callback();
                state = self.0.borrow_mut();
                state.common.borrow_mut().callbacks.keyboard_layout_change = Some(callback);
            }
        }
    }
}

impl X11Client {
    pub(crate) fn compositor_name(&self) -> &'static str {
        "X11"
    }

    pub(crate) fn with_common<R>(&self, f: impl FnOnce(&mut LinuxCommon) -> R) -> R {
        let common = self.0.borrow().common.clone();
        f(&mut common.borrow_mut())
    }

    pub(crate) fn keyboard_layout(&self) -> Box<dyn PlatformKeyboardLayout> {
        let state = self.0.borrow();
        Box::new(state.keyboard_layout.clone())
    }

    pub(crate) fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
        let state = self.0.borrow();
        let setup = state.xcb_connection.setup();
        setup
            .roots
            .iter()
            .enumerate()
            .filter_map(|(root_id, _)| {
                Some(Rc::new(
                    X11Display::new(&state.xcb_connection, state.scale_factor, root_id).ok()?,
                ) as Rc<dyn PlatformDisplay>)
            })
            .collect()
    }

    pub(crate) fn primary_display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        let state = self.0.borrow();
        X11Display::new(
            &state.xcb_connection,
            state.scale_factor,
            state.x_root_index,
        )
        .log_err()
        .map(|display| Rc::new(display) as Rc<dyn PlatformDisplay>)
    }

    #[cfg(feature = "screen-capture")]
    pub(crate) fn is_screen_capture_supported(&self) -> bool {
        true
    }

    #[cfg(feature = "screen-capture")]
    pub(crate) fn screen_capture_sources(
        &self,
    ) -> futures::channel::oneshot::Receiver<anyhow::Result<Vec<Rc<dyn gpui::ScreenCaptureSource>>>>
    {
        let foreground_executor = self.0.borrow().common.borrow().foreground_executor.clone();
        gpui::scap_screen_capture::scap_screen_sources(&foreground_executor)
    }

    pub(crate) fn open_window(
        &self,
        handle: AnyWindowHandle,
        params: WindowParams,
    ) -> anyhow::Result<Box<dyn PlatformWindow>> {
        let mut state = self.0.borrow_mut();
        let parent_window = state
            .keyboard_focused_window
            .and_then(|focused_window| state.windows.get(&focused_window))
            .map(|w| w.window.clone());
        let x_window = state
            .xcb_connection
            .generate_id()
            .context("X11: Failed to generate window ID")?;

        let xcb_connection = state.xcb_connection.clone();
        let client_side_decorations_supported = state.client_side_decorations_supported;
        let x_root_index = state.x_root_index;
        let atoms = state.atoms;
        let scale_factor = state.scale_factor;
        let appearance = state.common.borrow().appearance;
        let compositor_gpu = state.compositor_gpu.take();
        let supports_xinput_gestures = state.supports_xinput_gestures;
        let is_bgr = state
            .resource_database
            .get_string("Xft.rgba", "Xft.Rgba")
            .is_some_and(|v| v.eq_ignore_ascii_case("bgr"));
        let window = X11Window::new(
            handle,
            X11ClientStatePtr(Rc::downgrade(&self.0)),
            state.common.borrow().foreground_executor.clone(),
            state.gpu_context.clone(),
            compositor_gpu,
            params,
            &xcb_connection,
            client_side_decorations_supported,
            x_root_index,
            x_window,
            &atoms,
            scale_factor,
            appearance,
            parent_window,
            supports_xinput_gestures,
            is_bgr,
        )?;
        check_reply(
            || "Failed to set XdndAware property",
            state.xcb_connection.change_property32(
                xproto::PropMode::REPLACE,
                x_window,
                state.atoms.XdndAware,
                state.atoms.XA_ATOM,
                &[5],
            ),
        )
        .log_err();
        xcb_flush(&state.xcb_connection);

        let window_ref = WindowRef {
            window: window.0.clone(),
            refresh_state: None,
            last_visibility: Visibility::UNOBSCURED,
            is_mapped: false,
        };

        state.windows.insert(x_window, window_ref);
        Ok(Box::new(window))
    }

    pub(crate) fn set_cursor_style(&self, style: CursorStyle) {
        let mut state = self.0.borrow_mut();
        let Some(focused_window) = state.mouse_focused_window else {
            return;
        };
        let current_style = state
            .cursor_styles
            .get(&focused_window)
            .unwrap_or(&CursorStyle::Arrow);

        let window = state
            .mouse_focused_window
            .and_then(|w| state.windows.get(&w));

        let should_change = *current_style != style
            && (window.is_none() || window.is_some_and(|w| !w.is_blocked()));

        if !should_change {
            return;
        }

        state.cursor_styles.insert(focused_window, style);

        // Don't clobber the invisible cursor; restore reads back from `cursor_styles`.
        if state.cursor_hidden_window == Some(focused_window) {
            return;
        }

        let Some(cursor) = state.get_cursor_icon(style) else {
            return;
        };

        check_reply(
            || "Failed to set cursor style",
            state.xcb_connection.change_window_attributes(
                focused_window,
                &ChangeWindowAttributesAux {
                    cursor: Some(cursor),
                    ..Default::default()
                },
            ),
        )
        .log_err();
        state.xcb_connection.flush().log_err();
    }

    pub(crate) fn hide_cursor_until_mouse_moves(&self) {
        self.0.borrow_mut().hide_cursor_until_mouse_moves();
    }

    pub(crate) fn is_cursor_visible(&self) -> bool {
        self.0.borrow().cursor_hidden_window.is_none()
    }

    pub(crate) fn open_uri(&self, uri: &str) {
        open_uri_internal(
            self.with_common(|c| c.background_executor.clone()),
            uri,
            None,
            self.graphical_environment(),
        );
    }

    pub(crate) fn reveal_path(&self, path: PathBuf) {
        reveal_path_internal(
            self.with_common(|c| c.background_executor.clone()),
            path,
            None,
            self.graphical_environment(),
        );
    }

    pub(crate) fn write_to_primary(&self, item: gpui::ClipboardItem) {
        let state = self.0.borrow_mut();
        state
            .clipboard
            .set_text(
                std::borrow::Cow::Owned(item.text().unwrap_or_default()),
                clipboard::ClipboardKind::Primary,
                clipboard::WaitConfig::None,
            )
            .context("X11 Failed to write to clipboard (primary)")
            .log_with_level(log::Level::Debug);
    }

    pub(crate) fn write_to_clipboard(&self, item: gpui::ClipboardItem) {
        let mut state = self.0.borrow_mut();
        state
            .clipboard
            .set_text(
                std::borrow::Cow::Owned(item.text().unwrap_or_default()),
                clipboard::ClipboardKind::Clipboard,
                clipboard::WaitConfig::None,
            )
            .context("X11: Failed to write to clipboard (clipboard)")
            .log_with_level(log::Level::Debug);
        state.clipboard_item.replace(item);
    }

    pub(crate) fn read_from_primary(&self) -> Option<gpui::ClipboardItem> {
        let state = self.0.borrow_mut();
        state
            .clipboard
            .get_any(clipboard::ClipboardKind::Primary)
            .context("X11: Failed to read from clipboard (primary)")
            .log_with_level(log::Level::Debug)
    }

    pub(crate) fn read_from_clipboard(&self) -> Option<gpui::ClipboardItem> {
        let state = self.0.borrow_mut();
        // if the last copy was from this app, return our cached item
        // which has metadata attached.
        if state
            .clipboard
            .is_owner(clipboard::ClipboardKind::Clipboard)
        {
            return state.clipboard_item.clone();
        }
        state
            .clipboard
            .get_any(clipboard::ClipboardKind::Clipboard)
            .context("X11: Failed to read from clipboard (clipboard)")
            .log_with_level(log::Level::Debug)
    }

    pub(crate) fn active_window(&self) -> Option<AnyWindowHandle> {
        let state = self.0.borrow();
        state.keyboard_focused_window.and_then(|focused_window| {
            state
                .windows
                .get(&focused_window)
                .map(|window| window.handle())
        })
    }

    pub(crate) fn window_stack(&self) -> Option<Vec<AnyWindowHandle>> {
        let state = self.0.borrow();
        let root = state.xcb_connection.setup().roots[state.x_root_index].root;

        let reply = state
            .xcb_connection
            .get_property(
                false,
                root,
                state.atoms._NET_CLIENT_LIST_STACKING,
                xproto::AtomEnum::WINDOW,
                0,
                u32::MAX,
            )
            .ok()?
            .reply()
            .ok()?;

        let window_ids = reply
            .value
            .chunks_exact(4)
            .filter_map(|chunk| chunk.try_into().ok().map(u32::from_ne_bytes))
            .collect::<Vec<xproto::Window>>();

        let mut handles = Vec::new();

        // We need to reverse, since _NET_CLIENT_LIST_STACKING has
        // a back-to-front order.
        // See: https://specifications.freedesktop.org/wm-spec/1.3/ar01s03.html
        for window_ref in window_ids
            .iter()
            .rev()
            .filter_map(|&win| state.windows.get(&win))
        {
            handles.push(window_ref.handle());
        }

        Some(handles)
    }

    pub(crate) fn window_identifier(
        &self,
    ) -> impl Future<Output = Option<WindowIdentifier>> + Send + 'static {
        let state = self.0.borrow();
        state
            .keyboard_focused_window
            .and_then(|focused_window| state.windows.get(&focused_window))
            .map(|window| window.window.x_window as u64)
            .map(|x_window| std::future::ready(Some(WindowIdentifier::from_xid(x_window))))
            .unwrap_or(std::future::ready(None))
    }
}

impl X11ClientState {
    fn has_xim(&self) -> bool {
        self.ximc.is_some() && self.xim_handler.is_some()
    }

    fn take_xim(&mut self) -> Option<(X11rbClient<Rc<XCBConnection>>, XimHandler)> {
        let ximc = self
            .ximc
            .take()
            .ok_or(anyhow!("bug: XIM connection not set"))
            .log_err()?;
        if let Some(xim_handler) = self.xim_handler.take() {
            Some((ximc, xim_handler))
        } else {
            self.ximc = Some(ximc);
            log::error!("bug: XIM handler not set");
            None
        }
    }

    fn restore_xim(&mut self, ximc: X11rbClient<Rc<XCBConnection>>, xim_handler: XimHandler) {
        self.ximc = Some(ximc);
        self.xim_handler = Some(xim_handler);
    }

    fn update_refresh_loop(&mut self, x_window: xproto::Window) {
        let Some(window_ref) = self.windows.get_mut(&x_window) else {
            return;
        };
        let is_visible = window_ref.visibility().is_visible();
        match (is_visible, window_ref.refresh_state.take()) {
            (false, refresh_state @ Some(RefreshState::Hidden { .. }))
            | (false, refresh_state @ None)
            | (true, refresh_state @ Some(RefreshState::PeriodicRefresh { .. })) => {
                window_ref.refresh_state = refresh_state;
            }
            (
                false,
                Some(RefreshState::PeriodicRefresh {
                    refresh_rate,
                    event_loop_token,
                }),
            ) => {
                self.loop_handle.remove(event_loop_token);
                window_ref.refresh_state = Some(RefreshState::Hidden { refresh_rate });
            }
            (true, Some(RefreshState::Hidden { refresh_rate })) => {
                let event_loop_token = self.start_refresh_loop(x_window, refresh_rate);
                let Some(window_ref) = self.windows.get_mut(&x_window) else {
                    return;
                };
                window_ref.refresh_state = Some(RefreshState::PeriodicRefresh {
                    refresh_rate,
                    event_loop_token,
                });
            }
            (true, None) => {
                let Some(screen_resources) = get_reply(
                    || "Failed to get screen resources",
                    self.xcb_connection
                        .randr_get_screen_resources_current(x_window),
                )
                .log_err() else {
                    return;
                };

                // Ideally this would be re-queried when the window changes screens, but there
                // doesn't seem to be an efficient / straightforward way to do this. Should also be
                // updated when screen configurations change.
                let mode_info = screen_resources.crtcs.iter().find_map(|crtc| {
                    let crtc_info = self
                        .xcb_connection
                        .randr_get_crtc_info(*crtc, x11rb::CURRENT_TIME)
                        .ok()?
                        .reply()
                        .ok()?;

                    screen_resources
                        .modes
                        .iter()
                        .find(|m| m.id == crtc_info.mode)
                });
                let refresh_rate = match mode_info {
                    Some(mode_info) => mode_refresh_rate(mode_info),
                    None => {
                        log::error!(
                            "Failed to get screen mode info from xrandr, \
                            defaulting to 60hz refresh rate."
                        );
                        Duration::from_micros(1_000_000 / 60)
                    }
                };

                let event_loop_token = self.start_refresh_loop(x_window, refresh_rate);
                let Some(window_ref) = self.windows.get_mut(&x_window) else {
                    return;
                };
                window_ref.refresh_state = Some(RefreshState::PeriodicRefresh {
                    refresh_rate,
                    event_loop_token,
                });
            }
        }
    }

    #[must_use]
    fn start_refresh_loop(
        &self,
        x_window: xproto::Window,
        refresh_rate: Duration,
    ) -> RegistrationToken {
        self.loop_handle
            .insert_source(calloop::timer::Timer::immediate(), {
                let this = self.this.clone();
                move |mut instant, (), _| {
                    let Some(client) = this.get_client() else {
                        return calloop::timer::TimeoutAction::Drop;
                    };
                    let xcb_connection = {
                        let mut state = client.0.borrow_mut();
                        let xcb_connection = state.xcb_connection.clone();
                        if let Some(window) = state.windows.get_mut(&x_window) {
                            let window = window.window.clone();
                            drop(state);
                            window.refresh(RequestFrameOptions {
                                require_presentation: false,
                                force_render: false,
                                signal_at: PlatformFrameSignal::capture(|| instant),
                                signal_source: FrameRequestSource::LocalSchedule,
                            });
                        }
                        xcb_connection
                    };
                    client.process_x11_events(&xcb_connection).log_err();

                    // Take into account that some frames have been skipped
                    let now = Instant::now();
                    while instant < now {
                        instant += refresh_rate;
                    }
                    calloop::timer::TimeoutAction::ToInstant(instant)
                }
            })
            .expect("Failed to initialize window refresh timer")
    }

    fn get_cursor_icon(&mut self, style: CursorStyle) -> Option<xproto::Cursor> {
        if let Some(cursor) = self.cursor_cache.get(&style) {
            return *cursor;
        }

        let result = 'outer: {
            let mut errors = String::new();
            let cursor_icon_names = cursor_style_to_icon_names(style);
            for cursor_icon_name in cursor_icon_names {
                match self
                    .cursor_handle
                    .load_cursor(&self.xcb_connection, cursor_icon_name)
                {
                    Ok(loaded_cursor) => {
                        if loaded_cursor != x11rb::NONE {
                            break 'outer Ok(loaded_cursor);
                        }
                    }
                    Err(err) => {
                        errors.push_str(&err.to_string());
                        errors.push('\n');
                    }
                }
            }
            if errors.is_empty() {
                Err(anyhow!(
                    "errors while loading cursor icons {:?}:\n{}",
                    cursor_icon_names,
                    errors
                ))
            } else {
                Err(anyhow!("did not find cursor icons {:?}", cursor_icon_names))
            }
        };

        let cursor = match result {
            Ok(cursor) => Some(cursor),
            Err(err) => {
                match self
                    .cursor_handle
                    .load_cursor(&self.xcb_connection, DEFAULT_CURSOR_ICON_NAME)
                {
                    Ok(default) => {
                        log_cursor_icon_warning(err.context(format!(
                            "X11: error loading cursor icon, falling back on default icon '{}'",
                            DEFAULT_CURSOR_ICON_NAME
                        )));
                        Some(default)
                    }
                    Err(default_err) => {
                        log_cursor_icon_warning(err.context(default_err).context(format!(
                            "X11: error loading default cursor fallback '{}'",
                            DEFAULT_CURSOR_ICON_NAME
                        )));
                        None
                    }
                }
            }
        };

        self.cursor_cache.insert(style, cursor);
        cursor
    }

    fn get_or_create_invisible_cursor(&mut self) -> Option<xproto::Cursor> {
        if let Some(cursor) = self.invisible_cursor_cache {
            return Some(cursor);
        }
        let cursor = create_invisible_cursor(&self.xcb_connection)
            .context("X11: error while creating invisible cursor")
            .log_err()?;
        self.invisible_cursor_cache = Some(cursor);
        Some(cursor)
    }

    fn hide_cursor_until_mouse_moves(&mut self) {
        if self.cursor_hidden_window.is_some() {
            return;
        }
        let Some(focused_window) = self.mouse_focused_window else {
            // No window to apply the per-window invisible cursor to.
            return;
        };
        let Some(invisible_cursor) = self.get_or_create_invisible_cursor() else {
            return;
        };
        check_reply(
            || "Failed to hide cursor",
            self.xcb_connection.change_window_attributes(
                focused_window,
                &ChangeWindowAttributesAux {
                    cursor: Some(invisible_cursor),
                    ..Default::default()
                },
            ),
        )
        .log_err();
        self.xcb_connection.flush().log_err();
        self.cursor_hidden_window = Some(focused_window);
    }

    fn restore_cursor_after_hide(&mut self) {
        let Some(hidden_window) = self.cursor_hidden_window.take() else {
            return;
        };
        let style = self
            .cursor_styles
            .get(&hidden_window)
            .copied()
            .unwrap_or(CursorStyle::Arrow);
        let Some(cursor) = self.get_cursor_icon(style) else {
            log::warn!(
                "X11: no cursor icon available to restore {:?} after hide; cursor may stay invisible",
                style
            );
            return;
        };
        check_reply(
            || "Failed to restore cursor style after hide",
            self.xcb_connection.change_window_attributes(
                hidden_window,
                &ChangeWindowAttributesAux {
                    cursor: Some(cursor),
                    ..Default::default()
                },
            ),
        )
        .log_err();
        self.xcb_connection.flush().log_err();
    }
}

// Adapted from:
// https://docs.rs/winit/0.29.11/src/winit/platform_impl/linux/x11/monitor.rs.html#103-111
pub fn mode_refresh_rate(mode: &randr::ModeInfo) -> Duration {
    if mode.dot_clock == 0 || mode.htotal == 0 || mode.vtotal == 0 {
        return Duration::from_millis(16);
    }

    let millihertz = mode.dot_clock as u64 * 1_000 / (mode.htotal as u64 * mode.vtotal as u64);
    let micros = 1_000_000_000 / millihertz;
    log::info!("Refreshing every {}ms", micros / 1_000);
    Duration::from_micros(micros)
}

/// Applies a mapped/obscured change to the refresh loop and reports the
/// resulting visibility to the window. Consumes the client borrow because the
/// visibility callback re-enters GPUI.
fn handle_visibility_changed(mut state: RefMut<'_, X11ClientState>, x_window: xproto::Window) {
    state.update_refresh_loop(x_window);
    let Some(window_ref) = state.windows.get(&x_window) else {
        return;
    };
    let visibility = window_ref.visibility();
    let window = window_ref.window.clone();
    drop(state);
    window.set_visibility(visibility);
}

fn fp3232_to_f32(value: xinput::Fp3232) -> f32 {
    value.integral as f32 + value.frac as f32 / u32::MAX as f32
}

fn detect_compositor_gpu(
    xcb_connection: &XCBConnection,
    screen: &xproto::Screen,
) -> Option<CompositorGpuHint> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;

    xcb_connection
        .extension_information(dri3::X11_EXTENSION_NAME)
        .ok()??;

    let reply = dri3::open(xcb_connection, screen.root, 0)
        .ok()?
        .reply()
        .ok()?;
    let fd = reply.device_fd;

    let path = format!("/proc/self/fd/{}", fd.as_raw_fd());
    let metadata = std::fs::metadata(&path).ok()?;

    crate::linux::compositor_gpu_hint_from_dev_t(metadata.rdev())
}

fn check_compositor_present(xcb_connection: &XCBConnection, root: xproto::Window) -> bool {
    // Method 1: Check for _NET_WM_CM_S{root}
    let atom_name = format!("_NET_WM_CM_S{}", root);
    let atom1 = get_reply(
        || format!("Failed to intern {atom_name}"),
        xcb_connection.intern_atom(false, atom_name.as_bytes()),
    );
    let method1 = match atom1.log_with_level(Level::Debug) {
        Some(reply) if reply.atom != x11rb::NONE => {
            let atom = reply.atom;
            get_reply(
                || format!("Failed to get {atom_name} owner"),
                xcb_connection.get_selection_owner(atom),
            )
            .map(|reply| reply.owner != 0)
            .log_with_level(Level::Debug)
            .unwrap_or(false)
        }
        _ => false,
    };

    // Method 2: Check for _NET_WM_CM_OWNER
    let atom_name = "_NET_WM_CM_OWNER";
    let atom2 = get_reply(
        || format!("Failed to intern {atom_name}"),
        xcb_connection.intern_atom(false, atom_name.as_bytes()),
    );
    let method2 = match atom2.log_with_level(Level::Debug) {
        Some(reply) if reply.atom != x11rb::NONE => {
            let atom = reply.atom;
            get_reply(
                || format!("Failed to get {atom_name}"),
                xcb_connection.get_property(false, root, atom, xproto::AtomEnum::WINDOW, 0, 1),
            )
            .map(|reply| reply.value_len > 0)
            .unwrap_or(false)
        }
        _ => return false,
    };

    // Method 3: Check for _NET_SUPPORTING_WM_CHECK
    let atom_name = "_NET_SUPPORTING_WM_CHECK";
    let atom3 = get_reply(
        || format!("Failed to intern {atom_name}"),
        xcb_connection.intern_atom(false, atom_name.as_bytes()),
    );
    let method3 = match atom3.log_with_level(Level::Debug) {
        Some(reply) if reply.atom != x11rb::NONE => {
            let atom = reply.atom;
            get_reply(
                || format!("Failed to get {atom_name}"),
                xcb_connection.get_property(false, root, atom, xproto::AtomEnum::WINDOW, 0, 1),
            )
            .map(|reply| reply.value_len > 0)
            .unwrap_or(false)
        }
        _ => return false,
    };

    log::debug!(
        "Compositor detection: _NET_WM_CM_S?={}, _NET_WM_CM_OWNER={}, _NET_SUPPORTING_WM_CHECK={}",
        method1,
        method2,
        method3
    );

    method1 || method2 || method3
}

fn check_gtk_frame_extents_supported(
    xcb_connection: &XCBConnection,
    atoms: &XcbAtoms,
    root: xproto::Window,
) -> bool {
    let Some(supported_atoms) = get_reply(
        || "Failed to get _NET_SUPPORTED",
        xcb_connection.get_property(
            false,
            root,
            atoms._NET_SUPPORTED,
            xproto::AtomEnum::ATOM,
            0,
            1024,
        ),
    )
    .log_with_level(Level::Debug) else {
        return false;
    };

    let supported_atom_ids: Vec<u32> = supported_atoms
        .value
        .chunks_exact(4)
        .filter_map(|chunk| chunk.try_into().ok().map(u32::from_ne_bytes))
        .collect();

    supported_atom_ids.contains(&atoms._GTK_FRAME_EXTENTS)
}

fn xdnd_is_atom_supported(atom: u32, atoms: &XcbAtoms) -> bool {
    atom == atoms.TEXT
        || atom == atoms.STRING
        || atom == atoms.UTF8_STRING
        || atom == atoms.TEXT_PLAIN
        || atom == atoms.TEXT_PLAIN_UTF8
        || atom == atoms.TextUriList
}

fn xdnd_get_supported_atom(
    xcb_connection: &XCBConnection,
    supported_atoms: &XcbAtoms,
    target: xproto::Window,
) -> u32 {
    if let Some(reply) = get_reply(
        || "Failed to get XDnD supported atoms",
        xcb_connection.get_property(
            false,
            target,
            supported_atoms.XdndTypeList,
            AtomEnum::ANY,
            0,
            1024,
        ),
    )
    .log_with_level(Level::Warn)
        && let Some(atoms) = reply.value32()
    {
        for atom in atoms {
            if xdnd_is_atom_supported(atom, supported_atoms) {
                return atom;
            }
        }
    }
    0
}

// ShareX patch: #436
/// A drag the external drop handler may take whose data didn't come: a drop waiting for it is refused, and a drag
/// still over the window is taken by no one (its drop is refused).
fn xdnd_refuse(state: &mut X11ClientState) {
    if state.xdnd_state.pending_drop.is_some() {
        let x = &state.xdnd_state;
        xdnd_send_finished(&state.xcb_connection, &state.atoms, x.target, x.other_window, false);
        state.xdnd_state = Xdnd::default();
    } else {
        state.xdnd_state.external = true;
        state.xdnd_state.retrieved = true;
    }
}

// ShareX patch: #1255
/// Asks the drag's source for its data as `type_`, into a property no earlier request waits on, as the drag's one
/// outstanding request. Returns false when the request couldn't be made.
fn xdnd_request(state: &mut X11ClientState, requestor: xproto::Window, type_: u32, time: u32) -> bool {
    let property = xdnd_free_property(&state.xcb_connection, &state.atoms);
    let converted = check_reply(
        || "Failed to convert selection for drag and drop",
        state.xcb_connection.convert_selection(requestor, state.atoms.XdndSelection, type_, property, time),
    )
    .log_err();
    if converted.is_none() {
        return false;
    }
    xdnd_reserve_property(property, (requestor, type_, time));
    state.xdnd_state.drag_type = type_;
    state.xdnd_state.requested = Some(time);
    state.xdnd_state.property = property;
    true
}

// ShareX patch: #436
/// How long a drop waits for its data before it is refused.
const XDND_DROP_TIMEOUT: Duration = Duration::from_secs(5);

// ShareX patch: #436
/// Refuses the drop waiting for its data in `state` if it still waits after [`XDND_DROP_TIMEOUT`], so a source that
/// never answers isn't left waiting for `XdndFinished`.
fn xdnd_refuse_later(state: &X11ClientState) {
    let (this, source, requested) = (state.this.clone(), state.xdnd_state.other_window, state.xdnd_state.requested);
    state
        .loop_handle
        .insert_source(calloop::timer::Timer::from_duration(XDND_DROP_TIMEOUT), move |_, (), _| {
            if let Some(client) = this.get_client() {
                let mut state = client.0.borrow_mut();
                let x = &state.xdnd_state;
                if x.pending_drop.is_some() && x.other_window == source && x.requested == requested {
                    // ShareX patch: #1255: only the extra type is missing: the drop takes the handler's type alone.
                    if x.read.is_some() {
                        log::warn!("a dropped drag's extra type didn't come: the drop goes without it");
                        let answer = xproto::SelectionNotifyEvent { requestor: x.target, time: requested.unwrap_or_default(), ..Default::default() };
                        drop(state);
                        let window = client.get_window(answer.requestor);
                        let mut state = client.0.borrow_mut();
                        match window {
                            Some(window) => _ = client.xdnd_data(state, window, answer, None),
                            None => xdnd_refuse(&mut state),
                        }
                        return calloop::timer::TimeoutAction::Drop;
                    }
                    log::warn!("a dropped drag's data didn't come: the drop is refused");
                    xdnd_refuse(&mut state);
                }
            }
            calloop::timer::TimeoutAction::Drop
        })
        .log_err();
}

// ShareX patch: #436
/// A property the answers for drags the handler may take go in, and the request (requestor, target, time) whose
/// answer it still waits for, if any. One an `INCR` transfer was left in waits for good ([`xdnd_keep_property`]).
struct XdndProperty {
    atom: u32,
    waiting: Option<(xproto::Window, u32, u32)>,
}

thread_local! {
    // ShareX patch: #436
    static XDND_PROPERTIES: RefCell<Vec<XdndProperty>> = const { RefCell::new(Vec::new()) };
}

// ShareX patch: #436
/// A property for a new request for a drag the handler may take that no earlier request still waits on, so a late
/// answer for an earlier drag can't land where a newer request reads. A new one (`_SHAREX_XDND_DATA_<n>`) is made
/// only when every one made so far waits, which takes a source that never answered. `XDND_DATA` if it can't be made.
fn xdnd_free_property(xcb_connection: &XCBConnection, atoms: &XcbAtoms) -> u32 {
    XDND_PROPERTIES.with_borrow_mut(|properties| {
        if let Some(free) = properties.iter().find(|p| p.waiting.is_none()) {
            return free.atom;
        }
        let name = format!("_SHAREX_XDND_DATA_{}", properties.len());
        match get_reply(|| "Failed to intern a drag data property", xcb_connection.intern_atom(false, name.as_bytes())).log_err() {
            Some(reply) => {
                properties.push(XdndProperty { atom: reply.atom, waiting: None });
                reply.atom
            }
            None => atoms.XDND_DATA,
        }
    })
}

// ShareX patch: #436
/// Marks `property` as waiting for the answer to the request (`requestor`, `target`, `time`) just made.
fn xdnd_reserve_property(property: u32, request: (xproto::Window, u32, u32)) {
    XDND_PROPERTIES.with_borrow_mut(|properties| {
        if let Some(p) = properties.iter_mut().find(|p| p.atom == property) {
            p.waiting = Some(request);
        }
    })
}

// ShareX patch: #436
/// Whether a `SelectionNotify` answers a request for a drag the handler may take, or is in one of its properties. The
/// property its request waited on is free again. A refusal (property `NONE`) is matched by its request alone.
fn xdnd_handler_answer(event: &xproto::SelectionNotifyEvent) -> bool {
    let request = (event.requestor, event.target, event.time);
    XDND_PROPERTIES.with_borrow_mut(|properties| {
        if let Some(p) = properties
            .iter_mut()
            .find(|p| p.waiting == Some(request) && (event.property == x11rb::NONE || event.property == p.atom))
        {
            p.waiting = None;
            return true;
        }
        event.property != x11rb::NONE && properties.iter().any(|p| p.atom == event.property)
    })
}

// ShareX patch: #436
/// Never uses `property` again while `window` is open: an `INCR` transfer was left in it there, and its source may
/// still write to it. The request it waits for (no target) is one no answer matches.
fn xdnd_keep_property(property: u32, window: xproto::Window) {
    xdnd_reserve_property(property, (window, x11rb::NONE, 0));
}

// ShareX patch: #436
/// Frees the properties requests for `window` wait on, once it is gone: no answer for it will come.
fn xdnd_forget_window(window: xproto::Window) {
    XDND_PROPERTIES.with_borrow_mut(|properties| {
        for p in properties.iter_mut().filter(|p| p.waiting.is_some_and(|(requestor, _, _)| requestor == window)) {
            p.waiting = None;
        }
    })
}

// ShareX patch: #436
/// An answer in one of the handler's properties that no request reads: the property is emptied, or kept for good when
/// an `INCR` transfer was left in it, whose source would write there again once it is emptied.
fn xdnd_discard_answer(xcb_connection: &XCBConnection, window: xproto::Window, property: u32) {
    if property == x11rb::NONE || !XDND_PROPERTIES.with_borrow(|properties| properties.iter().any(|p| p.atom == property)) {
        return;
    }
    let type_ = get_reply(|| "Failed to get the drag's data", xcb_connection.get_property(false, window, property, AtomEnum::ANY, 0, 0))
        .log_err()
        .map(|reply| reply.type_);
    let incr = get_reply(|| "Failed to intern INCR", xcb_connection.intern_atom(true, b"INCR")).log_err().map(|r| r.atom);
    if type_.is_some() && type_ == incr {
        xdnd_keep_property(property, window);
    } else {
        check_reply(|| "Failed to delete the drag's data", xcb_connection.delete_property(window, property)).log_err();
    }
}

// ShareX patch: #436
/// Every type a drag offers: its `XdndTypeList` when the source has more than three, else the three of `XdndEnter`.
fn xdnd_offered_atoms(
    xcb_connection: &XCBConnection,
    atoms: &XcbAtoms,
    source: xproto::Window,
    flags: u32,
    first_three: [u32; 3],
) -> Vec<u32> {
    if flags & 0x1 == 0 {
        return first_three.into_iter().filter(|&a| a != 0).collect();
    }
    get_reply(
        || "Failed to get XDnD type list",
        xcb_connection.get_property(false, source, atoms.XdndTypeList, AtomEnum::ANY, 0, 1024),
    )
    .log_with_level(Level::Warn)
    .and_then(|reply| reply.value32().map(|v| v.collect()))
    .unwrap_or_default()
}

// ShareX patch: #436
/// The first of `wanted` (the external drop handler's types) that `offered` has, with its atom.
fn xdnd_wanted_type(xcb_connection: &XCBConnection, offered: &[u32], wanted: Vec<String>) -> Option<(u32, String)> {
    wanted.into_iter().find_map(|name| {
        let atom = get_reply(
            || "Failed to intern a drop type",
            xcb_connection.intern_atom(true, name.as_bytes()),
        )
        .log_err()?
        .atom;
        (atom != 0 && offered.contains(&atom)).then_some((atom, name))
    })
}

// ShareX patch: #436, #254
/// What a drag's source put in a property in answer to a request.
#[derive(Debug, PartialEq)]
enum XdndData {
    /// The data, in bytes.
    Read(Vec<u8>),
    /// None, or none that can be read: not 8-bit, or over 64 MiB.
    Missing,
    /// The data comes in parts (`INCR`): the property is left as it is, as deleting it asks for the first part.
    Incr,
}

// ShareX patch: #436, #254 (`INCR` is read now, by the caller)
/// The data a drag's source put in `property` on `window`, which is deleted after, unless it is sent in parts.
fn xdnd_read_data(xcb_connection: &XCBConnection, window: xproto::Window, property: u32) -> XdndData {
    // At most 64 MiB, in 4-byte units.
    let Some(reply) = get_reply(
        || "Failed to get the drag's data",
        xcb_connection.get_property(false, window, property, AtomEnum::ANY, 0, (XDND_MAX_DATA / 4) as u32),
    )
    .log_err() else {
        return XdndData::Missing;
    };
    if reply.type_ == x11rb::NONE {
        return XdndData::Missing;
    }
    let incr = get_reply(|| "Failed to intern INCR", xcb_connection.intern_atom(true, b"INCR"))
        .log_err()
        .map(|r| r.atom);
    if incr == Some(reply.type_) {
        return XdndData::Incr;
    }
    check_reply(|| "Failed to delete the drag's data", xcb_connection.delete_property(window, property)).log_err();
    if reply.format != 8 || reply.bytes_after != 0 {
        log::warn!("drag data in {}-bit units or over 64 MiB is not read", reply.format);
        return XdndData::Missing;
    }
    XdndData::Read(reply.value)
}

// ShareX patch: #254
/// Frees `property` once the `INCR` transfer in it is over.
fn xdnd_release_property(property: u32) {
    XDND_PROPERTIES.with_borrow_mut(|properties| {
        if let Some(p) = properties.iter_mut().find(|p| p.atom == property) {
            p.waiting = None;
        }
    })
}

// ShareX patch: #422
/// How long a drag of files out of a window waits for the target's `XdndStatus` or `XdndFinished`.
const DRAG_SOURCE_TIMEOUT: Duration = Duration::from_secs(5);

// ShareX patch: #422
/// (Re)starts the drag's timer: when it runs out before a newer one starts, the drag gives up.
fn drag_start_timer(state: &mut X11ClientState) {
    let Some(drag) = state.drag_source.as_mut() else { return };
    drag.timer += 1;
    let (this, timer, window) = (state.this.clone(), drag.timer, drag.window);
    state
        .loop_handle
        .insert_source(calloop::timer::Timer::from_duration(DRAG_SOURCE_TIMEOUT), move |_, (), _| {
            if let Some(client) = this.get_client() {
                let current = client.0.borrow().drag_source.as_ref().is_some_and(|d| d.timer == timer && d.window == window);
                if current {
                    log::warn!("a drag of files out of a window got no answer: it is cancelled");
                    let out = client.with_drag(|d| d.timed_out());
                    client.apply_drag(out);
                }
            }
            calloop::timer::TimeoutAction::Drop
        })
        .log_err();
}

// ShareX patch: #422
/// Shows `style` as the pointer over `window`, which the drag's grab shows wherever the pointer is.
fn drag_set_cursor(state: &mut X11ClientState, window: xproto::Window, style: CursorStyle) {
    if state.cursor_styles.get(&window) == Some(&style) {
        return;
    }
    let Some(cursor) = state.get_cursor_icon(style) else { return };
    state.cursor_styles.insert(window, style);
    check_reply(
        || "Failed to set the drag cursor",
        state.xcb_connection.change_window_attributes(window, &ChangeWindowAttributesAux { cursor: Some(cursor), ..Default::default() }),
    )
    .log_err();
}

fn xdnd_send_finished(
    xcb_connection: &XCBConnection,
    atoms: &XcbAtoms,
    source: xproto::Window,
    target: xproto::Window,
    accepted: bool, // ShareX patch: #436
) {
    let action = if accepted { atoms.XdndActionCopy } else { x11rb::NONE }; // ShareX patch: #436
    let message = ClientMessageEvent {
        format: 32,
        window: target,
        type_: atoms.XdndFinished,
        data: ClientMessageData::from([source, accepted as u32, action, 0, 0]), // ShareX patch: #436
        sequence: 0,
        response_type: xproto::CLIENT_MESSAGE_EVENT,
    };
    check_reply(
        || "Failed to send XDnD finished event",
        xcb_connection.send_event(false, target, EventMask::default(), message),
    )
    .log_err();
    xcb_connection.flush().log_err();
}

fn xdnd_send_status(
    xcb_connection: &XCBConnection,
    atoms: &XcbAtoms,
    source: xproto::Window,
    target: xproto::Window,
    action: u32,
) {
    let message = ClientMessageEvent {
        format: 32,
        window: target,
        type_: atoms.XdndStatus,
        data: ClientMessageData::from([source, (action != x11rb::NONE) as u32, 0, 0, action]), // ShareX patch: #254 (no action: refused)
        sequence: 0,
        response_type: xproto::CLIENT_MESSAGE_EVENT,
    };
    check_reply(
        || "Failed to send XDnD status event",
        xcb_connection.send_event(false, target, EventMask::default(), message),
    )
    .log_err();
    xcb_connection.flush().log_err();
}

/// Recomputes `pointer_device_states` by querying all pointer devices.
/// When a device is present in `scroll_values_to_preserve`, its value for `ScrollAxisState.scroll_value` is used.
fn current_pointer_device_states(
    xcb_connection: &XCBConnection,
    scroll_values_to_preserve: &BTreeMap<xinput::DeviceId, PointerDeviceState>,
) -> Option<BTreeMap<xinput::DeviceId, PointerDeviceState>> {
    let devices_query_result = get_reply(
        || "Failed to query XInput devices",
        xcb_connection.xinput_xi_query_device(XINPUT_ALL_DEVICES),
    )
    .log_err()?;

    let mut pointer_device_states = BTreeMap::new();
    pointer_device_states.extend(
        devices_query_result
            .infos
            .iter()
            .filter(|info| is_pointer_device(info.type_))
            .filter_map(|info| {
                let scroll_data = info
                    .classes
                    .iter()
                    .filter_map(|class| class.data.as_scroll())
                    .copied()
                    .rev()
                    .collect::<Vec<_>>();
                let old_state = scroll_values_to_preserve.get(&info.deviceid);
                let old_horizontal = old_state.map(|state| &state.horizontal);
                let old_vertical = old_state.map(|state| &state.vertical);
                let horizontal = scroll_data
                    .iter()
                    .find(|data| data.scroll_type == xinput::ScrollType::HORIZONTAL)
                    .map(|data| scroll_data_to_axis_state(data, old_horizontal));
                let vertical = scroll_data
                    .iter()
                    .find(|data| data.scroll_type == xinput::ScrollType::VERTICAL)
                    .map(|data| scroll_data_to_axis_state(data, old_vertical));
                if horizontal.is_none() && vertical.is_none() {
                    None
                } else {
                    Some((
                        info.deviceid,
                        PointerDeviceState {
                            horizontal: horizontal.unwrap_or_else(Default::default),
                            vertical: vertical.unwrap_or_else(Default::default),
                        },
                    ))
                }
            }),
    );
    if pointer_device_states.is_empty() {
        log::error!("Found no xinput mouse pointers.");
    }
    Some(pointer_device_states)
}

/// Returns true if the device is a pointer device. Does not include pointer device groups.
fn is_pointer_device(type_: xinput::DeviceType) -> bool {
    type_ == xinput::DeviceType::SLAVE_POINTER
}

fn scroll_data_to_axis_state(
    data: &xinput::DeviceClassDataScroll,
    old_axis_state_with_valid_scroll_value: Option<&ScrollAxisState>,
) -> ScrollAxisState {
    ScrollAxisState {
        valuator_number: Some(data.number),
        multiplier: SCROLL_LINES / fp3232_to_f32(data.increment),
        scroll_value: old_axis_state_with_valid_scroll_value.and_then(|state| state.scroll_value),
    }
}

fn reset_all_pointer_device_scroll_positions(
    pointer_device_states: &mut BTreeMap<xinput::DeviceId, PointerDeviceState>,
) {
    pointer_device_states
        .iter_mut()
        .for_each(|(_, device_state)| reset_pointer_device_scroll_positions(device_state));
}

fn reset_pointer_device_scroll_positions(pointer: &mut PointerDeviceState) {
    pointer.horizontal.scroll_value = None;
    pointer.vertical.scroll_value = None;
}

/// Returns the scroll delta for a smooth scrolling motion event, or `None` if no scroll data is present.
fn get_scroll_delta_and_update_state(
    pointer: &mut PointerDeviceState,
    event: &xinput::MotionEvent,
) -> Option<Point<f32>> {
    let delta_x = get_axis_scroll_delta_and_update_state(event, &mut pointer.horizontal);
    let delta_y = get_axis_scroll_delta_and_update_state(event, &mut pointer.vertical);
    if delta_x.is_some() || delta_y.is_some() {
        Some(Point::new(delta_x.unwrap_or(0.0), delta_y.unwrap_or(0.0)))
    } else {
        None
    }
}

fn get_axis_scroll_delta_and_update_state(
    event: &xinput::MotionEvent,
    axis: &mut ScrollAxisState,
) -> Option<f32> {
    let axis_index = get_valuator_axis_index(&event.valuator_mask, axis.valuator_number?)?;
    if let Some(axis_value) = event.axisvalues.get(axis_index) {
        let new_scroll = fp3232_to_f32(*axis_value);
        let delta_scroll = axis
            .scroll_value
            .map(|old_scroll| (old_scroll - new_scroll) * axis.multiplier);
        axis.scroll_value = Some(new_scroll);
        delta_scroll
    } else {
        log::error!("Encountered invalid XInput valuator_mask, scrolling may not work properly.");
        None
    }
}

fn make_scroll_wheel_event(
    position: Point<Pixels>,
    scroll_delta: Point<f32>,
    modifiers: Modifiers,
) -> gpui::ScrollEvent {
    // When shift is held down, vertical scrolling turns into horizontal scrolling.
    let delta = if modifiers.shift {
        Point {
            x: scroll_delta.y,
            y: 0.0,
        }
    } else {
        scroll_delta
    };
    gpui::ScrollEvent {
        position,
        delta: ScrollDelta::Lines(delta),
        modifiers,
        touch_phase: TouchPhase::default(),
        source: gpui::ScrollSource::Pointer,
    }
}

fn create_invisible_cursor(
    connection: &XCBConnection,
) -> anyhow::Result<crate::linux::x11::client::xproto::Cursor> {
    let empty_pixmap = connection.generate_id()?;
    let root = connection.setup().roots[0].root;
    connection.create_pixmap(1, empty_pixmap, root, 1, 1)?;

    let cursor = connection.generate_id()?;
    connection.create_cursor(cursor, empty_pixmap, empty_pixmap, 0, 0, 0, 0, 0, 0, 0, 0)?;

    connection.free_pixmap(empty_pixmap)?;

    xcb_flush(connection);
    Ok(cursor)
}

enum DpiMode {
    Randr,
    Scale(f32),
    NotSet,
}

fn get_scale_factor(
    connection: &XCBConnection,
    resource_database: &Database,
    screen_index: usize,
) -> f32 {
    let env_dpi = std::env::var(GPUI_X11_SCALE_FACTOR_ENV)
        .ok()
        .map(|var| {
            if var.to_lowercase() == "randr" {
                DpiMode::Randr
            } else if let Ok(scale) = var.parse::<f32>() {
                if valid_scale_factor(scale) {
                    DpiMode::Scale(scale)
                } else {
                    panic!(
                        "`{}` must be a positive normal number or `randr`. Got `{}`",
                        GPUI_X11_SCALE_FACTOR_ENV, var
                    );
                }
            } else if var.is_empty() {
                DpiMode::NotSet
            } else {
                panic!(
                    "`{}` must be a positive number or `randr`. Got `{}`",
                    GPUI_X11_SCALE_FACTOR_ENV, var
                );
            }
        })
        .unwrap_or(DpiMode::NotSet);

    match env_dpi {
        DpiMode::Scale(scale) => {
            log::info!(
                "Using scale factor from {}: {}",
                GPUI_X11_SCALE_FACTOR_ENV,
                scale
            );
            return scale;
        }
        DpiMode::Randr => {
            if let Some(scale) = get_randr_scale_factor(connection, screen_index) {
                log::info!(
                    "Using RandR scale factor from {}=randr: {}",
                    GPUI_X11_SCALE_FACTOR_ENV,
                    scale
                );
                return scale;
            }
            log::warn!("Failed to calculate RandR scale factor, falling back to default");
            return 1.0;
        }
        DpiMode::NotSet => {}
    }

    // TODO: Use scale factor from XSettings here

    if let Some(dpi) = resource_database
        .get_value::<f32>("Xft.dpi", "Xft.dpi")
        .ok()
        .flatten()
    {
        let scale = dpi / 96.0; // base dpi
        log::info!("Using scale factor from Xft.dpi: {}", scale);
        return scale;
    }

    if let Some(scale) = get_randr_scale_factor(connection, screen_index) {
        log::info!("Using RandR scale factor: {}", scale);
        return scale;
    }

    log::info!("Using default scale factor: 1.0");
    1.0
}

fn get_randr_scale_factor(connection: &XCBConnection, screen_index: usize) -> Option<f32> {
    let root = connection.setup().roots.get(screen_index)?.root;

    let version_cookie = connection.randr_query_version(1, 6).ok()?;
    let version_reply = version_cookie.reply().ok()?;
    if version_reply.major_version < 1
        || (version_reply.major_version == 1 && version_reply.minor_version < 5)
    {
        return legacy_get_randr_scale_factor(connection, root); // for randr <1.5
    }

    let monitors_cookie = connection.randr_get_monitors(root, true).ok()?; // true for active only
    let monitors_reply = monitors_cookie.reply().ok()?;

    let mut fallback_scale: Option<f32> = None;
    for monitor in monitors_reply.monitors {
        if monitor.width_in_millimeters == 0 || monitor.height_in_millimeters == 0 {
            continue;
        }
        let scale_factor = get_dpi_factor(
            (monitor.width as u32, monitor.height as u32),
            (
                monitor.width_in_millimeters as u64,
                monitor.height_in_millimeters as u64,
            ),
        );
        if monitor.primary {
            return Some(scale_factor);
        } else if fallback_scale.is_none() {
            fallback_scale = Some(scale_factor);
        }
    }

    fallback_scale
}

fn legacy_get_randr_scale_factor(connection: &XCBConnection, root: u32) -> Option<f32> {
    let primary_cookie = connection.randr_get_output_primary(root).ok()?;
    let primary_reply = primary_cookie.reply().ok()?;
    let primary_output = primary_reply.output;

    let primary_output_cookie = connection
        .randr_get_output_info(primary_output, x11rb::CURRENT_TIME)
        .ok()?;
    let primary_output_info = primary_output_cookie.reply().ok()?;

    // try primary
    if primary_output_info.connection == randr::Connection::CONNECTED
        && primary_output_info.mm_width > 0
        && primary_output_info.mm_height > 0
        && primary_output_info.crtc != 0
    {
        let crtc_cookie = connection
            .randr_get_crtc_info(primary_output_info.crtc, x11rb::CURRENT_TIME)
            .ok()?;
        let crtc_info = crtc_cookie.reply().ok()?;

        if crtc_info.width > 0 && crtc_info.height > 0 {
            let scale_factor = get_dpi_factor(
                (crtc_info.width as u32, crtc_info.height as u32),
                (
                    primary_output_info.mm_width as u64,
                    primary_output_info.mm_height as u64,
                ),
            );
            return Some(scale_factor);
        }
    }

    // fallback: full scan
    let resources_cookie = connection.randr_get_screen_resources_current(root).ok()?;
    let screen_resources = resources_cookie.reply().ok()?;

    let mut crtc_cookies = Vec::with_capacity(screen_resources.crtcs.len());
    for &crtc in &screen_resources.crtcs {
        if let Ok(cookie) = connection.randr_get_crtc_info(crtc, x11rb::CURRENT_TIME) {
            crtc_cookies.push((crtc, cookie));
        }
    }

    let mut crtc_infos: HashMap<randr::Crtc, randr::GetCrtcInfoReply> = HashMap::default();
    let mut valid_outputs: HashSet<randr::Output> = HashSet::new();
    for (crtc, cookie) in crtc_cookies {
        if let Ok(reply) = cookie.reply()
            && reply.width > 0
            && reply.height > 0
            && !reply.outputs.is_empty()
        {
            crtc_infos.insert(crtc, reply.clone());
            valid_outputs.extend(&reply.outputs);
        }
    }

    if valid_outputs.is_empty() {
        return None;
    }

    let mut output_cookies = Vec::with_capacity(valid_outputs.len());
    for &output in &valid_outputs {
        if let Ok(cookie) = connection.randr_get_output_info(output, x11rb::CURRENT_TIME) {
            output_cookies.push((output, cookie));
        }
    }
    let mut output_infos: HashMap<randr::Output, randr::GetOutputInfoReply> = HashMap::default();
    for (output, cookie) in output_cookies {
        if let Ok(reply) = cookie.reply() {
            output_infos.insert(output, reply);
        }
    }

    let mut fallback_scale: Option<f32> = None;
    for crtc_info in crtc_infos.values() {
        for &output in &crtc_info.outputs {
            if let Some(output_info) = output_infos.get(&output) {
                if output_info.connection != randr::Connection::CONNECTED {
                    continue;
                }

                if output_info.mm_width == 0 || output_info.mm_height == 0 {
                    continue;
                }

                let scale_factor = get_dpi_factor(
                    (crtc_info.width as u32, crtc_info.height as u32),
                    (output_info.mm_width as u64, output_info.mm_height as u64),
                );

                if output != primary_output && fallback_scale.is_none() {
                    fallback_scale = Some(scale_factor);
                }
            }
        }
    }

    fallback_scale
}

fn get_dpi_factor((width_px, height_px): (u32, u32), (width_mm, height_mm): (u64, u64)) -> f32 {
    let ppmm = ((width_px as f64 * height_px as f64) / (width_mm as f64 * height_mm as f64)).sqrt(); // pixels per mm

    const MM_PER_INCH: f64 = 25.4;
    const BASE_DPI: f64 = 96.0;
    const QUANTIZE_STEP: f64 = 12.0; // e.g. 1.25 = 15/12, 1.5 = 18/12, 1.75 = 21/12, 2.0 = 24/12
    const MIN_SCALE: f64 = 1.0;
    const MAX_SCALE: f64 = 20.0;

    let dpi_factor =
        ((ppmm * (QUANTIZE_STEP * MM_PER_INCH / BASE_DPI)).round() / QUANTIZE_STEP).max(MIN_SCALE);

    let validated_factor = if dpi_factor <= MAX_SCALE {
        dpi_factor
    } else {
        MIN_SCALE
    };

    if valid_scale_factor(validated_factor as f32) {
        validated_factor as f32
    } else {
        log::warn!(
            "Calculated DPI factor {} is invalid, using 1.0",
            validated_factor
        );
        1.0
    }
}

#[inline]
fn valid_scale_factor(scale_factor: f32) -> bool {
    scale_factor.is_sign_positive() && scale_factor.is_normal()
}

#[inline]
fn xkb_state_for_key_event(xkb: &xkbc::State, event_state: xproto::KeyButMask) -> xkbc::State {
    let keymap = xkb.get_keymap();
    let mut key_event_state = xkbc::State::new(&keymap);

    let latched_modifiers = xkb.serialize_mods(xkbc::STATE_MODS_LATCHED);
    let locked_modifiers = xkb.serialize_mods(xkbc::STATE_MODS_LOCKED);
    let active_modifier_mask: xkbc::ModMask = u16::from(
        event_state
            & (xproto::KeyButMask::SHIFT
                | xproto::KeyButMask::LOCK
                | xproto::KeyButMask::CONTROL
                | xproto::KeyButMask::MOD1
                | xproto::KeyButMask::MOD2
                | xproto::KeyButMask::MOD3
                | xproto::KeyButMask::MOD4
                | xproto::KeyButMask::MOD5),
    )
    .into();
    let depressed_modifiers = active_modifier_mask & !(latched_modifiers | locked_modifiers);

    key_event_state.update_mask(
        depressed_modifiers,
        latched_modifiers,
        locked_modifiers,
        xkb.serialize_layout(xkbc::STATE_LAYOUT_DEPRESSED),
        xkb.serialize_layout(xkbc::STATE_LAYOUT_LATCHED),
        xkb.serialize_layout(xkbc::STATE_LAYOUT_LOCKED),
    );

    key_event_state
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_keymap(layouts: &str) -> xkbc::Keymap {
        test_keymap_with_variant(layouts, "")
    }

    fn test_keymap_with_variant(layouts: &str, variant: &str) -> xkbc::Keymap {
        // These fixtures compile layout names from local files, unlike server keymaps.
        let context = xkbc::Context::new(xkbc::CONTEXT_NO_FLAGS);
        assert!(!context.get_raw_ptr().is_null());
        xkbc::Keymap::new_from_names(
            &context,
            "",
            "pc105",
            layouts,
            variant,
            None,
            xkbc::COMPILE_NO_FLAGS,
        )
        .expect("test keymap should compile")
    }

    // Returns a state where the second layout is active via a temporary
    // mechanism (holding a key down or one-shot), not a permanent toggle.
    fn state_with_non_locked_layout(keymap: &xkbc::Keymap) -> xkbc::State {
        let mut depressed_layout_state = xkbc::State::new(keymap);
        depressed_layout_state.update_mask(0, 0, 0, 1, 0, 0);
        if depressed_layout_state.serialize_layout(STATE_LAYOUT_EFFECTIVE) == 1 {
            return depressed_layout_state;
        }

        let mut latched_layout_state = xkbc::State::new(keymap);
        latched_layout_state.update_mask(0, 0, 0, 0, 1, 0);
        if latched_layout_state.serialize_layout(STATE_LAYOUT_EFFECTIVE) == 1 {
            return latched_layout_state;
        }

        panic!("test keymap should support a non-locked secondary layout");
    }

    #[test]
    fn key_event_state_uses_event_modifiers_without_mutating_server_state() {
        let keymap = test_keymap("us");
        let server_state = xkbc::State::new(&keymap);
        // The "9" key on a US keyboard.
        let keycode = keymap
            .key_by_name("AE09")
            .expect("test key should exist in the keymap");

        // Simulate pressing Shift+9 (which should produce "(").
        let key_event_state = xkb_state_for_key_event(&server_state, xproto::KeyButMask::SHIFT);
        let keystroke = keystroke_from_xkb(
            &key_event_state,
            modifiers_from_state(xproto::KeyButMask::SHIFT),
            keycode,
        );

        // Assert Shift+9 produces "(" on US layout.
        assert_eq!(keystroke.key, "(");
        assert_eq!(keystroke.key_char.as_deref(), Some("("));
        // Assert the long-lived server state was not mutated by the key event.
        assert_eq!(server_state.key_get_utf8(keycode), "9");
    }

    #[test]
    fn key_event_state_ignores_pointer_button_bits() {
        let keymap = test_keymap("us");
        let server_state = xkbc::State::new(&keymap);
        // The "9" key on a US keyboard.
        let keycode = keymap
            .key_by_name("AE09")
            .expect("test key should exist in the keymap");

        // Simulate Shift held down.
        let shifted_state = xkb_state_for_key_event(&server_state, xproto::KeyButMask::SHIFT);
        // Simulate Shift held down while also clicking the left mouse button.
        let shifted_with_button_state = xkb_state_for_key_event(
            &server_state,
            xproto::KeyButMask::SHIFT | xproto::KeyButMask::BUTTON1,
        );

        // Assert the mouse button has no effect on modifier state.
        assert_eq!(
            shifted_with_button_state.serialize_mods(xkbc::STATE_MODS_EFFECTIVE),
            shifted_state.serialize_mods(xkbc::STATE_MODS_EFFECTIVE)
        );
        // Assert both cases produce the same character.
        assert_eq!(
            shifted_with_button_state.key_get_utf8(keycode),
            shifted_state.key_get_utf8(keycode)
        );
    }

    #[test]
    fn key_event_state_preserves_non_locked_layout_components() {
        // US + Russian dual-layout keyboard.
        let keymap = test_keymap("us,ru");
        // Simulate the Russian layout being active via a temporary layout
        // switch (holding a key), not a permanent toggle.
        let server_state = state_with_non_locked_layout(&keymap);
        // The "Q" key position, which produces a Cyrillic character in Russian layout.
        let keycode = keymap
            .key_by_name("AD01")
            .expect("test key should exist in the keymap");

        let expected_text = server_state.key_get_utf8(keycode);
        let key_event_state = xkb_state_for_key_event(&server_state, xproto::KeyButMask::default());

        // Assert the temporary layout switch is preserved.
        assert_eq!(
            key_event_state.serialize_layout(STATE_LAYOUT_EFFECTIVE),
            server_state.serialize_layout(STATE_LAYOUT_EFFECTIVE)
        );
        // Assert the key produces the same character as expected from the
        // Russian layout.
        assert_eq!(key_event_state.key_get_utf8(keycode), expected_text);
    }

    // https://github.com/zed-industries/zed/issues/14282
    #[test]
    fn capslock_toggle_produces_uppercase() {
        let keymap = test_keymap("us");
        let mut server_state = xkbc::State::new(&keymap);
        // The "A" key position on a US keyboard.
        let keycode = keymap
            .key_by_name("AC01")
            .expect("'a' key should exist in the keymap");

        // Simulate the user having toggled CapsLock on (it's now permanently
        // active until pressed again).
        let lock_mod = u16::from(xproto::KeyButMask::LOCK) as xkbc::ModMask;
        server_state.update_mask(0, 0, lock_mod, 0, 0, 0);

        // Simulate pressing the "a" key while CapsLock is on.
        let key_event_state = xkb_state_for_key_event(&server_state, xproto::KeyButMask::LOCK);

        // Assert CapsLock is treated as a toggle (locked), not as a held key
        // (depressed). This distinction matters because XKB only applies
        // capitalization when CapsLock is in the "locked" state.
        assert_eq!(
            key_event_state.serialize_mods(xkbc::STATE_MODS_LOCKED) & lock_mod,
            lock_mod,
        );
        // Assert typing "a" with CapsLock on produces "A".
        assert_eq!(key_event_state.key_get_utf8(keycode), "A");
    }

    // https://github.com/zed-industries/zed/issues/14282
    #[test]
    fn neo2_level3_via_capslock_produces_ellipsis() {
        // Neo 2 is a German keyboard layout that repurposes CapsLock as a
        // "level 3" modifier key for accessing additional characters.
        let keymap = test_keymap_with_variant("de", "neo");
        let server_state = xkbc::State::new(&keymap);
        // The key in the "Q" position, which produces "x" on Neo 2 base layer.
        let keycode = keymap
            .key_by_name("AD01")
            .expect("test key should exist in the keymap");

        // Simulate holding CapsLock, which in Neo 2 activates the "level 3"
        // layer (mapped to the Mod5 modifier internally).
        let key_event_state = xkb_state_for_key_event(&server_state, xproto::KeyButMask::MOD5);

        // Assert holding CapsLock + pressing the "x" key produces "..."
        // (ellipsis), which is the level 3 character on that key in Neo 2.
        assert_eq!(key_event_state.key_get_utf8(keycode), "\u{2026}");
    }

    // https://github.com/zed-industries/zed/issues/14282
    #[test]
    fn neo2_latched_mod5_preserved() {
        // Neo 2 also supports "latching" the level 3 modifier (via Caps+Tab),
        // which activates it for only the next keypress and then deactivates.
        let keymap = test_keymap_with_variant("de", "neo");
        let mut server_state = xkbc::State::new(&keymap);
        let keycode = keymap
            .key_by_name("AD01")
            .expect("test key should exist in the keymap");

        // Simulate the level 3 modifier being latched (one-shot active).
        let mod5 = u16::from(xproto::KeyButMask::MOD5) as xkbc::ModMask;
        server_state.update_mask(0, mod5, 0, 0, 0, 0);

        let key_event_state = xkb_state_for_key_event(&server_state, xproto::KeyButMask::MOD5);

        // Assert the modifier stays classified as "latched" (one-shot) rather
        // than being reclassified as "depressed" (held down). This matters
        // because latched modifiers auto-deactivate after one keypress.
        assert_eq!(
            key_event_state.serialize_mods(xkbc::STATE_MODS_LATCHED) & mod5,
            mod5,
        );
        // Assert the latched level 3 still produces the ellipsis character.
        assert_eq!(key_event_state.key_get_utf8(keycode), "\u{2026}");
    }

    // https://github.com/zed-industries/zed/pull/31193
    #[test]
    fn german_layout_correct_key_resolution() {
        // Standard German keyboard layout.
        let keymap = test_keymap("de");
        let server_state = xkbc::State::new(&keymap);
        // The "7" key on the number row.
        let keycode = keymap
            .key_by_name("AE07")
            .expect("'7' key should exist in the keymap");

        let key_event_state = xkb_state_for_key_event(&server_state, xproto::KeyButMask::default());

        // Assert pressing the "7" key on a German layout produces "7".
        assert_eq!(key_event_state.key_get_utf8(keycode), "7");
    }

    // https://github.com/zed-industries/zed/issues/26468
    // https://github.com/zed-industries/zed/issues/16667
    #[test]
    fn space_works_with_cyrillic_layout_active() {
        // US + Russian dual-layout keyboard.
        let keymap = test_keymap("us,ru");
        let mut server_state = xkbc::State::new(&keymap);
        let space = keymap
            .key_by_name("SPCE")
            .expect("space key should exist in the keymap");

        // Simulate the user having switched to the Russian layout
        // (e.g. via a keyboard shortcut like Super+Space).
        server_state.update_mask(0, 0, 0, 0, 0, 1);

        let key_event_state = xkb_state_for_key_event(&server_state, xproto::KeyButMask::default());

        // Assert the Russian layout is still active after constructing the
        // key event state (not accidentally reset to US).
        assert_eq!(key_event_state.serialize_layout(STATE_LAYOUT_EFFECTIVE), 1);
        // Assert pressing space while on the Russian layout still types a space.
        assert_eq!(key_event_state.key_get_utf8(space), " ");
    }

    // https://github.com/zed-industries/zed/issues/40678
    #[test]
    fn macro_shift_bracket_produces_brace() {
        let keymap = test_keymap("us");
        let server_state = xkbc::State::new(&keymap);
        // The "]" key on a US keyboard.
        let bracket = keymap
            .key_by_name("AD12")
            .expect("']' key should exist in the keymap");

        // Simulate a keyboard macro (e.g. from a ZMK/QMK firmware keyboard)
        // that sends Shift + "]" very rapidly. The modifier state notification
        // for Shift hasn't reached us yet, so the server state has no
        // modifiers. But the key event itself carries the correct Shift state.
        assert_eq!(server_state.serialize_mods(xkbc::STATE_MODS_EFFECTIVE), 0);
        let key_event_state = xkb_state_for_key_event(&server_state, xproto::KeyButMask::SHIFT);

        // Assert Shift+"]" produces "}" even when the Shift notification
        // arrived late.
        assert_eq!(key_event_state.key_get_utf8(bracket), "}");
    }

    // https://github.com/zed-industries/zed/issues/49329
    #[test]
    fn sequential_key_events_do_not_corrupt_state() {
        let keymap = test_keymap("us");
        let server_state = xkbc::State::new(&keymap);

        // Simulate typing "a s d" with spaces in between, all without any
        // modifier keys held.
        let keys: &[(&str, &str)] = &[
            ("AC01", "a"),
            ("SPCE", " "),
            ("AC02", "s"),
            ("SPCE", " "),
            ("AC03", "d"),
        ];

        for &(key_name, expected_utf8) in keys {
            let keycode = keymap
                .key_by_name(key_name)
                .expect("test key should exist in the keymap");

            let key_event_state =
                xkb_state_for_key_event(&server_state, xproto::KeyButMask::default());

            // Assert each key in the sequence produces the expected character
            // (no dropped or garbled input from state corruption).
            assert_eq!(
                key_event_state.key_get_utf8(keycode),
                expected_utf8,
                "key {key_name} should produce {expected_utf8:?}",
            );
        }

        // Assert the server state is completely untouched after processing
        // all key events.
        assert_eq!(server_state.serialize_mods(xkbc::STATE_MODS_EFFECTIVE), 0);
        assert_eq!(server_state.serialize_layout(STATE_LAYOUT_EFFECTIVE), 0);
    }

    // https://github.com/zed-industries/zed/issues/26468
    #[test]
    fn space_works_with_czech_layout_active() {
        // US + Czech dual-layout keyboard.
        let keymap = test_keymap("us,cz");
        let mut server_state = xkbc::State::new(&keymap);
        let space = keymap
            .key_by_name("SPCE")
            .expect("space key should exist in the keymap");

        // Simulate the user having switched to the Czech layout.
        server_state.update_mask(0, 0, 0, 0, 0, 1);

        let key_event_state = xkb_state_for_key_event(&server_state, xproto::KeyButMask::default());

        // Assert pressing space while on the Czech layout still types a space.
        assert_eq!(key_event_state.key_get_utf8(space), " ");
    }

    // ShareX patch: #254
    #[test]
    fn incr_parts_join_until_the_empty_one() {
        let mut incr = XdndIncr::default();
        assert_eq!(incr.push(b"file:///a\r\n"), XdndIncrStep::More);
        assert_eq!(incr.push(b"file:///b\r\n"), XdndIncrStep::More);
        assert_eq!(incr.push(b""), XdndIncrStep::Done(b"file:///a\r\nfile:///b\r\n".to_vec()));
        // An empty first part is empty data.
        assert_eq!(XdndIncr::default().push(b""), XdndIncrStep::Done(Vec::new()));
        // Past the limit it is given up, and keeps nothing.
        let mut big = XdndIncr { data: vec![0; XDND_MAX_DATA - 1] };
        assert_eq!(big.push(b"ab"), XdndIncrStep::TooLarge);
        assert!(big.data.is_empty());
    }

    // ShareX patch: #436
    fn answer(requestor: u32, target: u32, time: u32, property: u32) -> xproto::SelectionNotifyEvent {
        xproto::SelectionNotifyEvent { response_type: 0, sequence: 0, time, requestor, selection: 0, target, property }
    }

    // ShareX patch: #436
    #[test]
    fn a_drag_property_waits_for_its_own_answer() {
        XDND_PROPERTIES.with_borrow_mut(|p| *p = vec![XdndProperty { atom: 900, waiting: None }, XdndProperty { atom: 901, waiting: None }]);
        xdnd_reserve_property(900, (7, 50, 1000));
        // A free one is given while 900 waits.
        XDND_PROPERTIES.with_borrow(|p| assert_eq!(p.iter().find(|p| p.waiting.is_none()).map(|p| p.atom), Some(901)));
        // An answer for another request in 900 is ours to ignore, and 900 still waits.
        assert!(xdnd_handler_answer(&answer(7, 50, 999, 900)));
        XDND_PROPERTIES.with_borrow(|p| assert!(p[0].waiting.is_some()));
        // A refusal for another request isn't ours: GPUI's own requests get those.
        assert!(!xdnd_handler_answer(&answer(7, 50, 999, x11rb::NONE)));
        // The refusal for its request frees it.
        assert!(xdnd_handler_answer(&answer(7, 50, 1000, x11rb::NONE)));
        XDND_PROPERTIES.with_borrow(|p| assert!(p[0].waiting.is_none()));
        // So does its answer, and a property an INCR transfer was left in is never freed.
        xdnd_reserve_property(901, (7, 51, 1001));
        assert!(xdnd_handler_answer(&answer(7, 51, 1001, 901)));
        xdnd_keep_property(901, 7);
        assert!(xdnd_handler_answer(&answer(7, 51, 1001, 901)));
        XDND_PROPERTIES.with_borrow(|p| assert_eq!(p[1].waiting, Some((7, x11rb::NONE, 0))));
        // Until its window is gone.
        xdnd_forget_window(7);
        XDND_PROPERTIES.with_borrow(|p| assert!(p[1].waiting.is_none()));
        // Answers in other properties aren't ours.
        assert!(!xdnd_handler_answer(&answer(7, 51, 1001, 555)));
    }
}
