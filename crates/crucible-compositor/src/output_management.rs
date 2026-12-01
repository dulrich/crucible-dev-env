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

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use smithay::output::{Output, Scale};
use smithay::reexports::wayland_protocols_wlr::output_management::v1::server::{
    zwlr_output_configuration_head_v1::{self as cfg_head, ZwlrOutputConfigurationHeadV1},
    zwlr_output_configuration_v1::{self as cfg, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self as head, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self as manager, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::{self as mode, ZwlrOutputModeV1},
};
use smithay::reexports::wayland_server::protocol::wl_output::Transform as WlTransform;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
    backend::ClientId,
};
use smithay::utils::{Physical, Size, Transform};
use tracing::{info, warn};

use crucible_config::{
    OUTPUT_POSITION_MAX, OUTPUT_POSITION_MIN, OUTPUT_SCALE_STEPS, scale_120_from_f64,
};

use crate::output_layout::{DesiredPositions, MappedOutput, Placement, plan_reflow};

use crate::state::{Backend, CrucibleState};

/// The `zwlr_output_manager_v1` version advertised: the highest the bindings carry.
pub const MANAGER_VERSION: u32 = 4;

// ---- effective settings ----------------------------------------------------------------------

/// One connector's live override, set by a successful `apply`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OutputOverride {
    /// Live origin in logical pixels.
    pub position: Option<(i32, i32)>,
    /// Live scale in 1/120 steps.
    pub scale_120: Option<u32>,
}

/// The live per-connector overrides, by connector name.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OutputOverrides(pub BTreeMap<String, OutputOverride>);

impl OutputOverrides {
    /// Whether no override is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The override that applies to the head named `name`: none unless it is the `primary` of
    /// its connector name in the planned membership ([`crate::output_layout::is_primary`]) — the
    /// second output with a duplicate name gets no override (plan 53), for both fields.
    #[must_use]
    pub fn effective(&self, name: &str, primary: bool) -> OutputOverride {
        if primary {
            self.0.get(name).copied().unwrap_or_default()
        } else {
            OutputOverride::default()
        }
    }

    /// Records an accepted change for `name` (a `None` field keeps the earlier override).
    fn install(&mut self, change: &HeadChange) {
        let entry = self.0.entry(change.name.clone()).or_default();
        if let Some(p) = change.position {
            entry.position = Some(p);
        }
        if let Some(s) = change.scale_120 {
            entry.scale_120 = Some(s);
        }
    }

    /// The live origins by name, overlaid on `desired`.
    fn overlay_positions(&self, desired: &mut DesiredPositions) {
        for (name, o) in &self.0 {
            if let Some(p) = o.position {
                desired.insert(name.clone(), p);
            }
        }
    }
}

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

/// A scale from 1/120 steps, `Integer(1)` at exactly 1 (the default output state). The one
/// conversion from the 1/120 representation (config, overrides) to a Smithay scale.
#[must_use]
pub fn scale_from_120(scale_120: u32) -> Scale {
    if scale_120 == OUTPUT_SCALE_STEPS {
        Scale::Integer(1)
    } else {
        Scale::Fractional(f64::from(scale_120) / f64::from(OUTPUT_SCALE_STEPS))
    }
}

/// Whether `(x, y)` lies in the config's accepted position range.
fn position_in_range((x, y): (i32, i32)) -> bool {
    let range = OUTPUT_POSITION_MIN..=OUTPUT_POSITION_MAX;
    range.contains(&x) && range.contains(&y)
}

/// The logical size Smithay's `Space` reports for a mode of `mode` hardware pixels under
/// `transform` and `scale`: transformed, divided by the scale, rounded up.
#[must_use]
pub fn logical_size(mode: (i32, i32), transform: Transform, scale: f64) -> (i32, i32) {
    let size = transform
        .transform_size(Size::<i32, Physical>::from(mode))
        .to_f64()
        .to_logical(scale)
        .to_i32_ceil::<i32>();
    (size.w, size.h)
}

/// The logical size of `output` at `scale` (`(0, 0)` without a mode).
fn output_logical_size(output: &Output, scale: f64) -> (i32, i32) {
    output.current_mode().map_or((0, 0), |mode| {
        logical_size(
            (mode.size.w, mode.size.h),
            output.current_transform(),
            scale,
        )
    })
}

impl<B: Backend + 'static> CrucibleState<B> {
    /// The effective scale of `output`: its live override when it is the primary of its
    /// connector name in the membership it is planned in (the mapped outputs plus `output`
    /// itself, so a pre-map output being adopted counts), else its configured scale, else 1.
    #[must_use]
    pub fn effective_output_scale(&self, output: &Output) -> Scale {
        let name = output.name();
        // Rank the mapped outputs first, so a pre-map output gets a later (higher) head id.
        let members: Vec<(String, u64)> = self
            .space
            .outputs()
            .map(|o| (o.name(), output_head_id(o)))
            .collect();
        let rank = output_head_id(output);
        let primary = crate::output_layout::is_primary(
            &name,
            rank,
            members.iter().map(|(n, r)| (n.as_str(), *r)),
        );
        match self
            .output_management
            .overrides
            .effective(&name, primary)
            .scale_120
        {
            Some(s) => scale_from_120(s),
            None => crate::config::configured_scale(&self.config, &name),
        }
    }

    /// The desired origin of each connector by name (live overrides over config positions): the
    /// planner's only position feed. The planner applies the duplicate-name rule per member.
    #[must_use]
    pub fn desired_output_positions(&self) -> DesiredPositions {
        let mut desired: DesiredPositions = self
            .config
            .outputs
            .iter()
            .filter_map(|(name, output)| Some((name.clone(), output.position?)))
            .collect();
        self.output_management
            .overrides
            .overlay_positions(&mut desired);
        desired
    }

    /// Plans `outputs` (in the order given) with the one placement engine over the effective
    /// projection, each sized at `scale_of(output)`. An output the plan leaves unplaced keeps its
    /// current origin. Shared by the geometry reconcile and the `winit` backend.
    pub(crate) fn plan_output_layout(
        &self,
        outputs: &[Output],
        scale_of: impl Fn(&Output) -> f64,
    ) -> Vec<(Output, (i32, i32))> {
        let members: Vec<MappedOutput<u64>> = outputs
            .iter()
            .map(|o| {
                let (width, height) = output_logical_size(o, scale_of(o));
                let at = o.current_location();
                MappedOutput {
                    key: output_head_id(o),
                    rank: output_head_id(o),
                    name: o.name(),
                    width,
                    height,
                    position: (at.x, at.y),
                }
            })
            .collect();
        let plan = crate::output_layout::plan_reflow(&members, &self.desired_output_positions());
        outputs
            .iter()
            .zip(&members)
            .map(|(o, m)| {
                let at = plan
                    .positions
                    .iter()
                    .find(|p| p.key == m.key)
                    .map_or(m.position, |p| p.position);
                (o.clone(), at)
            })
            .collect()
    }
}

// ---- pure head state and decision -------------------------------------------------------------

/// One advertised mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModeInfo {
    /// Width in hardware pixels.
    pub width: i32,
    /// Height in hardware pixels.
    pub height: i32,
    /// Refresh in mHz (0: unknown, not sent).
    pub refresh: i32,
    /// The backend's preferred mode.
    pub preferred: bool,
}

/// Everything a head advertises, as plain data.
#[derive(Clone, Debug, PartialEq)]
pub struct HeadState {
    /// The output's stable id (see [`output_head_id`]).
    pub id: u64,
    /// The `wl_output` name.
    pub name: String,
    /// The `wl_output` description.
    pub description: String,
    /// Manufacturer, when known.
    pub make: Option<String>,
    /// Model, when known.
    pub model: Option<String>,
    /// Serial number, when known.
    pub serial_number: Option<String>,
    /// Physical size in mm, for a physical output only.
    pub physical_size: Option<(i32, i32)>,
    /// The mode list.
    pub modes: Vec<ModeInfo>,
    /// Index of the current mode in `modes`.
    pub current_mode: Option<usize>,
    /// Origin in logical pixels.
    pub position: (i32, i32),
    /// The output transform.
    pub transform: Transform,
    /// The fractional scale.
    pub scale: f64,
}

impl HeadState {
    /// The current mode's hardware size, `(0, 0)` without one.
    fn mode_size(&self) -> (i32, i32) {
        self.current_mode
            .and_then(|i| self.modes.get(i))
            .map_or((0, 0), |m| (m.width, m.height))
    }
}

/// A requested mode for one head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeRequest {
    /// One of the head's advertised modes, by index.
    Listed(usize),
    /// A custom mode: hardware size and refresh in mHz (0: unspecified).
    Custom {
        /// Width.
        width: i32,
        /// Height.
        height: i32,
        /// Refresh in mHz, 0 for any.
        refresh: i32,
    },
}

/// The protocol error a configuration-head setter raises.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetError {
    /// The property was set twice (also: both a mode and a custom mode).
    AlreadySet,
    /// The mode belongs to another head.
    InvalidMode,
    /// The custom mode is not positive.
    InvalidCustomMode,
    /// The transform is outside the enum.
    InvalidTransform,
    /// The scale is negative or zero.
    InvalidScale,
    /// The adaptive-sync state is outside the enum.
    InvalidAdaptiveSync,
}

impl From<SetError> for cfg_head::Error {
    fn from(e: SetError) -> Self {
        match e {
            SetError::AlreadySet => Self::AlreadySet,
            SetError::InvalidMode => Self::InvalidMode,
            SetError::InvalidCustomMode => Self::InvalidCustomMode,
            SetError::InvalidTransform => Self::InvalidTransform,
            SetError::InvalidScale => Self::InvalidScale,
            SetError::InvalidAdaptiveSync => Self::InvalidAdaptiveSyncState,
        }
    }
}

/// The properties a client set on one enabled head (`zwlr_output_configuration_head_v1`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HeadRequest {
    /// The head this configures.
    pub head: u64,
    /// A requested mode.
    pub mode: Option<ModeRequest>,
    /// A requested origin.
    pub position: Option<(i32, i32)>,
    /// A requested transform.
    pub transform: Option<Transform>,
    /// A requested scale.
    pub scale: Option<f64>,
    /// A requested adaptive-sync state.
    pub adaptive_sync: Option<bool>,
}

impl HeadRequest {
    /// `set_mode` with a mode of head `mode_head` at `index`.
    ///
    /// # Errors
    /// [`SetError`] per the XML.
    pub fn set_mode(&mut self, mode_head: u64, index: usize) -> Result<(), SetError> {
        if self.mode.is_some() {
            return Err(SetError::AlreadySet);
        }
        if mode_head != self.head {
            return Err(SetError::InvalidMode);
        }
        self.mode = Some(ModeRequest::Listed(index));
        Ok(())
    }

    /// `set_custom_mode`.
    ///
    /// # Errors
    /// [`SetError`] per the XML.
    pub fn set_custom_mode(
        &mut self,
        width: i32,
        height: i32,
        refresh: i32,
    ) -> Result<(), SetError> {
        if self.mode.is_some() {
            return Err(SetError::AlreadySet);
        }
        if width <= 0 || height <= 0 || refresh < 0 {
            return Err(SetError::InvalidCustomMode);
        }
        self.mode = Some(ModeRequest::Custom {
            width,
            height,
            refresh,
        });
        Ok(())
    }

    /// `set_position`.
    ///
    /// # Errors
    /// [`SetError::AlreadySet`].
    pub fn set_position(&mut self, x: i32, y: i32) -> Result<(), SetError> {
        if self.position.is_some() {
            return Err(SetError::AlreadySet);
        }
        self.position = Some((x, y));
        Ok(())
    }

    /// `set_transform` (`None`: outside the enum).
    ///
    /// # Errors
    /// [`SetError`] per the XML.
    pub fn set_transform(&mut self, transform: Option<Transform>) -> Result<(), SetError> {
        if self.transform.is_some() {
            return Err(SetError::AlreadySet);
        }
        self.transform = Some(transform.ok_or(SetError::InvalidTransform)?);
        Ok(())
    }

    /// `set_scale`.
    ///
    /// # Errors
    /// [`SetError`] per the XML.
    pub fn set_scale(&mut self, scale: f64) -> Result<(), SetError> {
        if self.scale.is_some() {
            return Err(SetError::AlreadySet);
        }
        if !scale.is_finite() || scale <= 0.0 {
            return Err(SetError::InvalidScale);
        }
        self.scale = Some(scale);
        Ok(())
    }

    /// `set_adaptive_sync` (`None`: outside the enum).
    ///
    /// # Errors
    /// [`SetError`] per the XML.
    pub fn set_adaptive_sync(&mut self, enabled: Option<bool>) -> Result<(), SetError> {
        if self.adaptive_sync.is_some() {
            return Err(SetError::AlreadySet);
        }
        self.adaptive_sync = Some(enabled.ok_or(SetError::InvalidAdaptiveSync)?);
        Ok(())
    }
}

/// What a configuration asks of one head.
#[derive(Clone, Debug, PartialEq)]
pub enum Requested {
    /// `disable_head`.
    Disable(u64),
    /// `enable_head` plus its setters.
    Enable(HeadRequest),
}

impl Requested {
    fn head(&self) -> u64 {
        match self {
            Self::Disable(id) => *id,
            Self::Enable(r) => r.head,
        }
    }
}

/// One head's accepted change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadChange {
    /// The connector name (the override key).
    pub name: String,
    /// A new origin.
    pub position: Option<(i32, i32)>,
    /// A new scale in 1/120 steps.
    pub scale_120: Option<u32>,
}

/// The decision for one `test`/`apply`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The serial is stale or a configured head is gone.
    Cancelled,
    /// A current head was left out (the `unconfigured_head` protocol error).
    UnconfiguredHead,
    /// Rejected; nothing changes.
    Failed(&'static str),
    /// Accepted; the changes to apply (empty: nothing changes).
    Succeeded(Vec<HeadChange>),
}

/// The planner's view of `current` with each head sized at `scale_of(head)`, keyed (and ranked)
/// by head id.
fn plan_members(
    current: &[HeadState],
    scale_of: impl Fn(&HeadState) -> f64,
) -> Vec<MappedOutput<u64>> {
    current
        .iter()
        .map(|h| {
            let (width, height) = logical_size(h.mode_size(), h.transform, scale_of(h));
            MappedOutput {
                key: h.id,
                rank: h.id,
                name: h.name.clone(),
                width,
                height,
                position: h.position,
            }
        })
        .collect()
}

/// Decides a configuration created at `serial` against the `current` heads (advertised at
/// `current_serial`) and the effective projection `desired` (config positions under the live
/// overrides). Shared by `test` and `apply`; it mutates nothing.
#[must_use]
pub fn decide(
    current_serial: u32,
    current: &[HeadState],
    desired: &DesiredPositions,
    serial: u32,
    requests: &[Requested],
) -> Outcome {
    decide_layout(current_serial, current, desired, serial, requests).0
}

/// [`decide`] plus, for a `Succeeded` with changes, the layout it describes: the planner's
/// candidate placement, which apply reproduces by installing the changes as overrides and running
/// the same planner over the same projection.
#[must_use]
pub(crate) fn decide_layout(
    current_serial: u32,
    current: &[HeadState],
    desired: &DesiredPositions,
    serial: u32,
    requests: &[Requested],
) -> (Outcome, Vec<Placement<u64>>) {
    let fail = |o| (o, Vec::new());
    if serial != current_serial
        || requests
            .iter()
            .any(|r| !current.iter().any(|h| h.id == r.head()))
    {
        return fail(Outcome::Cancelled);
    }
    // Validate the unsupported properties and drop every setter that repeats the current value.
    let mut changes = Vec::new();
    for h in current {
        let Some(req) = requests.iter().find(|r| r.head() == h.id) else {
            return fail(Outcome::UnconfiguredHead);
        };
        let Requested::Enable(r) = req else {
            return fail(Outcome::Failed("disabling an output is not supported"));
        };
        let mode = h.current_mode.and_then(|i| h.modes.get(i));
        match r.mode {
            Some(ModeRequest::Listed(i)) if Some(i) != h.current_mode => {
                if h.modes.get(i) != mode {
                    return fail(Outcome::Failed("changing the mode is not supported"));
                }
            }
            Some(ModeRequest::Custom {
                width,
                height,
                refresh,
            }) => {
                let same = mode.is_some_and(|m| {
                    m.width == width && m.height == height && (refresh == 0 || refresh == m.refresh)
                });
                if !same {
                    return fail(Outcome::Failed("changing the mode is not supported"));
                }
            }
            _ => {}
        }
        if r.transform.is_some_and(|t| t != h.transform) {
            return fail(Outcome::Failed("changing the transform is not supported"));
        }
        if r.adaptive_sync == Some(true) {
            return fail(Outcome::Failed("adaptive sync is not supported"));
        }
        let position = r.position.filter(|&p| p != h.position);
        if position.is_some_and(|p| !position_in_range(p)) {
            return fail(Outcome::Failed("position out of range"));
        }
        let current_120 = scale_120_from_f64(h.scale);
        let scale_120 = match r.scale {
            Some(s) => match scale_120_from_f64(s) {
                Some(q) if Some(q) == current_120 => None,
                Some(q) => Some(q),
                None => return fail(Outcome::Failed("scale out of range")),
            },
            None => None,
        };
        if position.is_some() || scale_120.is_some() {
            changes.push(HeadChange {
                name: h.name.clone(),
                position,
                scale_120,
            });
        }
    }
    // No effective change left: unchanged, before any planner check (a standing fallback never
    // fails it).
    if changes.is_empty() {
        return (Outcome::Succeeded(changes), Vec::new());
    }
    let duplicated = |name: &str| current.iter().filter(|o| o.name == name).count() > 1;
    let moves = changes.iter().any(|c| c.position.is_some());
    if changes.iter().any(|c| duplicated(&c.name))
        || (moves && current.iter().any(|h| duplicated(&h.name)))
    {
        return fail(Outcome::Failed("duplicate output name"));
    }
    // The candidate: the effective projection with the changed positions overlaid, each head
    // sized at its candidate scale, through the one planner.
    let mut candidate_desired = desired.clone();
    for c in &changes {
        if let Some(p) = c.position {
            candidate_desired.insert(c.name.clone(), p);
        }
    }
    let change_of = |h: &HeadState| changes.iter().find(|c| c.name == h.name);
    let candidate = plan_reflow(
        &plan_members(current, |h| {
            change_of(h)
                .and_then(|c| c.scale_120)
                .map_or(h.scale, |q| f64::from(q) / f64::from(OUTPUT_SCALE_STEPS))
        }),
        &candidate_desired,
    );
    let baseline = plan_reflow(&plan_members(current, |h| h.scale), desired);
    if candidate
        .fallbacks
        .iter()
        .any(|n| !baseline.fallbacks.contains(n))
        || candidate
            .skipped
            .iter()
            .any(|k| !baseline.skipped.contains(k))
    {
        return fail(Outcome::Failed("outputs would overlap"));
    }
    let placed = |h: &HeadState| {
        candidate
            .positions
            .iter()
            .find(|p| p.key == h.id)
            .map_or(h.position, |p| p.position)
    };
    for h in current {
        if change_of(h)
            .and_then(|c| c.position)
            .is_some_and(|p| p != placed(h))
        {
            return fail(Outcome::Failed("outputs would overlap"));
        }
        let at = placed(h);
        if at != h.position && !position_in_range(at) {
            return fail(Outcome::Failed("position out of range"));
        }
    }
    // A live move pins every head at its candidate origin ("a live move pins every output's
    // position"); apply then reproduces exactly the candidate.
    if moves {
        for h in current {
            let position = Some(placed(h));
            match changes.iter_mut().find(|c| c.name == h.name) {
                Some(c) => c.position = position,
                None => changes.push(HeadChange {
                    name: h.name.clone(),
                    position,
                    scale_120: None,
                }),
            }
        }
    }
    let layout = current
        .iter()
        .map(|h| Placement {
            key: h.id,
            position: placed(h),
        })
        .collect();
    (Outcome::Succeeded(changes), layout)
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
                .filter(|h| sent(h.id).is_none())
                .cloned()
                .collect(),
            changed: current
                .heads
                .iter()
                .filter_map(|h| {
                    sent(h.id)
                        .filter(|o| *o != h)
                        .map(|o| (o.clone(), h.clone()))
                })
                .collect(),
            serial: current.serial,
        })
    }

    /// The state after sending `current`.
    #[must_use]
    pub fn of(current: &SnapshotTracker) -> Self {
        Self {
            serial: current.serial,
            heads: current.heads.clone(),
        }
    }
}

/// `wl_output.transform` to Smithay's, `None` outside the enum.
fn transform_from_wl(t: WEnum<WlTransform>) -> Option<Transform> {
    Some(match t {
        WEnum::Value(WlTransform::Normal) => Transform::Normal,
        WEnum::Value(WlTransform::_90) => Transform::_90,
        WEnum::Value(WlTransform::_180) => Transform::_180,
        WEnum::Value(WlTransform::_270) => Transform::_270,
        WEnum::Value(WlTransform::Flipped) => Transform::Flipped,
        WEnum::Value(WlTransform::Flipped90) => Transform::Flipped90,
        WEnum::Value(WlTransform::Flipped180) => Transform::Flipped180,
        WEnum::Value(WlTransform::Flipped270) => Transform::Flipped270,
        _ => return None,
    })
}

// ---- snapshot from Smithay outputs -------------------------------------------------------------

/// A stable per-output id stored in the output's user data.
#[derive(Debug)]
struct HeadId(u64);

/// The stable id of `output` (assigned on first use; also the planner's duplicate-name rank).
pub(crate) fn output_head_id(output: &Output) -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    output
        .user_data()
        .insert_if_missing_threadsafe(|| HeadId(NEXT.fetch_add(1, Ordering::Relaxed)));
    output.user_data().get::<HeadId>().map_or(0, |h| h.0)
}

/// A known identity string, `None` for empty or `Unknown`.
fn known(s: String) -> Option<String> {
    (!s.is_empty() && s != "Unknown").then_some(s)
}

/// The advertised state of `output`.
fn head_state(output: &Output) -> HeadState {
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

// ---- protocol state ----------------------------------------------------------------------------

/// One client's head object and its mode objects.
#[derive(Debug)]
struct ClientHead {
    id: u64,
    head: ZwlrOutputHeadV1,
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
pub struct HeadData(u64);

/// Mode user data: the head id and the mode's index.
#[derive(Debug)]
pub struct ModeData {
    head: u64,
    index: usize,
}

/// A configuration in progress.
#[derive(Debug)]
pub struct PendingConfig {
    serial: u32,
    used: bool,
    heads: Vec<PendingHead>,
}

/// One configured head.
#[derive(Debug)]
enum PendingHead {
    Disable(u64),
    Enable(Arc<Mutex<HeadRequest>>),
}

impl PendingHead {
    fn head(&self) -> u64 {
        match self {
            Self::Disable(id) => *id,
            Self::Enable(r) => lock(r).head,
        }
    }
}

/// Configuration user data.
pub type ConfigData = Mutex<PendingConfig>;
/// Configuration-head user data.
pub type ConfigHeadData = Arc<Mutex<HeadRequest>>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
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
fn send_current_mode(ch: &ClientHead, h: &HeadState) {
    if let Some(mode) = h.current_mode.and_then(|i| ch.modes.get(i)) {
        ch.head.current_mode(mode);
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
    let ch = ClientHead {
        id: h.id,
        head,
        modes,
    };
    ch.head.enabled(1);
    send_current_mode(&ch, h);
    ch.head.position(h.position.0, h.position.1);
    ch.head.transform(h.transform.into());
    ch.head.scale(h.scale);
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
                send(&ch.head, v.clone());
            }
        }
    }
    if version >= 4 {
        ch.head.adaptive_sync(head::AdaptiveSyncState::Disabled);
    }
    Some(ch)
}

/// Sends what changed between `old` and `new` on one client head.
fn send_head_delta<B: Backend + 'static>(
    dh: &DisplayHandle,
    ch: &mut ClientHead,
    old: &HeadState,
    new: &HeadState,
) {
    if old.modes != new.modes {
        for mode in ch.modes.drain(..) {
            mode.finished();
        }
        if let Some(client) = ch.head.client() {
            ch.modes = send_modes::<B>(dh, &client, &ch.head, new);
        }
        send_current_mode(ch, new);
    } else if old.current_mode != new.current_mode {
        send_current_mode(ch, new);
    }
    if old.position != new.position {
        ch.head.position(new.position.0, new.position.1);
    }
    if old.transform != new.transform {
        ch.head.transform(new.transform.into());
    }
    if old.scale != new.scale {
        ch.head.scale(new.scale);
    }
}

/// Retires one client head and its modes.
fn finish_head(ch: ClientHead) {
    for mode in ch.modes {
        mode.finished();
    }
    ch.head.finished();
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
            entry.sent = SentState::of(&om.tracker);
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
    fn finish_configuration(&mut self, config: &ZwlrOutputConfigurationV1, apply: bool) {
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
        if let head::Request::Release = request {
            for entry in &mut state.output_management.managers {
                entry.heads.retain(|c| &c.head != resource);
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

impl<B: Backend + 'static> Dispatch<ZwlrOutputConfigurationV1, ConfigData> for CrucibleState<B> {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &ZwlrOutputConfigurationV1,
        request: cfg::Request,
        data: &ConfigData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            cfg::Request::EnableHead { id, head } => {
                let head_id = head.data::<HeadData>().map_or(0, |d| d.0);
                let request = Arc::new(Mutex::new(HeadRequest {
                    head: head_id,
                    ..HeadRequest::default()
                }));
                data_init.init(id, Arc::clone(&request));
                add_head(resource, data, head_id, PendingHead::Enable(request));
            }
            cfg::Request::DisableHead { head } => {
                let head_id = head.data::<HeadData>().map_or(0, |d| d.0);
                add_head(resource, data, head_id, PendingHead::Disable(head_id));
            }
            cfg::Request::Apply => state.finish_configuration(resource, true),
            cfg::Request::Test => state.finish_configuration(resource, false),
            _ => {}
        }
    }
}

/// Records one head of a configuration, raising `already_used` / `already_configured_head`.
fn add_head(config: &ZwlrOutputConfigurationV1, data: &ConfigData, id: u64, head: PendingHead) {
    let mut pending = lock(data);
    if pending.used {
        config.post_error(cfg::Error::AlreadyUsed, "configuration already used");
    } else if pending.heads.iter().any(|p| p.head() == id) {
        config.post_error(cfg::Error::AlreadyConfiguredHead, "head configured twice");
    } else {
        pending.heads.push(head);
    }
}

impl<B: Backend + 'static> Dispatch<ZwlrOutputConfigurationHeadV1, ConfigHeadData>
    for CrucibleState<B>
{
    fn request(
        _state: &mut Self,
        _client: &Client,
        resource: &ZwlrOutputConfigurationHeadV1,
        request: cfg_head::Request,
        data: &ConfigHeadData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let mut r = lock(data);
        let result = match request {
            cfg_head::Request::SetMode { mode } => match mode.data::<ModeData>() {
                Some(m) => r.set_mode(m.head, m.index),
                None => Err(SetError::InvalidMode),
            },
            cfg_head::Request::SetCustomMode {
                width,
                height,
                refresh,
            } => r.set_custom_mode(width, height, refresh),
            cfg_head::Request::SetPosition { x, y } => r.set_position(x, y),
            cfg_head::Request::SetTransform { transform } => {
                r.set_transform(transform_from_wl(transform))
            }
            cfg_head::Request::SetScale { scale } => r.set_scale(scale),
            cfg_head::Request::SetAdaptiveSync { state } => r.set_adaptive_sync(match state {
                WEnum::Value(head::AdaptiveSyncState::Enabled) => Some(true),
                WEnum::Value(head::AdaptiveSyncState::Disabled) => Some(false),
                _ => None,
            }),
            _ => Ok(()),
        };
        if let Err(e) = result {
            resource.post_error(cfg_head::Error::from(e), format!("{e:?}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(width: i32, height: i32) -> ModeInfo {
        ModeInfo {
            width,
            height,
            refresh: 60_000,
            preferred: true,
        }
    }

    fn head(id: u64, name: &str, x: i32) -> HeadState {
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

    fn two() -> Vec<HeadState> {
        vec![head(1, "DP-1", 0), head(2, "DP-3", 1920)]
    }

    fn enable(head: u64) -> HeadRequest {
        HeadRequest {
            head,
            ..HeadRequest::default()
        }
    }

    fn reqs(a: HeadRequest, b: HeadRequest) -> Vec<Requested> {
        vec![Requested::Enable(a), Requested::Enable(b)]
    }

    fn none() -> DesiredPositions {
        DesiredPositions::new()
    }

    fn want(entries: &[(&str, (i32, i32))]) -> DesiredPositions {
        entries
            .iter()
            .map(|(n, p)| ((*n).to_string(), *p))
            .collect()
    }

    fn change(name: &str, position: Option<(i32, i32)>, scale_120: Option<u32>) -> HeadChange {
        HeadChange {
            name: name.into(),
            position,
            scale_120,
        }
    }

    /// What apply does with `changes`, as plain data: install them as overrides over `desired`,
    /// rescale the heads, and run the same planner (topology reflow) over the same projection.
    fn applied(
        heads: &[HeadState],
        desired: &DesiredPositions,
        changes: &[HeadChange],
    ) -> Vec<Placement<u64>> {
        let mut overrides = OutputOverrides::default();
        for c in changes {
            overrides.install(c);
        }
        let mut desired = desired.clone();
        overrides.overlay_positions(&mut desired);
        let plan = plan_reflow(
            &plan_members(heads, |h| {
                overrides
                    .effective(&h.name, true)
                    .scale_120
                    .map_or(h.scale, |q| f64::from(q) / f64::from(OUTPUT_SCALE_STEPS))
            }),
            &desired,
        );
        heads
            .iter()
            .map(|h| Placement {
                key: h.id,
                position: plan
                    .positions
                    .iter()
                    .find(|p| p.key == h.id)
                    .map_or(h.position, |p| p.position),
            })
            .collect()
    }

    /// Decides `requests`, asserts it succeeded with changes and that apply lands exactly on the
    /// layout `succeeded` describes (decide/apply agreement), and returns the changes.
    fn succeeds(
        heads: &[HeadState],
        desired: &DesiredPositions,
        requests: &[Requested],
    ) -> Vec<HeadChange> {
        let (out, layout) = decide_layout(1, heads, desired, 1, requests);
        let Outcome::Succeeded(changes) = out else {
            panic!("expected success, got {out:?}");
        };
        assert!(!changes.is_empty(), "expected a change");
        assert_eq!(
            applied(heads, desired, &changes),
            layout,
            "decide/apply agree"
        );
        changes
    }

    #[test]
    fn a_position_change_is_applied() {
        // DP-3 (a strip output) is re-stripped from DP-1's new right edge and pinned there.
        let mut a = enable(1);
        a.position = Some((-1920, 0));
        assert_eq!(
            succeeds(&two(), &none(), &reqs(a, enable(2))),
            vec![
                change("DP-1", Some((-1920, 0)), None),
                change("DP-3", Some((0, 0)), None),
            ]
        );
    }

    #[test]
    fn a_live_move_pins_every_head_at_its_candidate() {
        // DP-3 is a strip output at 0 (its echoed setter is dropped); DP-1 moves to 3840 and the
        // strip restarts at its right edge. Both are pinned where the planner put them.
        let heads = vec![head(1, "DP-1", 1920), head(2, "DP-3", 0)];
        let mut a = enable(1);
        a.position = Some((3840, 0));
        let mut b = enable(2);
        b.position = Some((0, 0));
        assert_eq!(
            succeeds(&heads, &none(), &reqs(a, b)),
            vec![
                change("DP-1", Some((3840, 0)), None),
                change("DP-3", Some((5760, 0)), None),
            ]
        );
    }

    #[test]
    fn a_scale_only_change_keeps_a_configured_nonzero_origin() {
        // The agreement fixture: one output configured at (100, 50), no live override.
        let mut h = head(1, "DP-1", 100);
        h.position = (100, 50);
        let desired = want(&[("DP-1", (100, 50))]);
        let mut a = enable(1);
        a.scale = Some(2.0);
        let reqs = [Requested::Enable(a)];
        assert_eq!(
            succeeds(std::slice::from_ref(&h), &desired, &reqs),
            vec![change("DP-1", None, Some(240))]
        );
        let (_, layout) = decide_layout(1, std::slice::from_ref(&h), &desired, 1, &reqs);
        assert_eq!(layout[0].position, (100, 50));
    }

    #[test]
    fn echoed_position_setters_do_not_change_a_scale_outcome() {
        // Two adjacent strip outputs; DP-1 rescales so DP-3 re-strips. Echoing both current
        // origins gives the same outcome as sending no position at all.
        let mut a = enable(1);
        a.scale = Some(2.0);
        let plain = succeeds(&two(), &none(), &reqs(a.clone(), enable(2)));
        a.position = Some((0, 0));
        let mut b = enable(2);
        b.position = Some((1920, 0));
        assert_eq!(succeeds(&two(), &none(), &reqs(a, b)), plain);
        assert_eq!(plain, vec![change("DP-1", None, Some(240))]);
    }

    #[test]
    fn duplicate_names_scale_elsewhere_but_never_move() {
        // Heads 1 and 2 share DP-1, both configured; 3 is unrelated.
        let heads = vec![
            head(1, "DP-1", 0),
            head(2, "DP-1", 1920),
            head(3, "DP-3", 3840),
        ];
        let desired = want(&[("DP-1", (0, 0))]);
        let three = |r3: HeadRequest| {
            vec![
                Requested::Enable(enable(1)),
                Requested::Enable(enable(2)),
                Requested::Enable(r3),
            ]
        };
        let mut c = enable(3);
        c.scale = Some(2.0);
        assert_eq!(
            succeeds(&heads, &desired, &three(c)),
            vec![change("DP-3", None, Some(240))]
        );
        let mut c = enable(3);
        c.position = Some((9000, 0));
        assert_eq!(
            decide(1, &heads, &desired, 1, &three(c)),
            Outcome::Failed("duplicate output name")
        );
        // E1: decide and topology reflow pick the same primary for the same membership.
        let mut c = enable(3);
        c.scale = Some(2.0);
        let (_, layout) = decide_layout(1, &heads, &desired, 1, &three(c));
        let reflow = plan_reflow(&plan_members(&heads, |h| h.scale), &desired);
        let at =
            |ps: &[Placement<u64>], key: u64| ps.iter().find(|p| p.key == key).map(|p| p.position);
        for key in [1, 2] {
            assert_eq!(at(&layout, key), at(&reflow.positions, key), "head {key}");
        }
        assert_eq!(
            at(&layout, 1),
            Some((0, 0)),
            "the lower head id is the primary"
        );
        assert!(reflow.fallbacks.is_empty());
    }

    #[test]
    fn a_pre_map_duplicate_gets_no_override() {
        // Adoption computes the scale before the output enters the Space: DP-1 (head 1) is mapped
        // with a live override; a second DP-1 (head 2) being adopted is not its primary.
        let mut overrides = OutputOverrides::default();
        overrides.install(&change("DP-1", Some((10, 0)), Some(240)));
        let mapped = [("DP-1", 1)];
        let primary = |rank| crate::output_layout::is_primary("DP-1", rank, mapped.into_iter());
        assert_eq!(
            overrides.effective("DP-1", primary(2)),
            OutputOverride::default()
        );
        assert_eq!(overrides.effective("DP-1", primary(1)).scale_120, Some(240));
        // Once the primary is gone the survivor is the primary of the planned membership.
        assert!(crate::output_layout::is_primary(
            "DP-1",
            2,
            std::iter::empty()
        ));
    }

    #[test]
    fn a_changed_origin_out_of_range_fails() {
        // Moving DP-1 to x=65536 would re-strip DP-3 to 67456.
        let mut a = enable(1);
        a.position = Some((OUTPUT_POSITION_MAX, 0));
        assert_eq!(
            decide(1, &two(), &none(), 1, &reqs(a, enable(2))),
            Outcome::Failed("position out of range")
        );
        // A scale-only change that pushes a strip output past 65536 fails too.
        let heads = vec![head(1, "DP-1", 63_000), head(2, "DP-3", 64_920)];
        let desired = want(&[("DP-1", (63_000, 0))]);
        let mut a = enable(1);
        a.scale = Some(0.5);
        assert_eq!(
            decide(1, &heads, &desired, 1, &reqs(a, enable(2))),
            Outcome::Failed("position out of range")
        );
    }

    #[test]
    fn a_standing_config_fallback_does_not_fail_an_unrelated_change() {
        // DP-1 and DP-3 are configured to overlap: DP-3 already fell back to the strip.
        let heads = vec![head(1, "DP-1", 0), head(2, "DP-3", 1920)];
        let desired = want(&[("DP-1", (0, 0)), ("DP-3", (100, 0))]);
        let mut a = enable(1);
        a.scale = Some(1.0);
        let mut b = enable(2);
        b.scale = Some(1.5);
        assert_eq!(
            succeeds(&heads, &desired, &reqs(a, b)),
            vec![change("DP-3", None, Some(180))]
        );
    }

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
    fn a_scale_change_is_applied_quantized() {
        let mut b = enable(2);
        b.scale = Some(1.25);
        let mut a = enable(1);
        a.scale = Some(1.0);
        let out = decide(1, &two(), &none(), 1, &reqs(a, b));
        assert_eq!(
            out,
            Outcome::Succeeded(vec![HeadChange {
                name: "DP-3".into(),
                position: None,
                scale_120: Some(150),
            }])
        );
    }

    #[test]
    fn unchanged_setters_are_not_changes() {
        let mut a = enable(1);
        a.position = Some((0, 0));
        a.scale = Some(1.0);
        a.transform = Some(Transform::Normal);
        a.mode = Some(ModeRequest::Listed(0));
        a.adaptive_sync = Some(false);
        let mut b = enable(2);
        b.mode = Some(ModeRequest::Custom {
            width: 1920,
            height: 1080,
            refresh: 0,
        });
        assert_eq!(
            decide(1, &two(), &none(), 1, &reqs(a, b)),
            Outcome::Succeeded(vec![])
        );
    }

    #[test]
    fn a_stale_serial_or_gone_head_is_cancelled() {
        assert_eq!(
            decide(2, &two(), &none(), 1, &reqs(enable(1), enable(2))),
            Outcome::Cancelled
        );
        assert_eq!(
            decide(2, &two(), &none(), 2, &reqs(enable(1), enable(9))),
            Outcome::Cancelled
        );
    }

    #[test]
    fn an_omitted_head_is_unconfigured() {
        assert_eq!(
            decide(1, &two(), &none(), 1, &[Requested::Enable(enable(1))]),
            Outcome::UnconfiguredHead
        );
    }

    #[test]
    fn out_of_range_values_fail() {
        let mut a = enable(1);
        a.position = Some((OUTPUT_POSITION_MAX + 1, 0));
        assert!(matches!(
            decide(1, &two(), &none(), 1, &reqs(a, enable(2))),
            Outcome::Failed(_)
        ));
        let mut a = enable(1);
        a.scale = Some(crucible_config::OUTPUT_SCALE_MAX + 1.0);
        assert!(matches!(
            decide(1, &two(), &none(), 1, &reqs(a, enable(2))),
            Outcome::Failed(_)
        ));
    }

    #[test]
    fn overlap_with_a_positioned_output_fails() {
        // DP-3 is configured at 1920; DP-1 moving onto it would push DP-3 (later by name) off its
        // slot: a new fallback.
        let desired = want(&[("DP-3", (1920, 0))]);
        let mut a = enable(1);
        a.position = Some((100, 0));
        assert_eq!(
            decide(1, &two(), &desired, 1, &reqs(a, enable(2))),
            Outcome::Failed("outputs would overlap")
        );
        // A move onto a positioned output that wins by name is not honoured either.
        let mut b = enable(2);
        b.position = Some((100, 0));
        let desired = want(&[("DP-1", (0, 0))]);
        assert_eq!(
            decide(1, &two(), &desired, 1, &reqs(enable(1), b)),
            Outcome::Failed("outputs would overlap")
        );
    }

    #[test]
    fn a_scale_only_change_re_strips_its_neighbour() {
        // Scaling DP-1 down (larger logical size) used to be refused as an overlap with DP-3; the
        // planner re-strips DP-3 to DP-1's new right edge, the same layout apply produces.
        let mut a = enable(1);
        a.scale = Some(0.5);
        assert_eq!(
            succeeds(&two(), &none(), &reqs(a.clone(), enable(2))),
            vec![change("DP-1", None, Some(60))]
        );
        let (_, layout) = decide_layout(1, &two(), &none(), 1, &reqs(a, enable(2)));
        assert_eq!(layout[1].position, (3840, 0));
    }

    #[test]
    fn mode_transform_sync_and_disable_changes_fail() {
        let mut a = enable(1);
        a.mode = Some(ModeRequest::Listed(1));
        assert!(matches!(
            decide(1, &two(), &none(), 1, &reqs(a, enable(2))),
            Outcome::Failed(_)
        ));
        let mut a = enable(1);
        a.mode = Some(ModeRequest::Custom {
            width: 800,
            height: 600,
            refresh: 0,
        });
        assert!(matches!(
            decide(1, &two(), &none(), 1, &reqs(a, enable(2))),
            Outcome::Failed(_)
        ));
        let mut a = enable(1);
        a.transform = Some(Transform::_90);
        assert!(matches!(
            decide(1, &two(), &none(), 1, &reqs(a, enable(2))),
            Outcome::Failed(_)
        ));
        let mut a = enable(1);
        a.adaptive_sync = Some(true);
        assert!(matches!(
            decide(1, &two(), &none(), 1, &reqs(a, enable(2))),
            Outcome::Failed(_)
        ));
        let reqs = vec![Requested::Disable(1), Requested::Enable(enable(2))];
        assert!(matches!(
            decide(1, &two(), &none(), 1, &reqs),
            Outcome::Failed(_)
        ));
    }

    #[test]
    fn duplicate_names_get_no_override() {
        let mut heads = two();
        heads[1].name = "DP-1".into();
        let mut b = enable(2);
        b.position = Some((1920, 1080));
        assert!(matches!(
            decide(1, &heads, &none(), 1, &reqs(enable(1), b)),
            Outcome::Failed(_)
        ));
    }

    #[test]
    fn setters_raise_the_xml_errors() {
        let mut r = enable(1);
        assert_eq!(r.set_mode(2, 0), Err(SetError::InvalidMode));
        assert_eq!(r.set_mode(1, 0), Ok(()));
        assert_eq!(r.set_custom_mode(10, 10, 0), Err(SetError::AlreadySet));
        assert_eq!(r.set_position(1, 2), Ok(()));
        assert_eq!(r.set_position(1, 2), Err(SetError::AlreadySet));
        assert_eq!(r.set_scale(0.0), Err(SetError::InvalidScale));
        assert_eq!(r.set_transform(None), Err(SetError::InvalidTransform));
        assert_eq!(
            r.set_adaptive_sync(None),
            Err(SetError::InvalidAdaptiveSync)
        );
        let mut r = enable(1);
        assert_eq!(
            r.set_custom_mode(0, 10, 0),
            Err(SetError::InvalidCustomMode)
        );
    }

    #[test]
    fn lifecycle_snapshot_hotplug_mode_replacement_and_requests() {
        let mut t = SnapshotTracker::default();
        // Initial snapshot: the first done serial.
        assert!(t.update(vec![head(1, "DP-1", 0)]).is_some());
        assert_eq!(t.serial, 1);
        assert!(t.update(vec![head(1, "DP-1", 0)]).is_none());
        assert_eq!(t.serial, 1);
        // Hotplug bumps the serial; a configuration made before it is cancelled.
        assert!(t.update(two()).is_some());
        assert_eq!(t.serial, 2);
        assert_eq!(
            decide(t.serial, &t.heads, &none(), 1, &reqs(enable(1), enable(2))),
            Outcome::Cancelled
        );
        // A mode replacement bumps it again.
        let mut heads = two();
        heads[0].modes = vec![mode(2560, 1440)];
        let old = t.update(heads).expect("changed");
        assert_eq!(t.serial, 3);
        assert_ne!(old[0].modes, t.heads[0].modes);
        // At the current serial (DP-3 configured at 1920): invalid (overlap) and unsupported
        // (transform) fail; valid applies.
        let desired = want(&[("DP-3", (1920, 0))]);
        let mut a = enable(1);
        a.position = Some((10, 0));
        assert!(matches!(
            decide(3, &t.heads, &desired, 3, &reqs(a, enable(2))),
            Outcome::Failed(_)
        ));
        let mut a = enable(1);
        a.transform = Some(Transform::Flipped180);
        assert!(matches!(
            decide(3, &t.heads, &desired, 3, &reqs(a, enable(2))),
            Outcome::Failed(_)
        ));
        let mut b = enable(2);
        b.position = Some((2560, 0));
        assert!(
            matches!(decide(3, &t.heads, &desired, 3, &reqs(enable(1), b)), Outcome::Succeeded(c) if c.len() == 2)
        );
    }

    #[test]
    fn logical_size_matches_smithay_rounding() {
        assert_eq!(
            logical_size((1920, 1080), Transform::Normal, 1.25),
            (1536, 864)
        );
        assert_eq!(
            logical_size((1920, 1080), Transform::_90, 1.0),
            (1080, 1920)
        );
        assert_eq!(
            logical_size((1000, 1000), Transform::Normal, 1.5),
            (667, 667)
        );
    }
}
