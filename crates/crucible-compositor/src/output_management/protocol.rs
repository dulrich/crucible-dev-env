//! Protocol glue: per-client head and mode objects, the per-iteration publication
//! ([`CrucibleState::publish_output_heads`], each manager's [`SentState`] diffed against the
//! current state), and apply.

use std::sync::Mutex;

use smithay::reexports::wayland_protocols_wlr::output_management::v1::server::{
    zwlr_output_configuration_v1::{self as cfg, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self as head, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self as manager, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::{self as mode, ZwlrOutputModeV1},
};
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, backend::ClientId,
};
use tracing::{info, warn};

use crate::state::{Backend, CrucibleState};

use super::MANAGER_VERSION;
use super::configuration::{ConfigData, PendingConfig, PendingHead, lock};
use super::decide::{HeadChange, HeadState, Outcome, Requested, decide};
use super::effective::OutputOverrides;
use super::snapshot::{SentState, SnapshotTracker, head_state};

// ---- protocol state ----------------------------------------------------------------------------

/// One client's head object and its mode objects.
#[derive(Debug)]
struct ClientHead {
    id: u64,
    /// The head object; `None` once the client released it (it then gets no further events).
    head: Option<ZwlrOutputHeadV1>,
    modes: Vec<ZwlrOutputModeV1>,
}

/// One bound manager.
#[derive(Debug)]
struct ManagerEntry {
    manager: ZwlrOutputManagerV1,
    heads: Vec<ClientHead>,
    /// What this manager has been sent (the publication diffs against it).
    sent: SentState,
}

/// The server state on [`CrucibleState`].
#[derive(Debug, Default)]
pub struct OutputManagement {
    /// The live overrides.
    pub overrides: OutputOverrides,
    /// The current head state and serial (what decisions and binds read).
    tracker: SnapshotTracker,
    /// Bound, not stopped, managers.
    managers: Vec<ManagerEntry>,
}

impl OutputManagement {
    /// The reload rule (plan 53): a config reload that changed any `output` block clears the live
    /// overrides; an unrelated reload keeps them. Returns whether overrides were cleared.
    pub fn reload_output_blocks(&mut self, outputs_changed: bool) -> bool {
        if !outputs_changed || self.overrides.is_empty() {
            return false;
        }
        self.overrides = OutputOverrides::default();
        true
    }
}

/// Head user data: the output's id.
#[derive(Debug)]
pub struct HeadData(pub(super) u64);

/// Mode user data: the head id and the mode's index.
#[derive(Debug)]
pub struct ModeData {
    pub(super) head: u64,
    pub(super) index: usize,
}

/// Advertises `zwlr_output_manager_v1` to every client.
pub fn create_global<B: Backend + 'static>(dh: &DisplayHandle) {
    let _ = dh.create_global::<CrucibleState<B>, ZwlrOutputManagerV1, ()>(MANAGER_VERSION, ());
}

/// Sends `h`'s modes on `head`, returning the mode objects.
fn send_modes<B: Backend + 'static>(
    dh: &DisplayHandle,
    client: &Client,
    head: &ZwlrOutputHeadV1,
    h: &HeadState,
) -> Vec<ZwlrOutputModeV1> {
    let mut out = Vec::with_capacity(h.modes.len());
    for (index, m) in h.modes.iter().enumerate() {
        let Ok(mode) = client.create_resource::<ZwlrOutputModeV1, ModeData, CrucibleState<B>>(
            dh,
            head.version(),
            ModeData { head: h.id, index },
        ) else {
            continue;
        };
        head.mode(&mode);
        mode.size(m.width, m.height);
        if m.refresh > 0 {
            mode.refresh(m.refresh);
        }
        if m.preferred {
            mode.preferred();
        }
        out.push(mode);
    }
    out
}

/// Sends the current-mode event for `h`, if it has one.
fn send_current_mode(head: &ZwlrOutputHeadV1, modes: &[ZwlrOutputModeV1], h: &HeadState) {
    if let Some(mode) = h.current_mode.and_then(|i| modes.get(i)) {
        head.current_mode(mode);
    }
}

/// Introduces `h` to one manager.
fn send_new_head<B: Backend + 'static>(
    dh: &DisplayHandle,
    manager: &ZwlrOutputManagerV1,
    h: &HeadState,
) -> Option<ClientHead> {
    let client = manager.client()?;
    let version = manager.version();
    let head = client
        .create_resource::<ZwlrOutputHeadV1, HeadData, CrucibleState<B>>(
            dh,
            version,
            HeadData(h.id),
        )
        .ok()?;
    manager.head(&head);
    head.name(h.name.clone());
    head.description(h.description.clone());
    if let Some((w, hh)) = h.physical_size {
        head.physical_size(w, hh);
    }
    let modes = send_modes::<B>(dh, &client, &head, h);
    head.enabled(1);
    send_current_mode(&head, &modes, h);
    head.position(h.position.0, h.position.1);
    head.transform(h.transform.into());
    head.scale(h.scale);
    if version >= 2 {
        for (value, send) in [
            (
                &h.make,
                ZwlrOutputHeadV1::make as fn(&ZwlrOutputHeadV1, String),
            ),
            (&h.model, ZwlrOutputHeadV1::model),
            (&h.serial_number, ZwlrOutputHeadV1::serial_number),
        ] {
            if let Some(v) = value {
                send(&head, v.clone());
            }
        }
    }
    if version >= 4 {
        head.adaptive_sync(head::AdaptiveSyncState::Disabled);
    }
    Some(ClientHead {
        id: h.id,
        head: Some(head),
        modes,
    })
}

/// Sends what changed between `old` and `new` on one client head.
fn send_head_delta<B: Backend + 'static>(
    dh: &DisplayHandle,
    ch: &mut ClientHead,
    old: &HeadState,
    new: &HeadState,
) {
    // A released head gets no further events (its modes are only retired when it goes away).
    let Some(head) = ch.head.clone() else {
        return;
    };
    if old.modes != new.modes {
        for mode in ch.modes.drain(..) {
            mode.finished();
        }
        if let Some(client) = head.client() {
            ch.modes = send_modes::<B>(dh, &client, &head, new);
        }
        send_current_mode(&head, &ch.modes, new);
    } else if old.current_mode != new.current_mode {
        send_current_mode(&head, &ch.modes, new);
    }
    if old.position != new.position {
        head.position(new.position.0, new.position.1);
    }
    if old.transform != new.transform {
        head.transform(new.transform.into());
    }
    if old.scale != new.scale {
        head.scale(new.scale);
    }
}

/// Retires one client head and its modes (plan 53: a head that goes away is finished along with its
/// modes). Mode retirement is independent of the head: every still-alive mode gets `finished`, but
/// the head itself only if the client has not released it (a released head gets no further events).
fn retire<M, H>(
    modes: Vec<M>,
    head: Option<H>,
    mode_alive: impl Fn(&M) -> bool,
    mut finish_mode: impl FnMut(M),
    finish_head: impl FnOnce(H),
) {
    for mode in modes.into_iter().filter(|m| mode_alive(m)) {
        finish_mode(mode);
    }
    if let Some(head) = head {
        finish_head(head);
    }
}

/// Retires one client head and its modes: see [`retire`].
fn finish_head(ch: ClientHead) {
    retire(
        ch.modes,
        ch.head,
        Resource::is_alive,
        |mode| mode.finished(),
        |head| head.finished(),
    );
}

impl<B: Backend + 'static> CrucibleState<B> {
    /// Refreshes the current head state (and its serial) from the mapped outputs. Synchronous;
    /// sends nothing. Called where a decision or a bind needs it current, and by the publication.
    fn refresh_output_heads(&mut self) {
        let heads: Vec<HeadState> = self.space.outputs().map(head_state).collect();
        let _ = self.output_management.tracker.update(heads);
    }

    /// The per-iteration publication, called once from each backend's dispatch tail beside
    /// `flush_clients`: refreshes the current heads and sends every bound manager the net delta
    /// from what it was last sent, then `done` with the current serial. Changes inside one
    /// iteration coalesce into one update. Snip cancellation is not here: see
    /// [`CrucibleState::begin_geometry_change`].
    pub fn publish_output_heads(&mut self) {
        self.refresh_output_heads();
        let dh = self.display_handle.clone();
        let om = &mut self.output_management;
        om.managers.retain(|e| e.manager.is_alive());
        for entry in &mut om.managers {
            let Some(update) = entry.sent.pending(&om.tracker) else {
                continue;
            };
            let (finished, kept): (Vec<_>, Vec<_>) = entry
                .heads
                .drain(..)
                .partition(|ch| update.finished.contains(&ch.id));
            entry.heads = kept;
            for ch in finished {
                finish_head(ch);
            }
            for (old, new) in &update.changed {
                if let Some(ch) = entry.heads.iter_mut().find(|c| c.id == new.id) {
                    send_head_delta::<B>(&dh, ch, old, new);
                }
            }
            for h in &update.added {
                if let Some(ch) = send_new_head::<B>(&dh, &entry.manager, h) {
                    entry.heads.push(ch);
                }
            }
            entry.manager.done(update.serial);
            entry.sent.advance(&om.tracker);
        }
    }

    /// Installs an accepted configuration's overrides and reconciles the geometry: the same
    /// planner over the same projection `decide` validated against.
    fn apply_output_changes(&mut self, changes: Vec<HeadChange>) {
        if changes.is_empty() {
            return;
        }
        for change in &changes {
            info!(output = %change.name, position = ?change.position, scale_120 = ?change.scale_120, "output management: applied");
            self.output_management.overrides.install(change);
        }
        self.reconcile_output_geometry();
    }

    /// `test`/`apply` of `config`.
    pub(super) fn finish_configuration(&mut self, config: &ZwlrOutputConfigurationV1, apply: bool) {
        let (serial, requests) = {
            let Some(data) = config.data::<ConfigData>() else {
                return;
            };
            let mut pending = lock(data);
            if pending.used {
                config.post_error(cfg::Error::AlreadyUsed, "configuration already used");
                return;
            }
            pending.used = true;
            let requests: Vec<Requested> = pending
                .heads
                .iter()
                .map(|p| match p {
                    PendingHead::Disable(id) => Requested::Disable(*id),
                    PendingHead::Enable(r) => Requested::Enable(lock(r).clone()),
                })
                .collect();
            (pending.serial, requests)
        };
        // Bring the current state up to date first, so a missed change reads as stale.
        self.refresh_output_heads();
        let desired = self.desired_output_positions();
        let tracker = &self.output_management.tracker;
        match decide(tracker.serial, &tracker.heads, &desired, serial, &requests) {
            Outcome::Cancelled => config.cancelled(),
            Outcome::UnconfiguredHead => {
                config.post_error(cfg::Error::UnconfiguredHead, "a head was not configured");
            }
            Outcome::Failed(reason) => {
                warn!(reason, apply, "output management: configuration failed");
                config.failed();
            }
            Outcome::Succeeded(changes) => {
                config.succeeded();
                if apply {
                    self.apply_output_changes(changes);
                }
            }
        }
    }
}

impl<B: Backend + 'static> GlobalDispatch<ZwlrOutputManagerV1, ()> for CrucibleState<B> {
    fn bind(
        state: &mut Self,
        dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrOutputManagerV1>,
        _data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let manager = data_init.init(resource, ());
        // A fresh bind gets the current heads and serial now, and records what it was sent so
        // the dispatch tail sends it only later changes.
        state.refresh_output_heads();
        let tracker = &state.output_management.tracker;
        let mut heads = Vec::new();
        for h in &tracker.heads {
            if let Some(ch) = send_new_head::<B>(dh, &manager, h) {
                heads.push(ch);
            }
        }
        manager.done(tracker.serial);
        let sent = SentState::of(tracker);
        state.output_management.managers.push(ManagerEntry {
            manager,
            heads,
            sent,
        });
    }
}

impl<B: Backend + 'static> Dispatch<ZwlrOutputManagerV1, ()> for CrucibleState<B> {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &ZwlrOutputManagerV1,
        request: manager::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            manager::Request::CreateConfiguration { id, serial } => {
                data_init.init(
                    id,
                    Mutex::new(PendingConfig {
                        serial,
                        used: false,
                        heads: Vec::new(),
                    }),
                );
            }
            manager::Request::Stop => {
                state
                    .output_management
                    .managers
                    .retain(|e| &e.manager != resource);
                resource.finished();
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _client: ClientId, resource: &ZwlrOutputManagerV1, _data: &()) {
        state
            .output_management
            .managers
            .retain(|e| &e.manager != resource);
    }
}

impl<B: Backend + 'static> Dispatch<ZwlrOutputHeadV1, HeadData> for CrucibleState<B> {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &ZwlrOutputHeadV1,
        request: head::Request,
        _data: &HeadData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        // The head object is destroyed by the client, so it gets no further events; its mode
        // objects stay tracked and are finished when the head goes away (plan 53).
        if let head::Request::Release = request {
            for entry in &mut state.output_management.managers {
                for ch in &mut entry.heads {
                    if ch.head.as_ref() == Some(resource) {
                        ch.head = None;
                        entry.sent.release(ch.id);
                    }
                }
            }
        }
    }
}

impl<B: Backend + 'static> Dispatch<ZwlrOutputModeV1, ModeData> for CrucibleState<B> {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &ZwlrOutputModeV1,
        _request: mode::Request,
        _data: &ModeData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output_management::fixtures::change;

    #[test]
    fn a_reload_of_output_blocks_clears_overrides() {
        let mut om = OutputManagement::default();
        assert!(!om.reload_output_blocks(true), "nothing to clear");
        om.overrides.install(&change("DP-1", Some((5, 5)), None));
        assert!(
            !om.reload_output_blocks(false),
            "an unrelated reload keeps them"
        );
        assert!(!om.overrides.is_empty());
        assert!(om.reload_output_blocks(true));
        assert!(om.overrides.is_empty());
    }

    #[test]
    fn a_released_head_is_silent_but_its_live_modes_are_finished_when_it_goes() {
        use crate::output_management::fixtures::two;
        // Release, then removal: the publication still names the gone head (so its modes are
        // retired) and the retirement finishes every live mode but never the released head.
        let mut t = SnapshotTracker::default();
        let _ = t.update(two());
        let mut sent = SentState::of(&t);
        sent.release(2);
        let _ = t.update(vec![two()[0].clone()]);
        let up = sent.pending(&t).expect("an update");
        assert_eq!(up.finished, vec![2]);
        sent.advance(&t);
        assert!(sent.released.is_empty(), "forgotten once gone");

        let events = std::cell::RefCell::new(Vec::new());
        let retired = |head: Option<&'static str>| {
            events.borrow_mut().clear();
            retire(
                vec![("m0", true), ("m1", false), ("m2", true)],
                head,
                |m| m.1,
                |m| events.borrow_mut().push(m.0),
                |h| events.borrow_mut().push(h),
            );
            events.borrow().clone()
        };
        // Released (no head object): the live modes only, the destroyed one skipped.
        assert_eq!(retired(None), vec!["m0", "m2"]);
        // Not released: the modes, then the head.
        assert_eq!(retired(Some("head")), vec!["m0", "m2", "head"]);
    }
}
