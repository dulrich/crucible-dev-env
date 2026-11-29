//! Where a workspace opens: the pure placement policies for restoring, opening saved and
//! opening live workspaces.

use crucible_config::{LiveOpen, SavedOpen};
use crucible_layout::OutputId;

/// The output a restored workspace lands on: the connected output named `wanted`, else `focused`.
#[must_use]
pub fn restore_target(
    wanted: Option<&str>,
    connected: &[(String, OutputId)],
    focused: OutputId,
) -> OutputId {
    wanted
        .and_then(|w| connected.iter().find(|(name, _)| name == w))
        .map_or(focused, |(_, id)| *id)
}

/// Where to bring a live workspace: `Some(focused)` moves it onto the focused output (the model
/// move activates it), `None` jumps to it where it lives. Only `workspace-open { live: bring }`
/// of a workspace owned by another output brings; on the focused output a bring is a plain
/// switch, and an unknown `owner` jumps so the jump reports the missing output.
#[must_use]
pub fn live_open(policy: LiveOpen, owner: Option<OutputId>, focused: OutputId) -> Option<OutputId> {
    match (policy, owner) {
        (LiveOpen::Bring, Some(owner)) if owner != focused => Some(focused),
        _ => None,
    }
}

/// The output a saved workspace the user opens restores onto: under [`SavedOpen::Focused`] the
/// focused output; under [`SavedOpen::LastOutput`] the connected output named by the `recorded`
/// connector, else the focused output.
#[must_use]
pub fn saved_open_target(
    policy: SavedOpen,
    recorded: Option<&str>,
    connected: &[(String, OutputId)],
    focused: OutputId,
) -> OutputId {
    match policy {
        SavedOpen::LastOutput => restore_target(recorded, connected, focused),
        SavedOpen::Focused => focused,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucible_layout::{LayoutError, World};

    fn oid(n: u64) -> OutputId {
        OutputId::from_raw(n)
    }

    #[test]
    fn restore_target_prefers_the_connected_last_viewed_output() {
        let connected = vec![("HDMI-1".to_string(), oid(1)), ("DP-1".to_string(), oid(2))];
        assert_eq!(restore_target(Some("DP-1"), &connected, oid(1)), oid(2));
        assert_eq!(restore_target(Some("DP-9"), &connected, oid(1)), oid(1));
        assert_eq!(restore_target(None, &connected, oid(2)), oid(2));
    }

    #[test]
    fn live_open_follows_the_policy() {
        let (a, b) = (oid(1), oid(2));
        assert_eq!(live_open(LiveOpen::Jump, Some(b), a), None);
        assert_eq!(live_open(LiveOpen::Bring, Some(b), a), Some(a));
        // Already on the focused output: a plain switch.
        assert_eq!(live_open(LiveOpen::Bring, Some(a), a), None);
        assert_eq!(live_open(LiveOpen::Bring, None, a), None);
    }

    /// The model move's own activation: the brought workspace is active on the focused output,
    /// which is focused; a lone workspace is refused (`LastWorkspace`, the caller then jumps) and
    /// nothing changes.
    #[test]
    fn bring_uses_the_model_move_activation_and_refuses_a_last_workspace() {
        let mut world = World::new("1");
        let a = world.focused_output();
        let b = world
            .add_output(crucible_layout::Rect::new(1920, 0, 1920, 1080), "2")
            .unwrap();
        let on_b = world.output(b).unwrap().active_workspace();
        // `on_b` is b's only workspace: refused, nothing changes.
        let refused = world.move_workspace_to_output(on_b, a);
        assert_eq!(refused, Err(LayoutError::LastWorkspace(b)));
        assert_eq!(world.focused_output(), a);
        // Give b a second workspace, then bring the first one to a.
        world
            .insert_workspace(b, "extra", &crucible_layout::WorkspaceLayout::single(()))
            .unwrap();
        assert_eq!(
            live_open(LiveOpen::Bring, world.output_of_workspace(on_b).ok(), a),
            Some(a)
        );
        assert_eq!(world.move_workspace_to_output(on_b, a), Ok(()));
        assert_eq!(world.focused_output(), a);
        assert_eq!(world.active_workspace_id(), on_b);
        // Already there: `SameOutput`, which the caller also treats as a jump.
        assert_eq!(
            world.move_workspace_to_output(on_b, a),
            Err(LayoutError::SameOutput(a))
        );
    }

    #[test]
    fn saved_open_target_follows_the_policy() {
        let connected = vec![("HDMI-1".to_string(), oid(1)), ("DP-1".to_string(), oid(2))];
        let target = |p, rec, focused| saved_open_target(p, rec, &connected, focused);
        // Focused: the focused output, whatever the record says (even one with no connector).
        assert_eq!(target(SavedOpen::Focused, Some("DP-1"), oid(1)), oid(1));
        assert_eq!(target(SavedOpen::Focused, None, oid(2)), oid(2));
        assert_eq!(target(SavedOpen::Focused, Some("DP-1"), oid(9)), oid(9));
        // LastOutput: the recorded connector when connected, else the focused output.
        assert_eq!(target(SavedOpen::LastOutput, Some("DP-1"), oid(1)), oid(2));
        assert_eq!(target(SavedOpen::LastOutput, Some("DP-9"), oid(1)), oid(1));
        assert_eq!(target(SavedOpen::LastOutput, None, oid(1)), oid(1));
    }
}
