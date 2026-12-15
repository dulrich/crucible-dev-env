//! Compositor state and the calloop event-loop wiring.
//!
//! Home of [`CrucibleState`]: the backend-agnostic compositor state generic over a [`Backend`].
//! It owns the Smithay [`DisplayHandle`], the calloop [`LoopHandle`], the desktop [`Space`], the
//! [`PopupManager`], the [`Seat`], and the Wayland globals.
//!
//! ## Wayland globals
//! Alongside `wl_compositor` / `wl_shm` / `wl_output`, the core globals a real client needs to map
//! and render a window:
//! - **xdg-shell** ([`XdgShellState`]) — toplevels and popups (handlers in [`crate::shell`]).
//! - **wlr-layer-shell** ([`WlrLayerShellState`]) — layer surfaces for future status bars.
//! - **wl_seat** ([`SeatState`] / [`Seat`]) — created with keyboard + pointer **capabilities** so
//!   clients see a seat with the right caps and a cursor renders. Input events are routed into the
//!   seat by [`crate::input`]; this module only advertises the seat and its capabilities.
//! - **wl_data_device** ([`DataDeviceState`]) + **primary selection** ([`PrimarySelectionState`]) —
//!   clipboard plumbing with minimal handlers, plus Wayland-client pointer drag-and-drop grabs
//!   (touch and XWayland-initiated DnD are not driven).
//! - **data control** (ext + wlr) — clipboard tools read and set the selection without a surface.
//! - **cursor shape** (`wp_cursor_shape_manager_v1`, [`CursorShapeManagerState`]) — clients ask for
//!   a named pointer shape instead of loading a theme; it reaches `cursor_image` as
//!   `CursorImageStatus::Named` and is drawn by [`crate::cursor`].
//! - **fifo + presentation** (`wp_fifo_manager_v1` managed, `wp_presentation` on the monotonic
//!   clock) — barriers and feedback resolve per presented frame in [`crate::frame_pacing`].
//!
//! The structure mirrors anvil's `AnvilState`/`Backend` split (a state struct generic over a
//! backend trait, with backend specifics isolated in `winit.rs`/`udev/mod.rs`) so anvil-derived code
//! ports cleanly as the compositor grows.

mod backend;
mod handlers;
mod pending_focus;
mod surface_output;

pub use backend::{Backend, ClientState};
pub use pending_focus::{PendingFocus, defer_focus};
pub(crate) use surface_output::root_surface;
pub use surface_output::{
    send_dmabuf_feedback, send_dnd_icon_frames, update_primary_scanout_output,
};

use std::sync::{Arc, atomic::AtomicBool};

use crucible_config::Config;
use crucible_keys::Bindings;

use smithay::{
    desktop::{PopupManager, Space},
    input::{
        Seat, SeatState,
        keyboard::{LedState, XkbConfig},
        pointer::PointerHandle,
    },
    output::Output,
    reexports::{
        calloop::{Interest, LoopHandle, Mode, PostAction, generic::Generic},
        wayland_server::{
            Display, DisplayHandle,
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::wl_surface::WlSurface,
        },
    },
    utils::{Clock, Logical, Monotonic, Point},
    wayland::{
        compositor::{CompositorClientState, CompositorState},
        fractional_scale::FractionalScaleManagerState,
        output::OutputManagerState,
        selection::{data_device::DataDeviceState, primary_selection::PrimarySelectionState},
        shell::{wlr_layer::WlrLayerShellState, xdg::XdgShellState},
        shm::ShmState,
        socket::ListeningSocketSource,
        viewporter::ViewporterState,
        xwayland_shell::XWaylandShellState,
    },
    xwayland::X11Wm,
};
use tracing::{info, warn};

use crucible_layout::Projection;

use crate::{
    element::WindowElement,
    input::{HoverTarget, SuppressedKeys},
    layout::LayoutState,
};

/// Central, backend-agnostic compositor state driven by the calloop event loop.
///
/// Generic over the active [`Backend`]. Holds the Wayland [`DisplayHandle`], the calloop
/// [`LoopHandle`], the desktop [`Space`], the [`PopupManager`], the [`Seat`], and the Wayland
/// globals. The active backend's data is stored in [`backend_data`](CrucibleState::backend_data).
#[derive(Debug)]
pub struct CrucibleState<B: Backend + 'static> {
    /// Backend-specific data (renderer, damage tracker, …).
    pub backend_data: B,
    /// Name of the Wayland socket this compositor is listening on, if any.
    pub socket_name: Option<String>,
    /// Handle to the Wayland display, used to create globals and dispatch clients.
    pub display_handle: DisplayHandle,
    /// Set to `false` to request the main loop to exit.
    pub running: Arc<AtomicBool>,
    /// Handle to the calloop event loop driving this state.
    pub handle: LoopHandle<'static, CrucibleState<B>>,
    /// Monotonic clock used for frame timing and presentation.
    pub clock: Clock<Monotonic>,

    /// Desktop space holding mapped windows and outputs.
    pub space: Space<WindowElement>,
    /// Tracks xdg/layer popups and their grab/dismiss lifecycle.
    pub popups: PopupManager,

    /// The pure layout model + the compositor payload bindings (decision #1/#5).
    ///
    /// The single source of truth for placement, visibility, stacking, and focus; the `Space` above
    /// is the *mechanism* driven from this model by [`CrucibleState::apply_layout`].
    pub layout: LayoutState,
    /// The [`Projection`] last applied to the `Space` (global Space coords).
    ///
    /// Diffed against each freshly derived projection so only windows whose rect/visibility actually
    /// changed are reconfigured, and focus is re-pointed only when its identity moved (idempotent
    /// apply — no configure storms). See [`crucible_layout::Projection::diff`].
    pub projection: Projection,
    /// `wl_compositor` / `wl_subcompositor` global state.
    pub compositor_state: CompositorState,
    /// `wl_shm` global state.
    pub shm_state: ShmState,
    /// `wl_output` + `xdg-output` manager state.
    pub output_manager_state: OutputManagerState,
    /// `xdg_wm_base` (xdg-shell) global state.
    pub xdg_shell_state: XdgShellState,
    /// `zwlr_layer_shell_v1` (wlr-layer-shell) global state.
    pub layer_shell_state: WlrLayerShellState,
    /// `wl_data_device_manager` global state (clipboard + drag-and-drop).
    pub data_device_state: DataDeviceState,
    /// `zwp_primary_selection_device_manager_v1` global state.
    pub primary_selection_state: PrimarySelectionState,
    /// `ext_data_control_manager_v1` global state: lets clipboard tools (`wl-copy`/`wl-paste`,
    /// clipboard managers) read and set the selection without mapping a surface for focus.
    pub ext_data_control_state: smithay::wayland::selection::ext_data_control::DataControlState,
    /// `zwlr_data_control_manager_v1` global state: the wlr predecessor of the ext protocol, still
    /// the one older `wl-clipboard` builds bind.
    pub wlr_data_control_state: smithay::wayland::selection::wlr_data_control::DataControlState,
    /// The `wp_cursor_shape_manager_v1` global (held so it stays registered).
    pub cursor_shape_state: smithay::wayland::cursor_shape::CursorShapeManagerState,
    /// `xwayland_shell_v1` global state (lets XWayland associate `wl_surface`s with X11 windows).
    pub xwayland_shell_state: XWaylandShellState,
    /// `zxdg_decoration_manager_v1` global state: CDE answers server-side for every toplevel (and
    /// draws no frame), so toolkits such as winit never draw their own title bar.
    pub xdg_decoration_state: smithay::wayland::shell::xdg::decoration::XdgDecorationState,
    /// `wp_fractional_scale_manager_v1` global state: tells each surface its output's fractional
    /// scale (see [`Self::update_fractional_scales`]).
    pub fractional_scale_state: FractionalScaleManagerState,
    /// `wp_viewporter` global state: lets fractional-scale clients map a native-resolution buffer
    /// onto their logical size.
    pub viewporter_state: ViewporterState,
    /// `wp_fifo_manager_v1` global state (managed mode: Smithay places the blockers).
    pub fifo_manager_state: smithay::wayland::fifo::FifoManagerState,
    /// `wp_presentation` global state, on the monotonic [`Self::clock`].
    pub presentation_state: smithay::wayland::presentation::PresentationState,
    /// The frame-pacing update registry and its deadline timer; see [`crate::frame_pacing`].
    pub frame_pacing: crate::frame_pacing::FramePacing,
    /// `zwp_relative_pointer_manager_v1` + `zwp_pointer_constraints_v1` globals and CDE's
    /// constraint activation state; see [`crate::pointer_lock`].
    pub pointer_lock: crate::pointer_lock::PointerLockState,
    /// `wl_seat` state managing seats and their capabilities.
    pub seat_state: SeatState<CrucibleState<B>>,

    /// The single seat advertised to clients (keyboard + pointer capabilities).
    pub seat: Seat<CrucibleState<B>>,
    /// Pointer handle for the seat. Held so the cursor position is available to the render path.
    pub pointer: PointerHandle<CrucibleState<B>>,
    /// The compositor cursor: the image requested by the focused client (or the default) plus the
    /// cached default-cursor buffers, drawn by the render path.
    pub cursor: crate::cursor::Cursor,
    /// Human-readable seat name advertised to clients.
    pub seat_name: String,
    /// Physical keycodes whose *press* was intercepted as a Super-leader chord.
    ///
    /// Each entry's matching *release* is swallowed so the focused client never sees a dangling
    /// key-up for a key the compositor consumed — tracked by keycode, not the resolved keysym, so
    /// a modifier change between press and release cannot desync the match. See [`crate::input`].
    pub suppressed_keys: SuppressedKeys,

    /// Per-device key remapping (`input-device`): the compiled tables, press ledger and seat-code
    /// holder counts. Applied before the seat in the logged-in session only (never the greeter).
    pub key_remap: crucible_keys::Remapper,

    /// The running XWayland X11 window manager, once XWayland has reached `Ready`.
    ///
    /// `None` until [`Self::start_xwayland`] has spawned the server and `X11Wm::start_wm` attached
    /// the WM; used to drive X11 focus/raise and the clipboard bridge. See [`crate::xwayland`].
    pub xwm: Option<X11Wm>,
    /// The X11 `DISPLAY` number XWayland is serving (e.g. `1` for `:1`), once known.
    pub xdisplay: Option<u32>,
    /// The once-only session start and `autostart` sequence (see [`crate::autostart`]).
    pub startup: crate::autostart::Startup,
    /// The active configuration (defaults until a config file is applied); see
    /// [`Self::apply_config`].
    pub config: Config,
    /// The `theme` fragment directory, resolved once per [`Self::apply_config`] (`None` before the first apply).
    pub theme_dir: Option<std::path::PathBuf>,
    /// The active chord table, rebuilt from `config.binds` by [`Self::apply_config`].
    pub bindings: Bindings,
    /// The last hover target seen by focus-follows-mouse; focus moves only when this changes
    /// (pointer *enter*), so keyboard-driven focus is not undone by a pointer twitch.
    pub hover_target: Option<HoverTarget>,
    /// A focus-follows-mouse enter that a mapped overlay held back (overlays are modal). The next
    /// overlay open applies it first, so the overlay follows the pointer to its output.
    pub hover_deferred: bool,
    /// The workspace last seen shown on the output under the pointer; a change refocuses the pane
    /// under the pointer ([`Self::hover_after_workspace_switch`]).
    pub hover_workspace: Option<crucible_layout::WorkspaceId>,
    /// Set while an IPC focus request (`focus-pid`, `focus-live`) applies its layout: the
    /// switch-induced hover is absorbed (recorded without a refocus) so it cannot steal focus from
    /// the requested target ([`Self::with_hover_absorbed`]).
    pub(crate) hover_absorb: bool,
    /// Workspace persistence, IPC and picker state; see [`crate::persist`].
    pub persist: crate::persist::PersistState,
    /// Workspace header strip toggle and consumed-button record.
    pub header: crate::header::HeaderState,
    /// Font + glyph cache for the header labels; disabled until the config selects a font.
    pub header_text: crate::text::HeaderFonts,
    /// Screen-lock state (`ext-session-lock-v1`); see [`crate::lock`].
    pub session_lock: crate::lock::SessionLock,
    /// `ext-idle-notify-v1` global state; see [`crate::idle`].
    pub idle_notifier_state: smithay::wayland::idle_notify::IdleNotifierState<CrucibleState<B>>,
    /// `zwp-idle-inhibit-manager-v1` global state.
    pub idle_inhibit_state: smithay::wayland::idle_inhibit::IdleInhibitManagerState,
    /// Idle timers' state machine and the inhibiting surfaces.
    pub idle: crate::idle::IdleRuntime,
    /// Night-light override and per-CRTC apply cache; see [`crate::night_light`].
    pub night_light: crate::night_light::NightLight,
    /// Per-connector `cycle-input` position and in-flight flag; see [`crate::ddc`].
    pub input_cycles: crate::ddc::InputCycles,
    /// The icon of the active pointer drag-and-drop grab, if any; composed at the pointer by
    /// [`crate::render::frame_elements`] and cleared when the drag ends.
    pub dnd_icon: Option<DndIcon>,
    /// A Wayland toplevel whose keyboard focus is deferred until its first buffer commits (X2);
    /// see [`CrucibleState::set_keyboard_focus`].
    pub pending_keyboard_focus: PendingFocus<WindowElement>,
    /// The active snip session (frozen frames + selection), `None` outside snip mode; see
    /// [`crate::snip`].
    pub snip: Option<crate::snip::SnipSession>,
    /// The `zwlr_output_manager_v1` server state and the live output overrides; see
    /// [`crate::output_management`].
    pub output_management: crate::output_management::OutputManagement,
    /// Outputs held on their previous frame while a re-shown window repaints (plan 38).
    pub reveal_holds: crate::reveal_hold::RevealHolds<Output, WlSurface>,
    /// The login ready rule and readiness fd (plan 45).
    pub login_ready: crate::login_ready::LoginReady,
    /// The quit sequence (plan 46/49).
    pub quit: crate::login_ready::QuitPhase,
    /// IPC captures of a held output, answered once the hold releases.
    pub pending_captures: Vec<crate::capture::PendingCapture>,
    /// Greeter mode (`crucible greeter`): the login panel and greetd worker; `None` normally.
    pub greeter: Option<Box<crate::greeter::Greeter>>,
    /// The presentation gate holding a hand-off step or the lock confirmation until a frame is
    /// on screen (plan 49).
    pub present_gate: crate::present_gate::StateGate<B>,
    /// The hand-off notice showing, if any ([`Self::show_handoff_notice`]).
    pub handoff_notice: Option<crate::greeter::panel::HandoffNotice>,
}

/// The icon surface a client attached to a pointer drag, with its accumulated hotspot offset.
#[derive(Debug, Clone)]
pub struct DndIcon {
    /// The icon's `wl_surface`.
    pub surface: WlSurface,
    /// Offset of the icon from the pointer, accumulated from the surface's `attach` offsets.
    pub offset: Point<i32, Logical>,
}

/// Binds a fresh Wayland listening socket (`wayland-N` under `XDG_RUNTIME_DIR`). Called by both
/// entry points before any backend initialises, so a failure is a clean startup error.
///
/// # Errors
/// The socket cannot be created (no or unwritable `XDG_RUNTIME_DIR`, no free `wayland-N`).
pub fn bind_wayland_socket()
-> Result<ListeningSocketSource, smithay::reexports::wayland_server::BindError> {
    ListeningSocketSource::new_auto()
}

impl<B: Backend + 'static> CrucibleState<B> {
    /// Builds the compositor state on top of an existing [`Display`] and calloop [`LoopHandle`].
    ///
    /// Registers the already-bound Wayland `socket` (see [`bind_wayland_socket`]; `None` for no
    /// listening socket), registers the display as a
    /// calloop source, initializes every Wayland global, and creates the seat with keyboard +
    /// pointer capabilities. Input-event routing into the seat lives in [`crate::input`].
    pub fn init(
        display: Display<CrucibleState<B>>,
        handle: LoopHandle<'static, CrucibleState<B>>,
        backend_data: B,
        socket: Option<ListeningSocketSource>,
        keyboard_config: &crucible_config::KeyboardConfig,
        greeter: bool,
    ) -> CrucibleState<B> {
        let dh = display.handle();
        let clock = Clock::new();

        // Register the Wayland listening socket so clients can connect.
        let socket_name = if let Some(source) = socket {
            let socket_name = source.socket_name().to_string_lossy().into_owned();
            handle
                .insert_source(source, |client_stream, _, data| {
                    if let Err(err) = data
                        .display_handle
                        .insert_client(client_stream, Arc::new(ClientState::default()))
                    {
                        warn!("Error adding wayland client: {}", err);
                    };
                })
                .expect("Failed to init wayland socket source");
            info!(name = socket_name, "Listening on wayland socket");
            Some(socket_name)
        } else {
            None
        };

        // Drive client request dispatch from the event loop.
        handle
            .insert_source(
                Generic::new(display, Interest::READ, Mode::Level),
                |_, display, data| {
                    // Safety: we never move out of or drop the display behind this pointer.
                    #[allow(unsafe_code)]
                    unsafe {
                        display.get_mut().dispatch_clients(data).unwrap();
                    }
                    Ok(PostAction::Continue)
                },
            )
            .expect("Failed to init wayland server source");

        // Initialize the Wayland globals.
        let compositor_state = CompositorState::new::<Self>(&dh);
        let shm_state = ShmState::new::<Self>(&dh, vec![]);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        let layer_shell_state = WlrLayerShellState::new::<Self>(&dh);
        let data_device_state = DataDeviceState::new::<Self>(&dh);
        let primary_selection_state = PrimarySelectionState::new::<Self>(&dh);
        // Data control serves every client (as session-lock does): CDE has no sandboxed clients.
        let ext_data_control_state =
            smithay::wayland::selection::ext_data_control::DataControlState::new::<Self, _>(
                &dh,
                Some(&primary_selection_state),
                |_| true,
            );
        let wlr_data_control_state =
            smithay::wayland::selection::wlr_data_control::DataControlState::new::<Self, _>(
                &dh,
                Some(&primary_selection_state),
                |_| true,
            );
        let cursor_shape_state =
            smithay::wayland::cursor_shape::CursorShapeManagerState::new::<Self>(&dh);
        let xwayland_shell_state = XWaylandShellState::new::<Self>(&dh);
        let xdg_decoration_state =
            smithay::wayland::shell::xdg::decoration::XdgDecorationState::new::<Self>(&dh);
        let fractional_scale_state = FractionalScaleManagerState::new::<Self>(&dh);
        let viewporter_state = ViewporterState::new::<Self>(&dh);
        let fifo_manager_state = smithay::wayland::fifo::FifoManagerState::new::<Self>(&dh);
        let presentation_state =
            smithay::wayland::presentation::PresentationState::new::<Self>(&dh, clock.id() as u32);
        let pointer_lock = crate::pointer_lock::PointerLockState::new::<B>(&dh);
        let session_lock = crate::lock::SessionLock::new(
            smithay::wayland::session_lock::SessionLockManagerState::new::<Self, _>(&dh, |_| true),
        );
        let idle_notifier_state =
            smithay::wayland::idle_notify::IdleNotifierState::new(&dh, handle.clone());
        let idle_inhibit_state =
            smithay::wayland::idle_inhibit::IdleInhibitManagerState::new::<CrucibleState<B>>(&dh);
        crate::identity_protocol::create_global::<B>(&dh);
        crate::output_management::create_global::<B>(&dh);
        let mut seat_state = SeatState::new();

        // Create the seat with keyboard + pointer capabilities. NB: this only *advertises* the
        // capabilities; routing events into the keyboard/pointer is [`crate::input`]'s job.
        let seat_name = backend_data.seat_name();
        // The startup seed is named off the saved workspaces once, before the model exists, so it
        // never shadows a saved name (no later rename).
        // Greeter mode reads nothing under the home: no store dir, no saved names.
        let store_dir = if greeter {
            std::path::PathBuf::new()
        } else {
            crucible_persist::store::store_dir()
        };
        let saved: std::collections::HashSet<String> = if greeter {
            std::collections::HashSet::new()
        } else {
            crucible_persist::store::list_saved(&store_dir)
                .into_iter()
                .map(|(n, _)| n)
                .collect()
        };
        let seed = crate::persist::startup_seed_name(&saved);
        let mut seat = seat_state.new_wl_seat(&dh, seat_name.clone());
        let pointer = seat.add_pointer();
        // The configured layouts; a layout string xkb cannot compile must never fail startup, so
        // fall back to the default (`us`) keymap.
        let layout = keyboard_config.xkb_layout();
        let keyboard = seat
            .add_keyboard(
                XkbConfig {
                    layout: &layout,
                    ..XkbConfig::default()
                },
                200,
                25,
            )
            .or_else(|err| {
                warn!(%err, layout, "keyboard layouts did not compile; using the default keymap");
                seat.add_keyboard(XkbConfig::default(), 200, 25)
            })
            .expect("Failed to initialize the keyboard");
        // Num Lock starts on (user, 2026-10-29). No client is focused yet, so there is nothing to
        // advertise; keyboards added later pick up the LED from `led_state()` (udev backend).
        let mut mods = keyboard.modifier_state();
        mods.num_lock = true;
        keyboard.set_modifier_state(mods);

        CrucibleState {
            backend_data,
            socket_name,
            display_handle: dh,
            running: Arc::new(AtomicBool::new(true)),
            handle,
            clock,
            space: Space::default(),
            popups: PopupManager::default(),
            layout: LayoutState::new(seed),
            projection: Projection::default(),
            compositor_state,
            shm_state,
            output_manager_state,
            xdg_shell_state,
            layer_shell_state,
            data_device_state,
            primary_selection_state,
            ext_data_control_state,
            wlr_data_control_state,
            cursor_shape_state,
            xwayland_shell_state,
            xdg_decoration_state,
            fractional_scale_state,
            viewporter_state,
            fifo_manager_state,
            presentation_state,
            frame_pacing: crate::frame_pacing::FramePacing::default(),
            pointer_lock,
            seat_state,
            seat,
            pointer,
            cursor: crate::cursor::Cursor::default(),
            seat_name,
            suppressed_keys: SuppressedKeys::new(),
            key_remap: crucible_keys::Remapper::new(),
            snip: None,
            output_management: crate::output_management::OutputManagement::default(),
            reveal_holds: crate::reveal_hold::RevealHolds::default(),
            login_ready: crate::login_ready::LoginReady::default(),
            quit: crate::login_ready::QuitPhase::default(),
            pending_captures: Vec::new(),
            xwm: None,
            xdisplay: None,
            startup: crate::autostart::Startup::default(),
            theme_dir: None,
            // Only `keyboard` is pre-seeded (the seat was built from it above); the first
            // `apply_config` sees no keyboard change and leaves the keymap alone.
            config: Config {
                keyboard: keyboard_config.clone(),
                ..Config::default()
            },
            bindings: Bindings::default(),
            hover_target: None,
            hover_deferred: false,
            hover_workspace: None,
            hover_absorb: false,
            persist: crate::persist::PersistState::new(store_dir),
            header: crate::header::HeaderState::default(),
            header_text: crate::text::HeaderFonts::new(crate::text::TextRenderer::from_font(None)),
            session_lock,
            idle_notifier_state,
            idle_inhibit_state,
            idle: crate::idle::IdleRuntime::default(),
            night_light: crate::night_light::NightLight::default(),
            input_cycles: crate::ddc::InputCycles::default(),
            dnd_icon: None,
            pending_keyboard_focus: PendingFocus::default(),
            greeter: None,
            present_gate: crate::present_gate::PresentGate::default(),
            handoff_notice: None,
        }
    }

    /// The mode start, first half (right after `init`): the greeter, or a session's `config`
    /// and persistence (slot pins, IPC socket, 1 s auto-save/config tick).
    pub fn start_mode(&mut self, config: Config, greeter: Option<crate::greeter::GreeterSetup>) {
        match greeter {
            Some(setup) => self.start_greeter(setup),
            None => {
                self.apply_config(config);
                self.start_persistence();
            }
        }
    }

    /// The mode start, second half (just before the main loop): XWayland for a session (which
    /// starts at its first outcome), then the mode's ready rule on the fd taken at entry.
    pub fn finish_mode_start(&mut self, ready_fd: Option<crate::login_ready::ReadyFd>) {
        let rule = if self.greeter.is_some() {
            crate::login_ready::ReadyRule::Greeter
        } else {
            self.start_xwayland();
            crate::login_ready::ReadyRule::Session
        };
        self.arm_login_ready(ready_fd, rule);
    }
}
