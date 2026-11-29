//! End-to-end `World` tests of multi-output behavior: independent stacks, isolation, and workspace/window migration on output removal.

use crucible_layout::{Direction::*, LayoutError, OutputId, Rect, World};

mod common;
use common::*;

// ---- multi-output (P2-WS-3.5) -------------------------------------------------------------------

#[test]
fn add_then_remove_output_preserves_all_windows_end_to_end() {
    let mut w = World::new("1");
    let first = w.focused_output();
    w.set_output_rect(first, Rect::new(0, 0, 1920, 1080))
        .unwrap();

    // A window on the first output.
    let win_a = w.open_window();

    // Add a second output, focus it, and open a window there (on its own workspace stack).
    let second = w.add_output(Rect::new(1920, 0, 1280, 1024), "o2").unwrap();
    w.set_focused_output(second).unwrap();
    let win_b = w.open_window();
    w.check_invariants();
    assert_eq!(w.window_count(), 2);

    // Remove the second output: its workspace (with win_b) migrates onto the survivor; nothing dies.
    w.set_focused_output(first).unwrap();
    w.remove_output(second).unwrap();
    w.check_invariants();
    assert_eq!(w.window_count(), 2);
    assert!(w.window(win_a).is_some());
    assert!(w.window(win_b).is_some());
    assert_eq!(w.output_count(), 1);
}

#[test]
fn last_output_cannot_be_removed() {
    let mut w = World::new("1");
    let only = w.focused_output();
    assert_eq!(w.remove_output(only), Err(LayoutError::LastOutput));
    w.check_invariants();
}

// ---- multi-output behavior: independent stacks, isolation, migration on removal ----

#[test]
fn new_world_has_one_output_with_placeholder_rect() {
    let w = World::new("1");
    assert_eq!(w.output_count(), 1);
    let id = w.focused_output();
    assert_eq!(w.output(id).unwrap().rect, Rect::new(0, 0, 0, 0));
    w.check_invariants();
}

#[test]
fn add_output_creates_an_independent_stack() {
    let mut w = World::new("1");
    let first = w.focused_output();
    let before = w.project_stored(GAPS);
    let second = w.add_output(R2, "o2").unwrap();
    // New output starts empty and does not become focused; no visible change.
    assert!(before.diff(&w.project_stored(GAPS)).is_empty());
    assert_ne!(first, second);
    assert_eq!(w.focused_output(), first);
    assert_eq!(w.output_count(), 2);

    // The second output owns its own single workspace, distinct from the first's.
    let ws_first = w.output(first).unwrap().active_workspace();
    let ws_second = w.output(second).unwrap().active_workspace();
    assert_ne!(ws_first, ws_second);
    assert_eq!(w.output(second).unwrap().rect, R2);
    w.check_invariants();
}

#[test]
fn ops_on_focused_output_do_not_disturb_other_outputs() {
    let mut w = World::new("1");
    let first = w.focused_output();
    let second = w.add_output(R2, "o2").unwrap();

    let second_before = w.output(second).unwrap().clone();
    // All of these act on `first` (the focused output).
    w.open_window();
    w.split(Right);
    w.new_workspace("scratch").unwrap();

    // The second output is byte-for-byte unchanged.
    assert_eq!(w.output(second).unwrap(), &second_before);
    // ...but the first output gained a workspace.
    assert_eq!(w.output(first).unwrap().workspaces().len(), 2);
    w.check_invariants();
}

#[test]
fn switching_focused_output_then_ops_affect_only_that_output() {
    let mut w = World::new("1");
    let first = w.focused_output();
    let second = w.add_output(R2, "o2").unwrap();

    let first_before = w.output(first).unwrap().clone();
    w.set_focused_output(second).unwrap();
    assert_eq!(w.focused_output(), second);

    let win = w.open_window();
    w.new_workspace("2").unwrap();

    // First output untouched.
    assert_eq!(w.output(first).unwrap(), &first_before);
    // Second output now has two workspaces, and the window landed on it.
    assert_eq!(w.output(second).unwrap().workspaces().len(), 2);
    assert!(w.window(win).is_some());
    w.check_invariants();
}

#[test]
fn per_output_geometry_is_independent() {
    let mut w = World::new("1");
    let first = w.focused_output();
    w.set_output_rect(first, R1).unwrap();
    let second = w.add_output(R2, "o2").unwrap();

    // A window on the first output.
    let win1 = w.open_window();
    // Switch focus and add a window on the second output.
    w.set_focused_output(second).unwrap();
    let win2 = w.open_window();

    let g1 = w.geometry(first, R1, GAPS);
    assert_eq!(g1.len(), 1);
    assert_eq!(g1[0], (win1, R1));

    let g2 = w.geometry(second, R2, GAPS);
    assert_eq!(g2.len(), 1);
    // geometry uses an output-relative rect; we pass R2's own size at origin in real use, but
    // here we pass R2 directly and expect the window to fill it.
    assert_eq!(g2[0].0, win2);

    // geometry_for uses the stored rect (R2, offset at x=1920).
    let g2_stored = w.geometry_for(second, GAPS);
    assert_eq!(g2_stored.len(), 1);
    assert_eq!(g2_stored[0], (win2, R2));
    w.check_invariants();
}

#[test]
fn remove_output_migrates_workspaces_and_windows_without_loss() {
    let mut w = World::new("1");
    let first = w.focused_output();
    let second = w.add_output(R2, "o2").unwrap();

    // Put a window on the second output (on its own workspace).
    w.set_focused_output(second).unwrap();
    let win = w.open_window();
    w.new_workspace("extra").unwrap(); // second now has 2 workspaces
    let win2 = w.open_window();
    assert_eq!(w.window_count(), 2);

    // Refocus first, then remove the second output.
    w.set_focused_output(first).unwrap();
    let first_ws_before = w.output(first).unwrap().workspaces().len();
    w.remove_output(second).unwrap();

    // No windows destroyed: both entries still exist in the arena.
    assert_eq!(w.window_count(), 2);
    assert!(w.window(win).is_some());
    assert!(w.window(win2).is_some());
    // The migrated workspaces are inactive on the survivor, so their windows are hidden, not
    // closed: neither appears in the projection.
    let projection = w.project_stored(GAPS);
    assert!(!projection.is_visible(win));
    assert!(!projection.is_visible(win2));

    // Second output's 2 workspaces appended onto the first.
    assert_eq!(
        w.output(first).unwrap().workspaces().len(),
        first_ws_before + 2
    );
    assert_eq!(w.output_count(), 1);
    w.check_invariants();
}

#[test]
fn remove_focused_output_repoints_focus_to_survivor() {
    let mut w = World::new("1");
    let first = w.focused_output();
    let second = w.add_output(R2, "o2").unwrap();

    w.set_focused_output(second).unwrap();
    assert_eq!(w.focused_output(), second);

    w.remove_output(second).unwrap();
    assert_eq!(w.focused_output(), first);
    assert_eq!(w.project_stored(GAPS).focus(), w.focused_window());
    w.check_invariants();
}

#[test]
fn remove_last_output_errors() {
    let mut w = World::new("1");
    let only = w.focused_output();
    assert_eq!(w.remove_output(only), Err(LayoutError::LastOutput));
    w.check_invariants();
}

#[test]
fn remove_unknown_output_errors() {
    let mut w = World::new("1");
    let bogus = OutputId::from_raw(999);
    assert_eq!(
        w.remove_output(bogus),
        Err(LayoutError::UnknownOutput(bogus))
    );
}

#[test]
fn set_output_rect_and_set_focused_errors_on_unknown() {
    let mut w = World::new("1");
    let bogus = OutputId::from_raw(999);
    assert_eq!(
        w.set_output_rect(bogus, R1),
        Err(LayoutError::UnknownOutput(bogus))
    );
    assert_eq!(
        w.set_focused_output(bogus),
        Err(LayoutError::UnknownOutput(bogus))
    );
}

#[test]
fn remove_survivor_is_lowest_id_when_focused_is_removed() {
    // Three outputs; focus the highest, remove it -> survivor should be the focused-if-survives
    // rule; but when focused is removed, survivor is the lowest remaining id.
    let mut w = World::new("1");
    let first = w.focused_output();
    let second = w.add_output(R2, "o2").unwrap();
    let third = w.add_output(R2, "o3").unwrap();

    w.set_focused_output(third).unwrap();
    w.remove_output(third).unwrap();
    // Lowest remaining id is `first`.
    assert_eq!(w.focused_output(), first);
    assert!(w.output(first).is_some());
    assert!(w.output(second).is_some());
    w.check_invariants();
}

// ---- output geometry: screen order, stepping, neighbours (moved from the compositor's persist) ----

/// A world with one output per rect, returned in id order.
fn strip_world(rects: &[Rect]) -> (World, Vec<OutputId>) {
    let mut w = World::new("w0");
    let mut ids = vec![w.focused_output()];
    w.set_output_rect(ids[0], rects[0]).unwrap();
    for (n, r) in rects.iter().enumerate().skip(1) {
        ids.push(w.add_output(*r, format!("w{n}")).unwrap());
    }
    (w, ids)
}

fn rect(x: i32, y: i32, w: i32, h: i32) -> Rect {
    Rect::new(x, y, w, h)
}

fn oid(n: u64) -> OutputId {
    OutputId::from_raw(n)
}

#[test]
fn shifted_output_wraps_both_ways_and_skips_single_output() {
    let order = [oid(1), oid(2), oid(3)];
    assert_eq!(World::shifted_output(&order, oid(1), 1), Some(oid(2)));
    assert_eq!(World::shifted_output(&order, oid(3), 1), Some(oid(1)));
    assert_eq!(World::shifted_output(&order, oid(1), -1), Some(oid(3)));
    assert_eq!(World::shifted_output(&order, oid(2), 7), Some(oid(3)));
    assert_eq!(World::shifted_output(&order, oid(2), -8), Some(oid(3)));
    // A full lap lands back on the source: no-op.
    assert_eq!(World::shifted_output(&order, oid(2), 3), None);
    assert_eq!(World::shifted_output(&[oid(1)], oid(1), 1), None);
    assert_eq!(World::shifted_output(&order, oid(9), 1), None);
}

#[test]
fn shifted_output_is_safe_at_the_i64_extremes() {
    let order = [oid(1), oid(2), oid(3)];
    // `i64::MAX` = 1 (mod 3), `i64::MIN` = 1 (mod 3), `i64::MIN + 1` = 2 (mod 3).
    let at = |from, delta| World::shifted_output(&order, oid(from), delta);
    assert_eq!(at(2, i64::MAX), Some(oid(3)));
    assert_eq!(at(2, i64::MIN), Some(oid(3)));
    assert_eq!(at(2, i64::MIN + 1), Some(oid(1)));
    assert_eq!(at(3, i64::MAX), Some(oid(1)));
}

#[test]
fn spatial_order_sorts_by_origin_with_placeholders_last() {
    // A reflowed strip: id order 0,1,2 but screen order 2,0,1.
    let (w, ids) = strip_world(&[
        rect(1920, 0, 1920, 1080),
        rect(3840, 0, 1920, 1080),
        rect(0, 0, 1920, 1080),
    ]);
    assert_eq!(w.spatial_order(), [ids[2], ids[0], ids[1]]);
    // The numeric step follows the screen order.
    assert_eq!(
        World::shifted_output(&w.spatial_order(), ids[2], 1),
        Some(ids[0])
    );
    // A placeholder goes after every placed output, placeholders in id order.
    let (w, ids) = strip_world(&[
        rect(0, 0, 0, 0),
        rect(1920, 0, 1920, 1080),
        rect(0, 0, 1920, 0),
        rect(0, 0, 1920, 1080),
    ]);
    assert_eq!(w.spatial_order(), [ids[3], ids[1], ids[0], ids[2]]);
    // Ties keep id order.
    let (w, ids) = strip_world(&[rect(0, 0, 100, 100), rect(0, 0, 100, 100)]);
    assert_eq!(w.spatial_order(), [ids[0], ids[1]]);
}

#[test]
fn neighbour_picks_the_adjacent_output_in_each_direction_without_wrap() {
    // Two rows: 0 | 1 on top, 2 under 0.
    let (w, ids) = strip_world(&[
        rect(0, 0, 1000, 500),
        rect(1000, 0, 1000, 500),
        rect(0, 500, 1000, 500),
    ]);
    assert_eq!(w.neighbour(ids[0], Right), Some(ids[1]));
    assert_eq!(w.neighbour(ids[1], Left), Some(ids[0]));
    assert_eq!(w.neighbour(ids[0], Down), Some(ids[2]));
    assert_eq!(w.neighbour(ids[2], Up), Some(ids[0]));
    // No wrap, nothing beyond the edge, unknown source.
    assert_eq!(w.neighbour(ids[0], Left), None);
    assert_eq!(w.neighbour(ids[1], Right), None);
    assert_eq!(w.neighbour(oid(99), Left), None);
}

#[test]
fn neighbour_ranks_by_gap_then_perpendicular_offset_then_id() {
    // Nearer gap beats a smaller offset.
    let (w, ids) = strip_world(&[
        rect(2000, 0, 1000, 1000),
        rect(0, 0, 1000, 1000),
        rect(1000, 300, 800, 1000),
    ]);
    assert_eq!(w.neighbour(ids[0], Left), Some(ids[2]));
    // Equal gaps: the smaller perpendicular offset wins.
    let (w, ids) = strip_world(&[
        rect(2000, 0, 1000, 1000),
        rect(1000, 400, 1000, 1000),
        rect(1000, 100, 1000, 1000),
    ]);
    assert_eq!(w.neighbour(ids[0], Left), Some(ids[2]));
    // Equal gap and offset: id order.
    let (w, ids) = strip_world(&[
        rect(2000, 0, 1000, 1000),
        rect(1000, 200, 1000, 1000),
        rect(1000, -200, 1000, 1000),
    ]);
    assert_eq!(w.neighbour(ids[0], Left), Some(ids[1]));
}

#[test]
fn neighbour_on_a_top_aligned_mixed_height_strip_has_no_vertical_moves() {
    let (w, ids) = strip_world(&[rect(0, 0, 2560, 1440), rect(2560, 0, 1920, 1080)]);
    assert_eq!(w.neighbour(ids[0], Right), Some(ids[1]));
    assert_eq!(w.neighbour(ids[1], Left), Some(ids[0]));
    for source in ids {
        assert_eq!(w.neighbour(source, Up), None);
        assert_eq!(w.neighbour(source, Down), None);
    }
}

#[test]
fn neighbour_ignores_placeholder_rects() {
    let (w, ids) = strip_world(&[
        rect(0, 0, 1000, 500),
        rect(0, 0, 0, 0),
        rect(1000, 0, 1000, 500),
    ]);
    // The placeholder is never a candidate, and a placeholder source has no neighbours.
    assert_eq!(w.neighbour(ids[0], Right), Some(ids[2]));
    assert_eq!(w.neighbour(ids[2], Left), Some(ids[0]));
    for dir in [Left, Right, Up, Down] {
        assert_eq!(w.neighbour(ids[1], dir), None);
    }
}
