//! Nested `winit` backend for development.
//!
//! Runs CDE as a window inside an existing Wayland or X11 session, for fast iteration without a
//! spare TTY. [`run_winit`] brings up a [`Display`] and a calloop [`EventLoop`] parameterized over
//! [`CrucibleState<WinitData>`], creates a [`winit`](smithay::backend::winit) window backed by a
//! [`GlesRenderer`], treats that window as a single Smithay [`Output`], and drives a render loop
//! that composites the mapped client surfaces plus the cursor each frame. Selected at runtime via
//! `--winit`.
//!
//! ## Render path
//! Each frame collects the mapped windows from the desktop
//! [`Space`](smithay::desktop::Space), the chrome, header and cursor (or, while locked, only the
//! lock surface) via the shared [`crate::render::frame_elements`], presents them, then sends frame
//! callbacks so clients keep drawing. `space.refresh()` / `popups.cleanup()` run each iteration.
//! Input events are handed to [`CrucibleState::process_input_event`].

use std::time::{Duration, Instant};

use smithay::{
    backend::{
        allocator::dmabuf::Dmabuf,
        egl::EGLDevice,
        renderer::{
            ImportDma, ImportMemWl,
            damage::Error as OutputDamageTrackerError,
            damage::OutputDamageTracker,
            gles::{GlesRenderbuffer, GlesRenderer},
        },
        winit::{self, WinitEvent},
    },
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::EventLoop,
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::Display, winit::event_loop::pump_events::PumpStatus,
    },
    utils::Transform,
    wayland::{
        dmabuf::{DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
        presentation::Refresh,
    },
};
use tracing::{error, info, warn};

use crate::{
    render::{frame_elements, frame_view},
    state::{Backend, CrucibleState},
};

/// Name advertised for the single output backed by the winit window.
pub const OUTPUT_NAME: &str = "winit";

/// Backend data for the nested `winit` development backend.
///
/// Holds the `winit`-hosted [`GlesRenderer`] and the per-output damage tracker driving rendering.
#[derive(Debug)]
pub struct WinitData {
    /// The `winit` graphics backend wrapping the GL ES renderer and its window/EGL surface.
    backend: winit::WinitGraphicsBackend<GlesRenderer>,
    /// Damage tracker for the single winit output.
    damage_tracker: OutputDamageTracker,
    /// The `zwp_linux_dmabuf_v1` state and global (created before the first client can connect).
    dmabuf_state: (DmabufState, DmabufGlobal),
}

impl DmabufHandler for CrucibleState<WinitData> {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.backend_data.dmabuf_state.0
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        let imported = self
            .backend_data
            .backend
            .renderer()
            .import_dmabuf(&dmabuf, None)
            .is_ok();
        crate::dmabuf::notify_import::<Self>(imported, &dmabuf, notifier, |_| {});
    }
}

impl Backend for WinitData {
    fn seat_name(&self) -> String {
        String::from("winit")
    }

    fn capture_output(
        state: &mut CrucibleState<Self>,
        output: &Output,
    ) -> Result<crate::capture::Capture, crate::capture::CaptureError> {
        let inputs = state.capture_inputs(output);
        let view = frame_view!(state, output, &inputs, None);
        let renderer = state.backend_data.backend.renderer();
        crate::capture::render_capture::<_, GlesRenderbuffer>(
            renderer,
            view,
            &mut state.header_text,
            &mut state.cursor,
        )
    }

    fn reset_buffers(&mut self, _output: &Output) {}

    fn early_import(
        &mut self,
        _surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) {
    }

    fn update_led_state(&mut self, _led_state: smithay::input::keyboard::LedState) {}

    /// Re-maps the single output at its effective origin (live override, else config, else
    /// `(0,0)`), so a live apply moves the Space and the `Output` state together, then re-lays it.
    fn outputs_changed(state: &mut CrucibleState<Self>) {
        let outputs: Vec<Output> = state.space.outputs().cloned().collect();
        for output in &outputs {
            remap_at_effective_origin(state, output);
            state.relayout_output(output);
        }
        state.apply_layout();
    }
}

/// Maps `output` at its effective origin in both the Space and the `Output` state.
fn remap_at_effective_origin(state: &mut CrucibleState<WinitData>, output: &Output) {
    let position = state
        .effective_output_position(&output.name())
        .unwrap_or((0, 0));
    output.change_current_state(None, None, None, Some(position.into()));
    state.space.map_output(output, position);
}

/// Brings up and runs the nested `winit` development backend.
///
/// Creates the Wayland [`Display`] and calloop [`EventLoop`], opens a `winit` window with a
/// [`GlesRenderer`], registers it as a single [`Output`], builds the [`CrucibleState`] (which
/// exports the Wayland socket / `WAYLAND_DISPLAY` and the Wayland globals + the seat), then loops:
/// pumping [`WinitEvent`]s, compositing the mapped surfaces and cursor, dispatching the event loop,
/// sending frame callbacks, and flushing clients.
///
/// Returns the process exit status once the window is closed (0) or a fatal error occurs (1).
pub fn run_winit() -> i32 {
    run_winit_mode(None)
}

/// [`run_winit`], optionally in greeter mode (`crucible greeter --winit`); returns the process
/// exit status (greeter mode: 0 once the session started).
pub fn run_winit_mode(greeter: Option<crate::greeter::GreeterSetup>) -> i32 {
    // Plan 45/46: the login readiness fd, taken before any thread or child exists (the greeter
    // takes it too).
    let ready_fd = crate::login_ready::take_from_env();
    let mut event_loop: EventLoop<CrucibleState<WinitData>> = match EventLoop::try_new() {
        Ok(loop_) => loop_,
        Err(err) => {
            error!("Failed to create the event loop: {}", err);
            return 1;
        }
    };
    let display: Display<CrucibleState<WinitData>> = Display::new().unwrap();
    // Bind the Wayland socket before any backend initialises: a failure exits cleanly, with no
    // window opened and no session taken.
    let socket = match crate::state::bind_wayland_socket() {
        Ok(socket) => socket,
        Err(err) => {
            error!("cannot create the Wayland socket: {err}");
            return 1;
        }
    };
    let mut display_handle = display.handle();

    let (mut backend, mut winit) = match winit::init::<GlesRenderer>() {
        Ok(ret) => ret,
        Err(err) => {
            error!("Failed to initialize winit backend: {}", err);
            return 1;
        }
    };
    let size = backend.window_size();

    let mode = Mode {
        size,
        refresh: 60_000,
    };
    let output = Output::new(
        OUTPUT_NAME.to_string(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "Crucible".into(),
            model: "Winit".into(),
            serial_number: "Unknown".into(),
        },
    );
    let _global = output.create_global::<CrucibleState<WinitData>>(&display_handle);
    output.change_current_state(
        Some(mode),
        Some(Transform::Flipped180),
        None,
        Some((0, 0).into()),
    );
    let startup_config = match &greeter {
        Some(g) => crate::greeter::greeter_config(&g.profile),
        None => crate::config::load_startup_config(),
    };
    // The configured scale is set before mapping so the Space geometry and model rect are logical.
    let scale = crate::config::configured_scale(&startup_config, OUTPUT_NAME);
    output.change_current_state(None, None, Some(scale), None);
    output.set_preferred(mode);

    let damage_tracker = OutputDamageTracker::from_output(&output);

    // linux-dmabuf: v5 with default feedback when EGL device discovery yields a render node,
    // otherwise a plain v3 format list. Created here, before `start_session`, so it exists before
    // any client can connect; nested startup never fails because of it.
    let dmabuf_formats = backend.renderer().dmabuf_formats();
    let render_node = EGLDevice::device_for_display(backend.renderer().egl_context().display())
        .and_then(|device| device.try_get_render_node());
    let default_feedback = match render_node {
        Ok(Some(node)) => {
            match DmabufFeedbackBuilder::new(node.dev_id(), dmabuf_formats.clone()).build() {
                Ok(feedback) => Some(feedback),
                Err(err) => {
                    warn!(%err, "failed to build dmabuf feedback, dmabuf will use v3");
                    None
                }
            }
        }
        Ok(None) => {
            warn!("failed to query render node, dmabuf will use v3");
            None
        }
        Err(err) => {
            warn!(
                ?err,
                "failed to get egl device for display, dmabuf will use v3"
            );
            None
        }
    };
    let dmabuf_state = crate::dmabuf::create_global::<CrucibleState<WinitData>>(
        &display_handle,
        dmabuf_formats,
        default_feedback.as_ref(),
    );

    let data = WinitData {
        backend,
        damage_tracker,
        dmabuf_state,
    };

    let mut state = CrucibleState::init(
        display,
        event_loop.handle(),
        data,
        Some(socket),
        &startup_config.keyboard,
        greeter.is_some(),
    );
    state.start_mode(startup_config, greeter);
    state
        .shm_state
        .update_formats(state.backend_data.backend.renderer().shm_formats());
    remap_at_effective_origin(&mut state, &output);
    // Adopt the model's initial output for this single winit output and size it to its logical
    // size (the window's pixels divided by the configured scale).
    state.register_output(&output);
    state.output_layout_changed();
    // XWayland for a session (on readiness it exports `DISPLAY` and attaches the X11 window
    // manager; see `crate::xwayland`), then the mode's ready rule.
    state.finish_mode_start(ready_fd);
    let start_time = Instant::now();

    info!("Initialization completed, starting the main loop.");

    while state.running.load(std::sync::atomic::Ordering::SeqCst) {
        let status = winit.dispatch_new_events(|event| match event {
            WinitEvent::Resized { size, .. } => {
                let mode = Mode {
                    size,
                    refresh: 60_000,
                };
                output.change_current_state(Some(mode), None, None, None);
                output.set_preferred(mode);
                remap_at_effective_origin(&mut state, &output);
                // Keep the model's stored rect in sync, then re-tile (model-driven, idempotent).
                state.sync_output_rect(&output);
                state.apply_layout();
                state.output_layout_changed();
            }
            WinitEvent::CloseRequested => {
                state
                    .running
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            }
            // Funnel winit input (keyboard/pointer) into the seat. The Super-leader is
            // intercepted inside; everything else is forwarded to the focused client.
            WinitEvent::Input(event) => state.process_input_event(event),
            // Redraw/CreateSurface events are handled by the render loop below.
            _ => (),
        });

        if let PumpStatus::Exit(_) = status {
            state
                .running
                .store(false, std::sync::atomic::Ordering::SeqCst);
            break;
        }

        // Compose and present the frame: mapped surfaces from the Space, with the cursor on top.
        // A reveal-held output (plan 38) composites nothing: the last swap stays on screen, and
        // frame callbacks below still go out. The loop renders every iteration, so a release
        // needs no render hook here.
        if state.render_admission(&output) == crate::reveal_hold::RenderAdmission::Render {
            // Inputs that need `&mut state` as a whole (incl. the dead-cursor reset) are built
            // before the backend borrow below; the frame is then composed from disjoint field
            // borrows beside the renderer.
            let inputs = state.begin_frame(&output);

            let backend = &mut state.backend_data.backend;
            let damage_tracker = &mut state.backend_data.damage_tracker;
            let age = backend.buffer_age().unwrap_or(0);
            let view = frame_view!(state, &output, &inputs, state.dnd_icon.as_ref());
            let header_text = &mut state.header_text;
            let cursor = &mut state.cursor;
            let render_res = backend.bind().and_then(|(renderer, mut fb)| {
                let (elements, clear_color) = frame_elements(view, header_text, cursor, renderer);
                damage_tracker
                    .render_output(renderer, &mut fb, age, &elements, clear_color)
                    .map_err(|err| match err {
                        OutputDamageTrackerError::Rendering(err) => err.into(),
                        OutputDamageTrackerError::OutputNoMode(_) => unreachable!(),
                    })
            });

            // Plan 49: a submitted frame stands in for presentation (a nested proxy), also when
            // nothing changed since the last one (the first locked frame always carries damage,
            // its clear colour differs).
            let mut submitted = false;
            let mut pacing_record = None;
            match render_res {
                Ok(render_output_result) => {
                    // Track primary scan-out so the fractional-scale walk below has an output.
                    crate::state::update_primary_scanout_output(
                        &state.space,
                        &output,
                        state.dnd_icon.as_ref(),
                        &render_output_result.states,
                    );
                    if let Some(damage) = render_output_result.damage {
                        if let Err(err) = backend.submit(Some(damage)) {
                            warn!("Failed to submit buffer: {}", err);
                        } else {
                            submitted = true;
                        }
                    } else {
                        submitted = true;
                    }
                    pacing_record = Some(state.frame_pacing.select(&render_output_result.states));
                }
                Err(smithay::backend::SwapBuffersError::ContextLost(err)) => {
                    error!("Critical rendering error: {}", err);
                    state
                        .running
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                }
                Err(err) => warn!("Rendering error: {}", err),
            }
            if submitted {
                state.present_gate_presented_now(&output);
                // Plan 56: a successful swap (or an undamaged frame, already on screen) presents
                // the registered updates it included, at the monotonic submit time.
                if let Some(record) = pacing_record {
                    let refresh = output.current_mode().map_or(Refresh::Unknown, |mode| {
                        Refresh::fixed(Duration::from_secs_f64(1_000f64 / mode.refresh as f64))
                    });
                    state.frame_pacing_present(
                        &record,
                        crate::frame_pacing::Presented {
                            output: &output,
                            time: state.clock.now().into(),
                            refresh,
                            seq: 0,
                            flags: wp_presentation_feedback::Kind::empty(),
                        },
                    );
                }
            }
        }

        // Send frame callbacks so clients render their next frame.
        state.finish_frame(&output, start_time.elapsed(), Some(Duration::ZERO));
        state.update_fractional_scales(&output);

        let result = event_loop.dispatch(Some(Duration::from_millis(16)), &mut state);
        if result.is_err() {
            state
                .running
                .store(false, std::sync::atomic::Ordering::SeqCst);
        } else {
            state.space.refresh();
            state.popups.cleanup();
            display_handle.flush_clients().unwrap();
        }
    }
    state.greeter_exit_code().unwrap_or(0)
}
