//! The `zwlr_output_manager_v1` server (wlr-output-management-unstable-v1, plan 53 WP-2), so
//! `wlr-randr` and `kanshi` can move and rescale outputs live.
//!
//! Three layers:
//! - **Effective settings** ([`OutputOverrides`] plus the `effective_*` methods): each connector's
//!   position and scale come from its live override, else config, else none (position) or 1
//!   (scale). Adoption, reflow and reload read these, never the config directly. Overrides last
//!   for the session, survive replugs, are never written to config, and are cleared by a reload
//!   that changes an `output` block.
//! - **Pure decision** ([`HeadState`], [`HeadRequest`], [`decide`], [`SnapshotTracker`]): plain
//!   data, unit-tested. `test` and `apply` share [`decide`], which validates fully before anything
//!   is mutated. Only an effective change of position and/or scale on enabled heads is accepted;
//!   any effective mode, custom-mode, transform, adaptive-sync or enable/disable change fails.
//!   Placement is validated by the one planner ([`crate::output_layout`]) apply runs, over the
//!   same effective projection.
//! - **Protocol glue** (the `GlobalDispatch`/`Dispatch` impls): per-client head and mode objects,
//!   the per-iteration publication [`CrucibleState::publish_output_heads`] (each manager's
//!   [`SentState`] diffed against the current state), and apply.

mod configuration;
mod decide;
mod effective;
mod protocol;
mod snapshot;

pub use configuration::{ConfigData, ConfigHeadData, PendingConfig};
pub use decide::{
    HeadChange, HeadRequest, HeadState, ModeInfo, ModeRequest, Outcome, Requested, SetError, decide,
};
pub use effective::{OutputOverride, OutputOverrides, logical_size, scale_from_120};
pub use protocol::{HeadData, ModeData, OutputManagement, create_global};
pub(crate) use snapshot::output_head_id;
pub use snapshot::{
    HeadUpdate, OutputModes, SentState, SnapshotTracker, assign_head_id, set_output_modes,
};

/// The `zwlr_output_manager_v1` version advertised: the highest the bindings carry.
pub const MANAGER_VERSION: u32 = 4;

/// Shared fixtures for the submodules' tests.
#[cfg(test)]
mod fixtures {
    use smithay::utils::Transform;

    use super::decide::{HeadChange, HeadRequest, HeadState, ModeInfo, Requested};
    use crate::output_layout::DesiredPositions;

    pub(super) fn mode(width: i32, height: i32) -> ModeInfo {
        ModeInfo {
            width,
            height,
            refresh: 60_000,
            preferred: true,
        }
    }

    pub(super) fn head(id: u64, name: &str, x: i32) -> HeadState {
        HeadState {
            id,
            name: name.into(),
            description: String::new(),
            make: None,
            model: None,
            serial_number: None,
            physical_size: None,
            modes: vec![mode(1920, 1080), mode(1280, 720)],
            current_mode: Some(0),
            position: (x, 0),
            transform: Transform::Normal,
            scale: 1.0,
        }
    }

    pub(super) fn two() -> Vec<HeadState> {
        vec![head(1, "DP-1", 0), head(2, "DP-3", 1920)]
    }

    pub(super) fn enable(head: u64) -> HeadRequest {
        HeadRequest {
            head,
            ..HeadRequest::default()
        }
    }

    pub(super) fn reqs(a: HeadRequest, b: HeadRequest) -> Vec<Requested> {
        vec![Requested::Enable(a), Requested::Enable(b)]
    }

    pub(super) fn none() -> DesiredPositions {
        DesiredPositions::new()
    }

    pub(super) fn want(entries: &[(&str, (i32, i32))]) -> DesiredPositions {
        entries
            .iter()
            .map(|(n, p)| ((*n).to_string(), *p))
            .collect()
    }

    pub(super) fn change(
        name: &str,
        position: Option<(i32, i32)>,
        scale_120: Option<u32>,
    ) -> HeadChange {
        HeadChange {
            name: name.into(),
            position,
            scale_120,
        }
    }
}
