//! Output lifecycle: creation, removal (with workspace migration), stored geometry, and focus.

use super::*;
use crate::{Direction, OutputId, geometry::Rect};

impl World {
    /// Adds a new output with `rect`, giving it its own independent initial workspace + empty pane.
    ///
    /// Mirrors what [`World::new`] does for the first output: the seed workspace is named `seed`
    /// (the caller owns naming). The new output starts with no windows and is **not** made the
    /// focused output, so nothing currently visible changes. Returns the new [`OutputId`], or
    /// [`LayoutError::DuplicateName`] (mutating nothing) when a live workspace already holds `seed`.
    pub fn add_output(
        &mut self,
        rect: Rect,
        seed: impl Into<String>,
    ) -> Result<OutputId, LayoutError> {
        let (workspace_id, _) = self.create_workspace(seed.into(), &WorkspaceLayout::single(()))?;
        let output_id = OutputId::from_raw(self.output_ids.alloc());
        self.outputs.insert(
            output_id,
            Output {
                id: output_id,
                stack: super::stack::Stack::of(workspace_id),
                rect,
            },
        );
        // New output is empty and not focused: nothing visible changes.
        Ok(output_id)
    }

    /// Removes an output **without destroying any windows**.
    ///
    /// The removed output's entire workspace stack (and thus its panes and windows, which live in
    /// the arena maps and are never touched here) is **appended onto a surviving output's**
    /// workspace stack. The survivor is the focused output if it survives, else the lowest remaining
    /// [`OutputId`]. The migrated workspaces become inactive on the survivor, so their windows are
    /// hidden, not closed.
    ///
    /// If `id` was the focused output, focus repoints to the survivor. Returns
    /// [`LayoutError::LastOutput`] when asked to remove the only output, or
    /// [`LayoutError::UnknownOutput`] for an unknown id.
    pub fn remove_output(&mut self, id: OutputId) -> Result<(), LayoutError> {
        if !self.outputs.contains_key(&id) {
            return Err(LayoutError::UnknownOutput(id));
        }
        if self.outputs.len() == 1 {
            return Err(LayoutError::LastOutput);
        }

        // Pick the survivor: the focused output if it isn't the one being removed, else the lowest
        // remaining output id.
        let survivor = if self.focused_output != id {
            self.focused_output
        } else {
            self.outputs
                .keys()
                .copied()
                .find(|oid| *oid != id)
                .expect("≥1 other output remains")
        };

        let removed = self.outputs.remove(&id).expect("output present");
        // Migrate the removed output's workspaces (with their panes/windows) onto the survivor.
        // They become inactive (the survivor keeps its own active index), so windows are hidden.
        let survivor_output = self.outputs.get_mut(&survivor).expect("survivor present");
        survivor_output.stack.extend(removed.stack.into_vec());

        // Repoint focus if we just removed the focused output.
        if self.focused_output == id {
            self.focused_output = survivor;
        }

        // Windows from the migrated (now inactive) workspaces are hidden, not removed.
        Ok(())
    }

    /// Moves the parked workspaces `parked` (in order) onto output `dest`, returning the ids that
    /// moved, in order.
    ///
    /// A parked workspace moves only when it is still live, sits on another output, is **not** that
    /// output's active workspace, and is not that output's last workspace (checked as the moves
    /// happen). Moved workspaces are appended to `dest`'s stack in parked order. When at least one
    /// moved, `dest` shows `active` if it moved, else the first moved workspace. Nothing else
    /// changes: the focused output (and so the focused pane) and every other output's active
    /// workspace stay as they were, unlike [`World::move_workspace_to_output`]. Windows are never
    /// closed or lost.
    pub fn return_parked(
        &mut self,
        parked: &[WorkspaceId],
        active: Option<WorkspaceId>,
        dest: OutputId,
    ) -> Vec<WorkspaceId> {
        if !self.outputs.contains_key(&dest) {
            return Vec::new();
        }
        let mut moved = Vec::new();
        for &ws in parked {
            let Ok(source) = self.output_of_workspace(ws) else {
                continue;
            };
            let src = &self.outputs[&source];
            if source == dest || src.active_workspace() == ws || src.workspaces().len() <= 1 {
                continue;
            }
            self.detach_workspace(source, ws);
            self.outputs.get_mut(&dest).expect("checked").stack.push(ws);
            moved.push(ws);
        }
        let shown = active
            .filter(|a| moved.contains(a))
            .or(moved.first().copied());
        if let Some(shown) = shown {
            let found = self
                .outputs
                .get_mut(&dest)
                .expect("checked")
                .stack
                .focus_item(&shown);
            debug_assert!(found, "dest holds the returned workspace");
        }
        moved
    }

    /// Sets the stored pixel geometry of `id`. Errors if the output is unknown.
    pub fn set_output_rect(&mut self, id: OutputId, rect: Rect) -> Result<(), LayoutError> {
        let output = self
            .outputs
            .get_mut(&id)
            .ok_or(LayoutError::UnknownOutput(id))?;
        output.rect = rect;
        Ok(())
    }

    /// Routes focus to `id` so subsequent window/workspace ops act on that output.
    ///
    /// The next derived [`super::Projection`] reports the newly focused output's focus. Errors if
    /// `id` is unknown.
    pub fn set_focused_output(&mut self, id: OutputId) -> Result<(), LayoutError> {
        if !self.outputs.contains_key(&id) {
            return Err(LayoutError::UnknownOutput(id));
        }
        self.focused_output = id;
        Ok(())
    }

    /// The screen order of the outputs: placed outputs sorted by rect origin `(x, y)` (stable, so ties
    /// keep id order), then placeholder-rect outputs (zero-size: geometry not yet known) in id order.
    #[must_use]
    pub fn spatial_order(&self) -> Vec<OutputId> {
        let mut placed: Vec<(OutputId, Rect)> = self
            .outputs()
            .map(|(id, o)| (id, o.rect))
            .filter(|(_, r)| !is_placeholder(*r))
            .collect();
        placed.sort_by_key(|(_, r)| (r.x, r.y));
        placed
            .into_iter()
            .map(|(id, _)| id)
            .chain(
                self.outputs()
                    .filter(|(_, o)| is_placeholder(o.rect))
                    .map(|(id, _)| id),
            )
            .collect()
    }

    /// The output `delta` steps from `current` in `order` (wraparound). `None` when there is only one
    /// output, `current` is not in `order`, or the step lands back on `current`. Safe for the full
    /// `i64` range. Pure: `order` is typically [`World::spatial_order`].
    #[must_use]
    pub fn shifted_output(order: &[OutputId], current: OutputId, delta: i64) -> Option<OutputId> {
        let len = i64::try_from(order.len()).ok()?;
        if len < 2 {
            return None;
        }
        let at = i64::try_from(order.iter().position(|o| *o == current)?).ok()?;
        // Reduce the step first: `at + delta` would overflow near `i64::MAX`; both terms are now `< len`.
        let target = order[usize::try_from((at + delta.rem_euclid(len)).rem_euclid(len)).ok()?];
        (target != current).then_some(target)
    }

    /// The output beside `source` in `dir`: one whose rect lies entirely on that side of the source's.
    /// The nearest gap along the move axis wins, then the smallest perpendicular offset between rect
    /// origins, then id order. Never wraps; placeholder-rect outputs are neither source nor candidate
    /// (`None`), and neither is an unknown `source`.
    #[must_use]
    pub fn neighbour(&self, source: OutputId, dir: Direction) -> Option<OutputId> {
        let src = self.output(source)?.rect;
        if is_placeholder(src) {
            return None;
        }
        let (sx, sy, sw, sh) = (
            i64::from(src.x),
            i64::from(src.y),
            i64::from(src.width),
            i64::from(src.height),
        );
        self.outputs()
            .filter(|(id, o)| *id != source && !is_placeholder(o.rect))
            .filter_map(|(id, o)| {
                let r = o.rect;
                let (x, y, w, h) = (
                    i64::from(r.x),
                    i64::from(r.y),
                    i64::from(r.width),
                    i64::from(r.height),
                );
                let (gap, offset) = match dir {
                    Direction::Left => (sx - (x + w), (y - sy).abs()),
                    Direction::Right => (x - (sx + sw), (y - sy).abs()),
                    Direction::Up => (sy - (y + h), (x - sx).abs()),
                    Direction::Down => (y - (sy + sh), (x - sx).abs()),
                };
                (gap >= 0).then_some((gap, offset, id))
            })
            .min()
            .map(|(_, _, id)| id)
    }
}

/// Whether `rect` is the zero-size placeholder of an output whose geometry is not yet known.
fn is_placeholder(rect: Rect) -> bool {
    rect.width <= 0 || rect.height <= 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_output_uses_the_caller_seed_and_refuses_a_duplicate() {
        let mut w = World::new("1");
        let a = w.add_output(Rect::new(0, 0, 10, 10), "x").unwrap();
        let name = |w: &World, o: OutputId| {
            let ws = w.output(o).unwrap().active_workspace();
            w.workspace(ws).unwrap().name.clone()
        };
        assert_eq!(name(&w, a), "x");
        let before = w.clone();
        assert_eq!(
            w.add_output(Rect::new(10, 0, 10, 10), "1"),
            Err(LayoutError::DuplicateName("1".into()))
        );
        assert_eq!(w, before, "a refused add_output mutates nothing");
        w.check_invariants();
    }

    /// Output A ("1") plus a second output holding [s, x, y] (y active) that was then removed, so
    /// A's stack is [1, s, x, y] with "1" active; returns `(world, [s, x, y], new output)`.
    fn parked_world() -> (World, [WorkspaceId; 3], OutputId) {
        let mut w = World::new("1");
        let b = w.add_output(Rect::new(10, 0, 10, 10), "s").unwrap();
        w.set_focused_output(b).unwrap();
        let s = w.active_workspace_id();
        let x = w.new_workspace("x").unwrap();
        let y = w.new_workspace("y").unwrap();
        w.remove_output(b).unwrap();
        let dest = w.add_output(Rect::new(10, 0, 10, 10), "seed").unwrap();
        (w, [s, x, y], dest)
    }

    fn names(w: &World, o: OutputId) -> Vec<String> {
        w.output(o)
            .unwrap()
            .workspaces()
            .iter()
            .map(|ws| w.workspace(*ws).unwrap().name.clone())
            .collect()
    }

    #[test]
    fn return_parked_moves_in_order_and_shows_the_parked_active() {
        let (mut w, [s, x, y], dest) = parked_world();
        let moved = w.return_parked(&[s, x, y], Some(x), dest);
        assert_eq!(moved, vec![s, x, y]);
        assert_eq!(names(&w, dest), ["seed", "s", "x", "y"]);
        assert_eq!(w.output(dest).unwrap().active_workspace(), x);
        w.check_invariants();
    }

    #[test]
    fn return_parked_shows_the_first_returned_when_the_active_did_not_return() {
        let (mut w, [s, x, y], dest) = parked_world();
        // x is shown on the survivor now, so it stays; y was the parked active but is absent.
        w.switch_workspace(x).unwrap();
        let moved = w.return_parked(&[s, x, y], Some(x), dest);
        assert_eq!(moved, vec![s, y]);
        assert_eq!(w.output(dest).unwrap().active_workspace(), s);
    }

    #[test]
    fn return_parked_leaves_a_workspace_active_on_its_output() {
        let (mut w, [s, x, y], dest) = parked_world();
        w.switch_workspace(s).unwrap();
        let moved = w.return_parked(&[s, x, y], Some(y), dest);
        assert_eq!(moved, vec![x, y]);
        let src = w.output_of_workspace(s).unwrap();
        assert_eq!(w.output(src).unwrap().active_workspace(), s);
    }

    #[test]
    fn return_parked_never_empties_the_source_output() {
        let mut w = World::new("1");
        let a = w.focused_output();
        let dest = w.add_output(Rect::new(10, 0, 10, 10), "seed").unwrap();
        let only = w.active_workspace_id();
        assert!(w.return_parked(&[only], Some(only), dest).is_empty());
        assert_eq!(w.output(a).unwrap().workspaces(), [only]);
        // And a source reduced to its last workspace mid-return stops giving them up.
        let (mut w, [s, x, y], dest) = parked_world();
        let a = w.output_of_workspace(s).unwrap();
        assert!(w.output(a).unwrap().workspaces().len() > 1);
        w.return_parked(&[s, x, y], None, dest);
        assert_eq!(w.output(a).unwrap().workspaces().len(), 1);
        w.check_invariants();
    }

    #[test]
    fn return_parked_changes_neither_the_focused_output_nor_other_actives() {
        let (mut w, [s, x, y], dest) = parked_world();
        let a = w.focused_output();
        let before_active = w.output(a).unwrap().active_workspace();
        let before_pane = w.focused_pane_id();
        w.return_parked(&[s, x, y], Some(y), dest);
        assert_eq!(w.focused_output(), a);
        assert_eq!(w.output(a).unwrap().active_workspace(), before_active);
        assert_eq!(w.focused_pane_id(), before_pane);
    }

    #[test]
    fn return_parked_ignores_dead_ids_and_an_unknown_destination() {
        let (mut w, [s, x, y], dest) = parked_world();
        let before = w.clone();
        assert!(
            w.return_parked(&[s], None, OutputId::from_raw(u64::MAX))
                .is_empty()
        );
        assert_eq!(w, before);
        let gone = w.remove_workspace(x).map(|_| x).unwrap();
        assert_eq!(w.return_parked(&[gone, y], None, dest), vec![y]);
    }

    #[test]
    #[should_panic(expected = "is unique")]
    fn check_invariants_panics_on_a_duplicate_name() {
        let mut w = World::new("1");
        let ws = w.new_workspace("2").unwrap();
        w.workspaces.get_mut(&ws).unwrap().name = "1".into();
        w.check_invariants();
    }
}
