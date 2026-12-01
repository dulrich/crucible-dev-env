//! The current head state, per-manager sent state and the head id: what is advertised, what each
//! manager has been sent, and the one hook that stamps an output's id.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use smithay::output::Output;

use super::decide::{HeadState, ModeInfo};

/// The modes a backend knows for an output (udev: the DRM connector's), stored in the
/// [`Output`]'s user data at adoption. Without it the current mode is the only one advertised.
#[derive(Debug, Default)]
pub struct OutputModes(pub Mutex<Vec<ModeInfo>>);

/// Records `modes` as `output`'s advertised mode list (replacing an earlier list).
pub fn set_output_modes(output: &Output, modes: Vec<ModeInfo>) {
    output
        .user_data()
        .insert_if_missing_threadsafe(OutputModes::default);
    let Some(slot) = output.user_data().get::<OutputModes>() else {
        return;
    };
    *slot
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = modes;
}

/// The current head state and its serial (bumped on every change).
#[derive(Debug, Default)]
pub struct SnapshotTracker {
    /// The serial of the last `done`.
    pub serial: u32,
    /// The heads as last advertised.
    pub heads: Vec<HeadState>,
}

impl SnapshotTracker {
    /// Records `heads`; on a change bumps the serial and returns the previous state.
    pub fn update(&mut self, heads: Vec<HeadState>) -> Option<Vec<HeadState>> {
        if heads == self.heads {
            return None;
        }
        self.serial = self.serial.wrapping_add(1);
        Some(std::mem::replace(&mut self.heads, heads))
    }
}

/// What one bound manager has been sent: the heads as last advertised to it and its last `done`
/// serial. Kept apart from the current state ([`SnapshotTracker`]), which decisions and binds read.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct SentState {
    /// The serial of the manager's last `done`.
    pub serial: u32,
    /// The heads as last sent to the manager.
    pub heads: Vec<HeadState>,
    /// Heads this client released (`zwlr_output_head_v1.release`): never re-announced to it and
    /// sent no further events. They stay in [`HeadUpdate::finished`] once gone, so the head's
    /// modes (which outlive the release) are retired.
    pub released: Vec<u64>,
}

/// One manager's pending publication: the net delta from what it was sent to the current state.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct HeadUpdate {
    /// Ids of heads it was sent that are gone.
    pub finished: Vec<u64>,
    /// Heads it was never sent.
    pub added: Vec<HeadState>,
    /// `(sent, current)` for heads whose state differs.
    pub changed: Vec<(HeadState, HeadState)>,
    /// The `done` serial to send.
    pub serial: u32,
}

impl SentState {
    /// The update that brings this manager to `current`, `None` when it is up to date. A manager
    /// behind the current serial gets an update (and so a new `done`) even when its head delta
    /// nets to empty, so its configurations never carry a stale serial.
    #[must_use]
    pub fn pending(&self, current: &SnapshotTracker) -> Option<HeadUpdate> {
        if self.serial == current.serial && self.heads == current.heads {
            return None;
        }
        let sent = |id: u64| self.heads.iter().find(|h| h.id == id);
        // A released head is never announced again and gets no delta.
        let live = |h: &&HeadState| !self.released.contains(&h.id);
        Some(HeadUpdate {
            finished: self
                .heads
                .iter()
                .filter(|h| !current.heads.iter().any(|c| c.id == h.id))
                .map(|h| h.id)
                .collect(),
            added: current
                .heads
                .iter()
                .filter(live)
                .filter(|h| sent(h.id).is_none())
                .cloned()
                .collect(),
            changed: current
                .heads
                .iter()
                .filter(live)
                .filter_map(|h| {
                    sent(h.id)
                        .filter(|o| *o != h)
                        .map(|o| (o.clone(), h.clone()))
                })
                .collect(),
            serial: current.serial,
        })
    }

    /// The state of a freshly bound manager sent `current` (nothing released).
    #[must_use]
    pub fn of(current: &SnapshotTracker) -> Self {
        Self {
            serial: current.serial,
            heads: current.heads.clone(),
            released: Vec::new(),
        }
    }

    /// Records that the client released head `id`.
    pub fn release(&mut self, id: u64) {
        if !self.released.contains(&id) {
            self.released.push(id);
        }
    }

    /// The state after sending the pending update for `current`: a released head stays released
    /// while it is current (so it is never re-announced) and is forgotten once gone.
    pub fn advance(&mut self, current: &SnapshotTracker) {
        self.released
            .retain(|id| current.heads.iter().any(|h| h.id == *id));
        self.serial = current.serial;
        self.heads = current.heads.clone();
    }
}

// ---- snapshot from Smithay outputs -------------------------------------------------------------

/// A stable per-output id stored in the output's user data.
#[derive(Debug)]
struct HeadId(u64);

/// The one writer of [`HeadId`]: stamps `output` with the next id, once. Both backends call it
/// right after `Output::new`, before the first [`output_head_id`] read (the effective scale and the
/// connect planner rank by it before the output is mapped). Ids are monotonic in creation order,
/// so the planner's "lower head id is the primary" rule follows creation order.
pub fn assign_head_id(output: &Output) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    output
        .user_data()
        .insert_if_missing_threadsafe(|| HeadId(NEXT.fetch_add(1, Ordering::Relaxed)));
}

/// The stable id of `output` (also the planner's duplicate-name rank).
///
/// # Panics
/// When [`assign_head_id`] never ran for `output`: a backend creating an output must call it.
pub(crate) fn output_head_id(output: &Output) -> u64 {
    output
        .user_data()
        .get::<HeadId>()
        .expect("assign_head_id runs right after Output::new")
        .0
}

/// A known identity string, `None` for empty or `Unknown`.
fn known(s: String) -> Option<String> {
    (!s.is_empty() && s != "Unknown").then_some(s)
}

/// The advertised state of `output`.
pub(super) fn head_state(output: &Output) -> HeadState {
    let props = output.physical_properties();
    let mut modes = output
        .user_data()
        .get::<OutputModes>()
        .map(|m| {
            m.0.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        })
        .unwrap_or_default();
    let current = output.current_mode();
    let current_mode = current.map(|c| {
        modes
            .iter()
            .position(|m| m.width == c.size.w && m.height == c.size.h && m.refresh == c.refresh)
            .unwrap_or_else(|| {
                modes.push(ModeInfo {
                    width: c.size.w,
                    height: c.size.h,
                    refresh: c.refresh,
                    preferred: output.preferred_mode() == Some(c),
                });
                modes.len() - 1
            })
    });
    let location = output.current_location();
    HeadState {
        id: output_head_id(output),
        name: output.name(),
        description: output.description(),
        make: known(props.make),
        model: known(props.model),
        serial_number: known(props.serial_number),
        physical_size: (props.size.w > 0 && props.size.h > 0)
            .then_some((props.size.w, props.size.h)),
        modes,
        current_mode,
        position: (location.x, location.y),
        transform: output.current_transform(),
        scale: output.current_scale().fractional_scale(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output_management::fixtures::*;

    #[test]
    fn publication_coalesces_per_iteration_and_never_leaves_a_stale_serial() {
        let mut t = SnapshotTracker::default();
        let _ = t.update(vec![head(1, "DP-1", 0)]);
        let sent = SentState::of(&t);
        // Several changes in one iteration: one update, the net delta, the last serial.
        let _ = t.update(two());
        let mut moved = two();
        moved[1].position = (2000, 0);
        let _ = t.update(moved.clone());
        let up = sent.pending(&t).expect("an update");
        assert_eq!(up.serial, 3);
        assert_eq!(up.added, vec![moved[1].clone()]);
        assert!(up.finished.is_empty() && up.changed.is_empty());
        assert!(SentState::of(&t).pending(&t).is_none(), "sent: up to date");
        // A bind between two changes in one iteration gets the first state at bind and only the
        // second change at the tail.
        let bound = SentState::of(&t);
        let mut scaled = moved.clone();
        scaled[0].scale = 2.0;
        let _ = t.update(scaled.clone());
        let up = bound.pending(&t).expect("an update");
        assert_eq!(up.changed, vec![(moved[0].clone(), scaled[0].clone())]);
        assert!(up.added.is_empty() && up.finished.is_empty());
        // A delta that nets to empty still carries the new serial.
        let before = SentState::of(&t);
        let _ = t.update(moved.clone());
        let _ = t.update(scaled);
        let up = before.pending(&t).expect("behind the serial");
        assert!(up.added.is_empty() && up.changed.is_empty() && up.finished.is_empty());
        assert_eq!(up.serial, t.serial);
    }

    #[test]
    fn a_released_head_gets_no_events_and_a_fresh_bind_sees_the_current_heads() {
        let mut t = SnapshotTracker::default();
        let _ = t.update(two());
        let mut sent = SentState::of(&t);
        sent.release(2);
        // Both heads move; the released one is not told, the other is.
        let mut moved = two();
        moved[0].position = (5, 0);
        moved[1].position = (2000, 0);
        let _ = t.update(moved.clone());
        let up = sent.pending(&t).expect("an update");
        assert_eq!(up.changed, vec![(two()[0].clone(), moved[0].clone())]);
        assert!(up.added.is_empty() && up.finished.is_empty());
        sent.advance(&t);
        assert!(sent.pending(&t).is_none());
        // It is never re-announced, even though it is current: only a later change of the
        // released head alone still yields a `done` (a new serial), with no head events.
        moved[1].scale = 2.0;
        let _ = t.update(moved);
        let up = sent.pending(&t).expect("behind the serial");
        assert!(up.added.is_empty() && up.changed.is_empty() && up.finished.is_empty());
        assert_eq!(up.serial, t.serial);
        sent.advance(&t);
        assert_eq!(sent.released, vec![2], "still released while current");
        // A fresh bind after the release sees every current head and nothing released.
        let fresh = SentState::of(&t);
        assert!(fresh.released.is_empty());
        assert_eq!(fresh.heads, t.heads);
        assert!(fresh.pending(&t).is_none());
    }
}
