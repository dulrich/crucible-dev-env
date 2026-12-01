//! The pure head state and the `test`/`apply` decision: plain data, unit-tested. `test` and
//! `apply` share [`decide`], which validates fully before anything is mutated. Only an effective
//! change of position and/or scale on enabled heads is accepted; any effective mode, custom-mode,
//! transform, adaptive-sync or enable/disable change fails. Placement is validated by the one
//! planner ([`crate::output_layout`]) apply runs, over the same effective projection.

use smithay::utils::Transform;

use crucible_config::{OUTPUT_SCALE_STEPS, scale_120_from_f64};

use crate::output_layout::{DesiredPositions, MappedOutput, Placement, plan_reflow};

use super::effective::{logical_size, position_in_range};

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
pub(super) fn plan_members(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output_layout::plan_reflow;
    use crate::output_management::effective::OutputOverrides;
    use crate::output_management::fixtures::*;
    use crate::output_management::snapshot::SnapshotTracker;
    use crucible_config::OUTPUT_POSITION_MAX;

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
    fn an_adoption_failure_leaves_no_advertised_head_and_no_gap() {
        // DP-2 is mapped between DP-1 and DP-3, then its deferred adoption fails: the teardown
        // takes it out of the current heads (its head retracts) and the reflow closes its slot.
        let mut t = SnapshotTracker::default();
        let all = vec![
            head(1, "DP-1", 0),
            head(2, "DP-2", 1920),
            head(3, "DP-3", 3840),
        ];
        let _ = t.update(all.clone());
        let sent = crate::output_management::snapshot::SentState::of(&t);
        let survivors = vec![all[0].clone(), all[2].clone()];
        let _ = t.update(survivors.clone());
        let up = sent.pending(&t).expect("an update");
        assert_eq!(up.finished, vec![2], "the failed output's head retracts");
        assert!(t.heads.iter().all(|h| h.id != 2));
        let reflow = plan_reflow(&plan_members(&survivors, |h| h.scale), &none());
        let at = |key: u64| {
            reflow
                .positions
                .iter()
                .find(|p| p.key == key)
                .map(|p| p.position)
        };
        assert_eq!(at(1), Some((0, 0)));
        assert_eq!(at(3), Some((1920, 0)), "no gap where DP-2 was");
    }
}
