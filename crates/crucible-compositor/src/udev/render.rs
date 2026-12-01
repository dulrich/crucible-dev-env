//! Per-output rendering and VBlank/frame scheduling for the `udev` backend.
//!
//! Each mapped output drives itself: a page-flip completion
//! ([`CrucibleState::frame_finish`]) delivers presentation feedback and schedules the next
//! repaint one frame out, and [`CrucibleState::render_surface`] composites and submits that
//! frame through the CRTC's [`DrmOutput`](smithay::backend::drm::output::DrmOutput). The
//! element collection itself is the backend-agnostic one in [`crate::render`], so Wayland and
//! XWayland windows appear identically on the winit and DRM paths.
//!
//! Nothing here changes the output topology; it only ever renders outputs that
//! [`super::output`] has already mapped.

use std::io;
use std::time::Duration;

use smithay::{
    backend::{
        SwapBuffersError,
        drm::{DrmAccessError, DrmError, DrmEventMetadata, DrmNode, compositor::FrameFlags},
        renderer::{damage::Error as OutputDamageTrackerError, gles::GlesRenderbuffer},
    },
    output::Output,
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        drm::control::crtc,
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
    },
    wayland::presentation::Refresh,
};
use tracing::{debug, error, warn};

use crate::{
    frame_pacing::{FrameId, FrameRecord, Presented, Submitted, output_frame_duration},
    render::{frame_elements, frame_view},
    state::{CrucibleState, send_dmabuf_feedback, update_primary_scanout_output},
};

use super::UdevData;
use super::output::{UdevOutputId, output_for};

/// The repaint interval used when an output reports no valid refresh.
const FALLBACK_FRAME: Duration = Duration::from_micros(16_667);

impl CrucibleState<UdevData> {
    /// Handles a completed page-flip (VBlank): settles the frame mirror, delivers presentation
    /// feedback and gate reports, and schedules the next frame.
    pub(super) fn frame_finish(
        &mut self,
        dev_id: DrmNode,
        crtc: crtc::Handle,
        metadata: &mut Option<DrmEventMetadata>,
    ) {
        let Some(device_backend) = self.backend_data.backends.get_mut(&dev_id) else {
            error!("Trying to finish frame on non-existent backend {}", dev_id);
            return;
        };
        if !device_backend.surfaces.contains_key(&crtc) {
            // The completion of a surface dropped mid-flip: delivered, so the CRTC's next
            // surface has nothing outstanding to absorb.
            if !device_backend.outstanding.remove(&crtc) {
                error!("Trying to finish frame on non-existent crtc {:?}", crtc);
            }
            return;
        }

        let Some(output) = output_for(
            &self.space,
            UdevOutputId {
                device_id: dev_id,
                crtc,
            },
        ) else {
            return;
        };
        // An invalid refresh never suppresses the completion: only the refresh is unknown.
        let frame_duration = output_frame_duration(&output);

        // Derive the presentation clock + flags from the VBlank metadata.
        let tp = metadata.as_ref().and_then(|metadata| match metadata.time {
            smithay::backend::drm::DrmEventTime::Monotonic(tp) => (!tp.is_zero()).then_some(tp),
            smithay::backend::drm::DrmEventTime::Realtime(_) => None,
        });
        let seq = metadata.as_ref().map(|m| m.sequence).unwrap_or(0);
        let (clock, flags) = if let Some(tp) = tp {
            (
                tp.into(),
                wp_presentation_feedback::Kind::Vsync
                    | wp_presentation_feedback::Kind::HwClock
                    | wp_presentation_feedback::Kind::HwCompletion,
            )
        } else {
            (self.clock.now(), wp_presentation_feedback::Kind::Vsync)
        };

        let Some(surface) = self.backend_data.surface_mut(dev_id, crtc) else {
            return;
        };
        let submit_result = surface
            .drm_output
            .frame_submitted()
            .map_err(Into::<SwapBuffersError>::into);
        let powered_off = surface.power.is_off();
        let outcome = match &submit_result {
            Ok(Some(id)) => Submitted::Flipped(*id),
            Ok(None) => Submitted::Nothing,
            Err(_) => Submitted::Failed,
        };
        // Powered off: the flip that was pending at `clear()` time. Its completion is absorbed
        // (the mirror is unconfirmed) and nothing is shown, so it is not counted: the off output
        // leaves the presentation gate (the lock arm's exemption).
        let presented = self.presentation_completed(
            dev_id,
            crtc,
            outcome,
            Presented {
                output: &output,
                time: clock.into(),
                refresh: frame_duration.map_or(Refresh::Unknown, Refresh::fixed),
                seq: seq as u64,
                flags,
            },
        );
        if powered_off {
            self.present_gate_prune();
            return;
        }
        // The resolution can re-enter the commit handler: look the surface up again.
        let Some(surface) = self.backend_data.surface_mut(dev_id, crtc) else {
            return;
        };

        let schedule_render = match submit_result {
            Ok(_) => {
                if surface.first_flip.take() {
                    tracing::info!(
                        elapsed_ms = crate::startup::elapsed_ms(),
                        output = %output.name(),
                        "startup: first flip completed"
                    );
                }
                crate::startup::note_flip_completed();
                true
            }
            Err(err) => {
                warn!("Error during frame submission: {:?}", err);
                match err {
                    SwapBuffersError::AlreadySwapped => true,
                    // A deactivated device will be re-kicked on session resume; don't reschedule.
                    SwapBuffersError::TemporaryFailure(err) => !matches!(
                        err.downcast_ref::<DrmError>(),
                        Some(&DrmError::DeviceInactive)
                    ),
                    SwapBuffersError::ContextLost(err) => panic!("Rendering loop lost: {err}"),
                }
            }
        };

        // B1 / plan 49: a presented frame at or above an arm's floor presents this output for it.
        self.present_gate_flipped(&output, presented);

        if schedule_render {
            // Schedule the next repaint roughly one frame out.
            let timer = Timer::from_duration(frame_duration.unwrap_or(FALLBACK_FRAME));
            self.handle
                .insert_source(timer, move |_, _, data| {
                    data.render(dev_id, Some(crtc));
                    TimeoutAction::Drop
                })
                .expect("failed to schedule frame timer");
        }
    }

    // --- Presentation state entry points: the only callers of the frame mirror ---
    // (queued: `queue_presentation`; the `frame_submitted` outcome: `presentation_completed`;
    // the slot-clearing mark: `presentation_slots_may_be_cleared` and `power_off_surface`;
    // presented-sync: `present_gate_presented_now`.)

    /// Queues the rendered frame on `(node, crtc)` under a fresh [`FrameId`] and mirrors it with
    /// `record`. Returns whether this was the surface's first queued frame.
    fn queue_presentation(
        &mut self,
        node: DrmNode,
        crtc: crtc::Handle,
        record: FrameRecord,
    ) -> Result<bool, SwapBuffersError> {
        let id = self.frame_pacing.next_frame_id();
        let surface = self
            .backend_data
            .surface_mut(node, crtc)
            .expect("the surface rendered above still exists");
        surface
            .drm_output
            .queue_frame(id)
            .map_err(Into::<SwapBuffersError>::into)?;
        // Queued, not presented: the record resolves at this frame's flip (or rides a
        // replacement that still includes its updates).
        surface.pacing.queued(id, record);
        Ok(surface.first_frame.take())
    }

    /// Settles a completion's `outcome` against the mirror of `(node, crtc)`: presents the frame
    /// that reached the screen to frame pacing, absorbs a stale completion (resetting the
    /// buffers, so the next render repaints in full and queues a frame) and resynchronises a
    /// breach. Returns the presented [`FrameId`] for the gate.
    fn presentation_completed(
        &mut self,
        node: DrmNode,
        crtc: crtc::Handle,
        outcome: Submitted,
        presented: Presented<'_>,
    ) -> Option<FrameId> {
        let surface = self.backend_data.surface_mut(node, crtc)?;
        let completion = surface.pacing.complete(outcome);
        if completion.absorbed {
            debug!(?crtc, "absorbed a stale page-flip completion");
            surface.drm_output.reset_buffers();
        }
        if completion.breach {
            warn!(
                ?crtc,
                ?outcome,
                "frame mirror breach: the page-flip completion contradicts the mirror; resynchronised"
            );
            debug_assert!(!completion.breach, "frame mirror breach: {outcome:?}");
        }
        let (id, record) = completion.presented?;
        self.frame_pacing_present(&record, presented);
        Some(id)
    }

    /// A slot-clearing operation ran on `node` (`initialize_output`, the device reset): the frame
    /// mirror of every surface on it (but `except`) becomes unconfirmed if non-empty, and its held
    /// record is invalidated.
    ///
    /// Seam: any future call of `DrmOutputManager::initialize_output`, `use_mode` or
    /// `try_to_restore_modifiers` (each may commit, and so empty the frame slots of, the device's
    /// other CRTCs) must call this for the surfaces it can affect.
    pub(super) fn presentation_slots_may_be_cleared(
        &mut self,
        node: DrmNode,
        except: Option<crtc::Handle>,
    ) {
        if let Some(device) = self.backend_data.backends.get_mut(&node) {
            for (crtc, surface) in &mut device.surfaces {
                if Some(*crtc) != except {
                    surface.pacing.slots_may_be_cleared();
                }
            }
        }
    }
    /// Renders one CRTC (when `crtc` is `Some`) or all CRTCs on `node`.
    pub(super) fn render(&mut self, node: DrmNode, crtc: Option<crtc::Handle>) {
        let Some(device_backend) = self.backend_data.backends.get(&node) else {
            error!("Trying to render on non-existent backend {}", node);
            return;
        };
        match crtc {
            Some(crtc) => self.render_surface(node, crtc),
            None => {
                let crtcs: Vec<_> = device_backend.surfaces.keys().copied().collect();
                for crtc in crtcs {
                    self.render_surface(node, crtc);
                }
            }
        }
    }
    /// Composites and submits one frame for the output on `(node, crtc)`.
    ///
    /// Reuses the backend-agnostic [`frame_elements`] composition (so Wayland *and* XWayland windows
    /// render), submits the frame through the [`DrmOutput`], records the primary-scanout output for
    /// every surface, queues presentation feedback, and sends frame callbacks. Re-schedules a repaint
    /// when the frame produced no damage.
    pub(super) fn render_surface(&mut self, node: DrmNode, crtc: crtc::Handle) {
        let Some(output) = output_for(
            &self.space,
            UdevOutputId {
                device_id: node,
                crtc,
            },
        ) else {
            return;
        };

        let primary_gpu = self.backend_data.primary_gpu;
        let Some(device) = self.backend_data.backends.get(&node) else {
            return;
        };
        let Some(surface) = device.surfaces.get(&crtc) else {
            return;
        };
        // Powered off by idle blanking: render, queue and reschedule nothing (no frame callbacks
        // either, so clients pause). The wake path schedules the next render.
        if surface.power.is_off() {
            return;
        }
        // Unconfirmed frame mirror (a slot-clearing operation ran under an in-flight flip): queue
        // nothing until that flip's completion settles it; the completion schedules the render.
        if surface.pacing.is_unconfirmed() {
            return;
        }
        // Reveal hold (plan 38): keep the previous frame, submit nothing, but let clients draw.
        // The release enqueues the render that restarts this output (no flip is pending then).
        if self.render_admission(&output) == crate::reveal_hold::RenderAdmission::Skip {
            self.finish_frame(
                &output,
                self.clock.now().into(),
                Some(Duration::from_secs(1)),
            );
            return;
        }
        let render_node = device.render_node.unwrap_or(primary_gpu);

        // Dead-cursor reset plus this output's owned frame inputs (the cursor only when the
        // pointer is over this output, output-local).
        let inputs = self.begin_frame(&output);

        // Select a renderer: same-GPU is a single renderer, cross-GPU needs the scanout format.
        let format = self.backend_data.backends[&node].surfaces[&crtc]
            .drm_output
            .format();
        let mut renderer = UdevData::renderer_for(
            &mut self.backend_data.gpus,
            primary_gpu,
            render_node,
            format,
        )
        .unwrap();

        // Compose from disjoint field borrows: `renderer` holds `self.backend_data.gpus`; the
        // cursor is the separate `self.cursor` field.
        let view = frame_view!(self, &output, &inputs, self.dnd_icon.as_ref());
        let (elements, clear_color) =
            frame_elements(view, &mut self.header_text, &mut self.cursor, &mut renderer);

        let surface = self
            .backend_data
            .backends
            .get_mut(&node)
            .unwrap()
            .surfaces
            .get_mut(&crtc)
            .unwrap();
        let result = surface
            .drm_output
            .render_frame(&mut renderer, &elements, clear_color, FrameFlags::DEFAULT)
            .map(|res| (!res.is_empty, res.states))
            .map_err(|err| match err {
                smithay::backend::drm::compositor::RenderFrameError::PrepareFrame(err) => {
                    SwapBuffersError::from(err)
                }
                smithay::backend::drm::compositor::RenderFrameError::RenderFrame(
                    OutputDamageTrackerError::Rendering(err),
                ) => SwapBuffersError::from(err),
                _ => unreachable!(),
            });

        let result = result.and_then(|(rendered, states)| {
            update_primary_scanout_output(&self.space, &output, self.dnd_icon.as_ref(), &states);
            // The registered updates this frame includes (every rendered role, `Skipped` excluded).
            let record = self.frame_pacing.select(&states);
            if rendered {
                // A failed queue must reach the recovery match below: swallowing it (as this
                // port once did) leaves the CRTC with no page-flip pending and no timer, so the
                // output never renders again — the black screen after a VT round-trip.
                // Its id is above every pending gate arm's floor (after the lock arm, every
                // frame is a locked one).
                if self.queue_presentation(node, crtc, record)? {
                    tracing::info!(
                        elapsed_ms = crate::startup::elapsed_ms(),
                        output = %output.name(),
                        "startup: first frame queued"
                    );
                }
            } else if let Some(surface) = self.backend_data.surface_mut(node, crtc) {
                // Empty render: held for the refresh timer below only with nothing in flight.
                surface.pacing.rendered_empty(record);
            }
            // Send frame callbacks so clients draw their next frame.
            self.finish_frame(
                &output,
                self.clock.now().into(),
                Some(Duration::from_secs(1)),
            );
            let surface = self
                .backend_data
                .backends
                .get(&node)
                .and_then(|device| device.surfaces.get(&crtc));
            if let Some(fb) = surface.and_then(|surface| surface.dmabuf_feedback.as_ref()) {
                send_dmabuf_feedback(
                    &self.space,
                    &output,
                    &states,
                    &fb.render_feedback,
                    &fb.scanout_feedback,
                );
            }
            Ok(rendered)
        });
        // Preferred fractional scale per surface, tracking its primary scan-out output (recorded
        // above by `update_primary_scanout_output`).
        if result.is_ok() {
            self.update_fractional_scales(&output);
        }

        let reschedule = match result {
            Ok(rendered) => !rendered,
            Err(err) => match recovery_for(&err) {
                Recovery::Retry => {
                    debug!("Rendering deferred: {:?}", err);
                    true
                }
                Recovery::ResetAndRetry => {
                    // A foreign DRM master (X on another VT) changed CRTC/connector/plane state
                    // while we were paused, so our atomic test no longer validates. Reset the whole
                    // device to a known state and repaint, as smithay's anvil does.
                    warn!("Atomic test failed, resetting DRM state: {:?}", err);
                    if let Some(device) = self.backend_data.backends.get_mut(&node) {
                        if let Err(err) = device.drm_output_manager.device_mut().reset_state() {
                            error!(%err, "Failed to reset DRM device state");
                        }
                    }
                    // Defensive: the reset disabled every CRTC (held scanouts are gone) and is
                    // not shown to keep the frame slots; marking costs at most one frame.
                    self.presentation_slots_may_be_cleared(node, None);
                    // The reset may have dropped the gamma LUT: re-send the ramp.
                    self.night_light.cache.invalidate_where(|(n, _)| *n == node);
                    self.evaluate_night_light();
                    true
                }
                Recovery::Drop => {
                    warn!("Error during rendering: {:?}", err);
                    false
                }
                Recovery::Fatal => panic!("Rendering loop lost: {err}"),
            },
        };

        if reschedule {
            if let Some(refresh) = output_frame_duration(&output) {
                let timer = Timer::from_duration(refresh);
                self.handle
                    .insert_source(timer, move |_, _, data| {
                        data.release_held_updates(node, crtc);
                        data.render(node, Some(crtc));
                        TimeoutAction::Drop
                    })
                    .expect("failed to schedule frame timer");
            }
        }
    }

    /// The refresh boundary after an empty render: its held updates (already on screen, nothing
    /// was pending or queued) resolve as presented now.
    fn release_held_updates(&mut self, node: DrmNode, crtc: crtc::Handle) {
        let Some(output) = output_for(
            &self.space,
            UdevOutputId {
                device_id: node,
                crtc,
            },
        ) else {
            return;
        };
        let Some(record) = self
            .backend_data
            .surface_mut(node, crtc)
            .and_then(|surface| surface.pacing.take_held())
        else {
            return;
        };
        let now = self.clock.now().into();
        self.frame_pacing_present(
            &record,
            Presented::unsynced(&output, now, output_frame_duration(&output)),
        );
    }
}

/// How [`CrucibleState::render_surface`] recovers from a failed render or queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recovery {
    /// Transient (session paused, or permission denied mid VT-switch): repaint next frame.
    Retry,
    /// The atomic test failed (stale KMS state after a VT switch): reset the device, repaint.
    ResetAndRetry,
    /// Nothing to do this frame (already swapped, or an unrecognised transient error).
    Drop,
    /// The rendering context is gone.
    Fatal,
}

/// Classifies a render/queue error into its [`Recovery`]; mirrors smithay's anvil.
fn recovery_for(err: &SwapBuffersError) -> Recovery {
    match err {
        SwapBuffersError::AlreadySwapped => Recovery::Drop,
        SwapBuffersError::TemporaryFailure(err) => match err.downcast_ref::<DrmError>() {
            Some(DrmError::DeviceInactive) => Recovery::Retry,
            Some(DrmError::Access(DrmAccessError { source, .. }))
                if source.kind() == io::ErrorKind::PermissionDenied =>
            {
                Recovery::Retry
            }
            _ => Recovery::Drop,
        },
        SwapBuffersError::ContextLost(err) => match err.downcast_ref::<DrmError>() {
            Some(DrmError::TestFailed(_)) => Recovery::ResetAndRetry,
            _ => Recovery::Fatal,
        },
    }
}

impl CrucibleState<UdevData> {
    /// Captures `output` offscreen with no cursor (plan 34): the same renderer selection as
    /// [`CrucibleState::render_surface`] (the output's render node, cross-GPU through the primary
    /// GPU with the scanout format), rendering into a [`GlesRenderbuffer`] and reading it back.
    pub(super) fn capture_surface(
        &mut self,
        output: &Output,
    ) -> Result<crate::capture::Capture, crate::capture::CaptureError> {
        use crate::capture::CaptureError;
        let id = *output
            .user_data()
            .get::<UdevOutputId>()
            .ok_or(CaptureError::NoOutput)?;
        let primary_gpu = self.backend_data.primary_gpu;
        let device = self
            .backend_data
            .backends
            .get(&id.device_id)
            .ok_or(CaptureError::NoOutput)?;
        let surface = device
            .surfaces
            .get(&id.crtc)
            .ok_or(CaptureError::NoOutput)?;
        let render_node = device.render_node.unwrap_or(primary_gpu);
        let format = surface.drm_output.format();
        let inputs = self.capture_inputs(output);
        let mut renderer = UdevData::renderer_for(
            &mut self.backend_data.gpus,
            primary_gpu,
            render_node,
            format,
        )
        .map_err(|e| CaptureError::Render(e.to_string()))?;
        let view = frame_view!(self, output, &inputs, None);
        crate::capture::render_capture::<_, GlesRenderbuffer>(
            &mut renderer,
            view,
            &mut self.header_text,
            &mut self.cursor,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::reexports::drm::control::RawResourceHandle;

    fn crtc() -> crtc::Handle {
        crtc::Handle::from(RawResourceHandle::new(86).unwrap())
    }

    #[test]
    fn test_failed_after_a_vt_switch_resets_and_retries() {
        let err: SwapBuffersError = DrmError::TestFailed(crtc()).into();
        assert_eq!(recovery_for(&err), Recovery::ResetAndRetry);
    }

    #[test]
    fn paused_device_retries() {
        let err: SwapBuffersError = DrmError::DeviceInactive.into();
        assert_eq!(recovery_for(&err), Recovery::Retry);
    }

    #[test]
    fn already_swapped_drops_the_frame() {
        assert_eq!(
            recovery_for(&SwapBuffersError::AlreadySwapped),
            Recovery::Drop
        );
    }
}
