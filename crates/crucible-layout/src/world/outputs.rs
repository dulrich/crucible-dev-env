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

    #[test]
    #[should_panic(expected = "is unique")]
    fn check_invariants_panics_on_a_duplicate_name() {
        let mut w = World::new("1");
        let ws = w.new_workspace("2").unwrap();
        w.workspaces.get_mut(&ws).unwrap().name = "1".into();
        w.check_invariants();
    }
}
