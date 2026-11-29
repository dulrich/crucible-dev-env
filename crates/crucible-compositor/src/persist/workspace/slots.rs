//! Slot pins: the pending-pin transition, the slot-press decision and the `Action::Slot` /
//! `PinSlot` / `UnpinWorkspace` handlers.

use crucible_persist::slots::slots_path;
use tracing::{info, warn};

use super::super::overlay::PickerMode;
use crate::state::{Backend, CrucibleState};

/// Something that changes the pending slot pin (see [`pin_transition`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::persist) enum PinEvent {
    /// An unpinned `Super+<n>` opens the picker in pin mode.
    SlotOpen(u8),
    /// An overlay open was requested (before its decision: also when ignored or refocused);
    /// `keeps_pin` only for the plain picker.
    OpenOverlay { keeps_pin: bool },
    /// The overlay closed or was given up.
    OverlayClosed,
    /// An open/new/open-folder request completed.
    Completed { succeeded: bool },
}

/// The one pending-pin transition: `(slot to pin now, pending pin afterwards)`.
#[must_use]
pub(in crate::persist) fn pin_transition(
    pending: Option<u8>,
    event: PinEvent,
) -> (Option<u8>, Option<u8>) {
    match event {
        PinEvent::SlotOpen(n) => (None, Some(n)),
        PinEvent::OpenOverlay { keeps_pin: true } => (None, pending),
        PinEvent::OpenOverlay { keeps_pin: false } | PinEvent::OverlayClosed => (None, None),
        PinEvent::Completed { succeeded } => (pending.filter(|_| succeeded), None),
    }
}

impl<B: Backend + 'static> CrucibleState<B> {
    pub(in crate::persist) fn save_slots(&self) {
        let path = slots_path(&self.persist.store_dir);
        if let Err(err) = self.persist.slots.save(&path) {
            warn!(%err, path = %path.display(), "cannot save the slot pins");
        }
    }

    /// `Action::PinSlot(n)`: pins the active workspace's name to slot `n` and saves the pins.
    pub(crate) fn pin_slot(&mut self, n: u8) {
        let ws = self.layout.world.active_workspace_id();
        let Some(name) = self.layout.world.workspace(ws).map(|w| w.name.clone()) else {
            return;
        };
        // An ephemeral workspace is never saved, so `slots.kdl` never names it.
        if self.persist.workspace.is_ephemeral(ws) {
            info!(
                slot = n,
                workspace = name,
                "pin-slot: ephemeral workspace; not pinned"
            );
            return;
        }
        if !self.persist.slots.pin(n, &name) {
            return;
        }
        info!(slot = n, workspace = name, "slot pinned");
        self.save_slots();
    }

    /// `Action::UnpinWorkspace`: clears every slot pin naming the active workspace and saves the
    /// pins when any was cleared.
    pub(crate) fn unpin_workspace(&mut self) {
        let ws = self.layout.world.active_workspace_id();
        let Some(name) = self.layout.world.workspace(ws).map(|w| w.name.clone()) else {
            return;
        };
        if self.persist.slots.unpin_name(&name) {
            info!(workspace = name, "slots unpinned");
            self.save_slots();
        } else {
            info!(workspace = name, "unpin-workspace: no slot pins");
        }
    }

    /// Applies `event` to the pending slot pin (see [`pin_transition`]), pinning when it says so.
    pub(in crate::persist) fn pin_event(&mut self, event: PinEvent) {
        let (pin, rest) = pin_transition(self.persist.workspace.pending_pin, event);
        self.persist.workspace.pending_pin = rest;
        if let Some(n) = pin {
            self.pin_slot(n);
        }
    }

    /// After an open/new/open-folder request: pins the now-active workspace to the pending slot on
    /// success and clears the pending pin either way ([`PinEvent::Completed`]).
    pub(in crate::persist) fn complete_pending_pin(
        &mut self,
        result: Result<(), String>,
    ) -> Result<(), String> {
        self.pin_event(PinEvent::Completed {
            succeeded: result.is_ok(),
        });
        result
    }

    /// `Action::Slot(n)`: opens the workspace pinned to slot `n` (live, else restored from disk
    /// on its last-viewed output). An unpinned slot, or a stale pin (the workspace is neither live
    /// nor saved), opens the picker in pin mode; any other failed open is an `info!` no-op and the
    /// pin is kept.
    pub(crate) fn slot_open(&mut self, n: u8) {
        let pinned = self.persist.slots.get(n).map(str::to_string);
        let target = match pinned {
            None => SlotTarget::OpenPicker { stale: None },
            Some(name) => {
                let live = self.layout.world.workspace_by_name(&name).is_some();
                // An invalid name has no saved file, so it counts as not saved (stale).
                let saved = self.persist.file_of(&name).is_ok_and(|p| p.exists());
                slot_target(Some(name), live, saved)
            }
        };
        match target {
            SlotTarget::OpenPicker { stale } => {
                match stale {
                    None => info!(
                        slot = n,
                        "slot is not pinned; opening the picker in pin mode"
                    ),
                    Some(name) => info!(
                        slot = n,
                        workspace = name,
                        "pinned workspace no longer exists; opening the picker in pin mode"
                    ),
                }
                self.pin_event(PinEvent::SlotOpen(n));
                self.open_picker(PickerMode::Pick);
            }
            SlotTarget::Pinned(name) => {
                if let Err(reason) = self.ipc_open(&name) {
                    info!(
                        slot = n,
                        workspace = name,
                        reason,
                        "slot workspace not opened"
                    );
                }
            }
        }
    }
}

/// What a slot press resolves to.
#[derive(Debug, PartialEq, Eq)]
enum SlotTarget {
    /// Open the pin-mode picker: no pin (`stale` is `None`), or a pin to a workspace that is
    /// neither live nor saved (`stale` is its name).
    OpenPicker { stale: Option<String> },
    /// Pinned to a live or saved workspace: open it (a failure is an `info!` no-op).
    Pinned(String),
}

/// Pure decision for `slot_open`: `pinned` is the slot's pin, `live`/`saved` whether that
/// workspace is live / has a saved file.
fn slot_target(pinned: Option<String>, live: bool, saved: bool) -> SlotTarget {
    match pinned {
        None => SlotTarget::OpenPicker { stale: None },
        Some(name) if live || saved => SlotTarget::Pinned(name),
        Some(name) => SlotTarget::OpenPicker { stale: Some(name) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_target_decisions() {
        let pin = || Some("vault".to_string());
        assert_eq!(
            slot_target(None, false, false),
            SlotTarget::OpenPicker { stale: None }
        );
        assert_eq!(
            slot_target(pin(), false, false),
            SlotTarget::OpenPicker {
                stale: Some("vault".into())
            }
        );
        assert_eq!(
            slot_target(pin(), true, false),
            SlotTarget::Pinned("vault".into())
        );
        assert_eq!(
            slot_target(pin(), false, true),
            SlotTarget::Pinned("vault".into())
        );
    }

    #[test]
    fn non_stale_pin_routes_to_open_so_failures_stay_a_no_op() {
        // A saved-but-unrestorable workspace is Pinned, not Stale: slot_open calls ipc_open and
        // only logs its error, never opening the picker.
        assert!(matches!(
            slot_target(Some("broken".into()), false, true),
            SlotTarget::Pinned(_)
        ));
    }

    #[test]
    fn pending_pin_truth_table() {
        use PinEvent::{Completed, OpenOverlay, OverlayClosed, SlotOpen};
        // (events applied in order from no pending pin, pins made, pending pin at the end)
        let rows: &[(&[PinEvent], &[u8], Option<u8>)] = &[
            // (a) unpinned slot: pending, and the plain picker open (or refocus) keeps it.
            (
                &[SlotOpen(3), OpenOverlay { keeps_pin: true }],
                &[],
                Some(3),
            ),
            (
                &[
                    SlotOpen(3),
                    OpenOverlay { keeps_pin: true },
                    OpenOverlay { keeps_pin: true },
                ],
                &[],
                Some(3),
            ),
            (&[SlotOpen(1), SlotOpen(2)], &[], Some(2)),
            // (b) launcher / settings / rename picker clear it, even when ignored or refocused.
            (&[SlotOpen(3), OpenOverlay { keeps_pin: false }], &[], None),
            (
                &[
                    SlotOpen(3),
                    OpenOverlay { keeps_pin: true },
                    OpenOverlay { keeps_pin: false },
                ],
                &[],
                None,
            ),
            // (c) an overlay close or the tick give-up clears it.
            (
                &[SlotOpen(3), OpenOverlay { keeps_pin: true }, OverlayClosed],
                &[],
                None,
            ),
            (&[OverlayClosed], &[], None),
            // (d) open/new/open-folder pin on success and clear either way.
            (&[SlotOpen(3), Completed { succeeded: true }], &[3], None),
            (
                &[
                    SlotOpen(0),
                    OpenOverlay { keeps_pin: true },
                    Completed { succeeded: true },
                ],
                &[0],
                None,
            ),
            (&[SlotOpen(3), Completed { succeeded: false }], &[], None),
            (&[Completed { succeeded: true }], &[], None),
            (&[Completed { succeeded: false }], &[], None),
            (
                &[SlotOpen(3), OverlayClosed, Completed { succeeded: true }],
                &[],
                None,
            ),
        ];
        for (events, pins, end) in rows {
            let mut pending = None;
            let mut pinned = Vec::new();
            for &event in *events {
                let (pin, rest) = pin_transition(pending, event);
                pinned.extend(pin);
                pending = rest;
            }
            assert_eq!((pinned.as_slice(), pending), (*pins, *end), "{events:?}");
        }
    }
}
