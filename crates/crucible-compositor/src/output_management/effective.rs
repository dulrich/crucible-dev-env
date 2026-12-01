//! Effective settings (plan 53): each connector's position and scale come from its live
//! override, else config, else none (position) or 1 (scale). Adoption, reflow and reload read
//! these, never the config directly. Overrides last for the session, survive replugs, are never
//! written to config, and are cleared by a reload that changes an `output` block.

use std::collections::BTreeMap;

use smithay::output::{Output, Scale};
use smithay::utils::{Physical, Size, Transform};

use crucible_config::{OUTPUT_POSITION_MAX, OUTPUT_POSITION_MIN, OUTPUT_SCALE_STEPS};

use crate::output_layout::{DesiredPositions, MappedOutput};
use crate::state::{Backend, CrucibleState};

use super::decide::HeadChange;
use super::snapshot::output_head_id;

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
    pub(super) fn install(&mut self, change: &HeadChange) {
        let entry = self.0.entry(change.name.clone()).or_default();
        if let Some(p) = change.position {
            entry.position = Some(p);
        }
        if let Some(s) = change.scale_120 {
            entry.scale_120 = Some(s);
        }
    }

    /// The live origins by name, overlaid on `desired`.
    pub(super) fn overlay_positions(&self, desired: &mut DesiredPositions) {
        for (name, o) in &self.0 {
            if let Some(p) = o.position {
                desired.insert(name.clone(), p);
            }
        }
    }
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
pub(super) fn position_in_range((x, y): (i32, i32)) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output_management::fixtures::change;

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
