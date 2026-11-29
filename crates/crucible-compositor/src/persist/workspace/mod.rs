//! Workspace verbs: close, close-all, move to another output, the `run-on` and ephemeral
//! decisions and per-workspace meta. Naming, open-placement policy and slot pins live in the
//! submodules.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

use crucible_keys::OutputStep;
use crucible_layout::{OutputId, PaneId, WorkspaceId, World};
use tracing::{debug, info, warn};

use super::{Capture, skip_record};
use crate::state::{Backend, CrucibleState};

mod naming;
mod open_policy;
mod slots;

pub use naming::{folder_workspace_name, new_workspace_name, startup_seed_name};
pub use open_policy::{live_open, restore_target, saved_open_target};
pub(super) use slots::PinEvent;

/// One workspace's persistence-side facts: the single record behind what used to be two parallel maps.
#[derive(Debug, Default)]
pub(super) struct WorkspaceMeta {
    /// Folder root of the workspace (new terminals start there).
    pub(super) root: Option<PathBuf>,
    /// Connector name of the output the workspace was last viewed on (see [`note_last_viewed`]).
    pub(super) last_output: Option<String>,
    /// A `run-on` scratch workspace: never written to the store or `session.kdl`, removed once
    /// empty (see [`ephemeral_removals`]). Cleared with the meta when the workspace is forgotten.
    pub(super) ephemeral: bool,
}

/// How [`CrucibleState::remove_workspace`] treats the workspace's record.
pub(super) enum Teardown {
    /// Write it first and refuse on a failed write (an ephemeral workspace is not written).
    Flush,
    /// Never write it.
    Discard,
}

/// Why [`CrucibleState::remove_workspace`] refused; nothing changed.
#[derive(Debug)]
pub(super) enum Refusal {
    /// A restore is still pending.
    Pending,
    /// The output's last workspace.
    Last,
    /// The workspace vanished.
    Vanished,
    /// The flush failed.
    SaveFailed,
    /// The model refused the removal.
    Model(crucible_layout::LayoutError),
}

impl Refusal {
    /// Logs the refusal of `verb` (`close-workspace` / `delete-workspace`) on `ws`.
    fn log(&self, verb: &str, ws: WorkspaceId) {
        match self {
            Refusal::Pending => info!(?ws, "{verb}: a restore is still pending; refusing"),
            Refusal::Last => info!(?ws, "{verb}: last workspace on this output; refusing"),
            Refusal::Vanished => warn!(?ws, "{verb}: workspace vanished; refusing"),
            Refusal::SaveFailed => warn!(?ws, "{verb}: save failed; refusing to close"),
            Refusal::Model(err) => info!(%err, ?ws, "{verb} refused by the model"),
        }
    }
}

/// Per-workspace meta and the pending slot pin (a field of [`super::PersistState`]).
#[derive(Debug, Default)]
pub(super) struct WorkspaceState {
    /// Per-workspace root and last-viewed output; dropped together by `forget_workspace`.
    pub(super) meta: HashMap<WorkspaceId, WorkspaceMeta>,
    /// Slot `n` awaiting a workspace: set when an unpinned `Super+<n>` opens the picker, applied by the
    /// next successful open/new/open-folder, cleared by any overlay close or other overlay.
    pub(super) pending_pin: Option<u8>,
}

impl WorkspaceState {
    /// The root of `ws`, if it has one.
    pub(super) fn root(&self, ws: WorkspaceId) -> Option<&PathBuf> {
        self.meta.get(&ws).and_then(|m| m.root.as_ref())
    }

    /// Sets (`Some`) or clears (`None`) the root of `ws`.
    pub(super) fn set_root(&mut self, ws: WorkspaceId, root: Option<PathBuf>) {
        self.meta.entry(ws).or_default().root = root;
    }

    /// The output `ws` was last viewed on, if known.
    pub(super) fn last_output(&self, ws: WorkspaceId) -> Option<&String> {
        self.meta.get(&ws).and_then(|m| m.last_output.as_ref())
    }

    /// Whether `ws` is an ephemeral `run-on` workspace.
    pub(super) fn is_ephemeral(&self, ws: WorkspaceId) -> bool {
        self.meta.get(&ws).is_some_and(|m| m.ephemeral)
    }

    /// Marks `ws` ephemeral.
    pub(super) fn set_ephemeral(&mut self, ws: WorkspaceId) {
        self.meta.entry(ws).or_default().ephemeral = true;
    }
}

/// Where a `run-on <name>` lands: `Ok(Some(ws))` for the live workspace `ws` (on any output),
/// `Ok(None)` to create an ephemeral one. A saved but not live name is refused (no implicit
/// restore), and so is a name `new` would refuse (`valid`, the store file-name check).
pub(super) fn run_on_target(
    name: &str,
    live: Option<WorkspaceId>,
    saved: &HashSet<String>,
    valid: Result<(), String>,
) -> Result<Option<WorkspaceId>, String> {
    if let Some(ws) = live {
        return Ok(Some(ws));
    }
    if saved.contains(name) {
        return Err(format!("saved workspace {name} exists"));
    }
    valid.map(|()| None)
}

/// The ephemeral workspaces to remove now: each one with no window and no pending placement
/// (`pending`), unless it is its output's only workspace.
pub(super) fn ephemeral_removals(
    world: &World,
    ephemeral: impl Fn(WorkspaceId) -> bool,
    pending: impl Fn(WorkspaceId) -> bool,
) -> Vec<WorkspaceId> {
    let mut out = Vec::new();
    for (_, o) in world.outputs() {
        let mut left = o.workspaces().len();
        for ws in o.workspaces().iter().copied() {
            let empty = world.workspace(ws).is_some_and(|w| {
                w.panes()
                    .iter()
                    .all(|p| world.pane(*p).is_none_or(|p| p.windows().is_empty()))
            });
            if left > 1 && ephemeral(ws) && empty && !pending(ws) {
                out.push(ws);
                left -= 1;
            }
        }
    }
    out
}

/// Records each output's **active** workspace as last viewed on that output's connector name.
/// `viewed` holds one `(model output, active workspace, connector name)` triple per connected,
/// bound output. Workspaces not active anywhere (e.g. migrated inactive by an unplug) keep their
/// entry untouched.
pub fn note_last_viewed(
    map: &mut HashMap<WorkspaceId, WorkspaceMeta>,
    viewed: &[(OutputId, WorkspaceId, String)],
) {
    for (_, ws, name) in viewed {
        let meta = map.entry(*ws).or_default();
        if meta.last_output.as_ref() != Some(name) {
            meta.last_output = Some(name.clone());
        }
    }
}

impl<B: Backend + 'static> CrucibleState<B> {
    /// Saves and closes every open workspace (`close-all-workspaces`), leaving one fresh seed per
    /// output. Each output gets its seed first (so none is ever its last workspace), then each other
    /// workspace is closed exactly as `close-workspace` does; one with a pending restore is skipped.
    pub(crate) fn close_all_workspaces(&mut self) {
        self.flush_workspaces();
        let focused = self.layout.world.focused_output();
        let outputs: Vec<OutputId> = self.layout.world.output_ids().collect();
        for output in outputs {
            if let Err(err) = self.with_model(|w| w.set_focused_output(output)) {
                warn!(%err, "close-all-workspaces: cannot focus an output");
                continue;
            }
            let saved = self.persist.saved_names();
            let name = new_workspace_name(&self.layout.world, &saved);
            let mut created = None;
            if let Err(err) = self.with_model(|w| {
                created = Some(w.new_workspace(name)?);
                Ok(())
            }) {
                warn!(%err, "close-all-workspaces: cannot create a fresh seed");
                continue;
            }
            let Some(seed) = created else { continue };
            let others: Vec<WorkspaceId> = self
                .layout
                .world
                .output(output)
                .map(|o| {
                    o.workspaces()
                        .iter()
                        .copied()
                        .filter(|w| *w != seed)
                        .collect()
                })
                .unwrap_or_default();
            for ws in others {
                if self.workspace_has_pending(ws) {
                    info!(
                        ?ws,
                        "close-all-workspaces: a restore is still pending; skipping"
                    );
                    continue;
                }
                if self.with_model(|w| w.switch_workspace(ws)).is_ok() {
                    self.close_workspace();
                }
            }
            if let Err(err) = self.with_model(|w| w.switch_workspace(seed)) {
                warn!(%err, "close-all-workspaces: cannot show the fresh seed");
            }
        }
        if let Err(err) = self.with_model(|w| w.set_focused_output(focused)) {
            warn!(%err, "close-all-workspaces: cannot restore the focused output");
        }
        self.write_session();
    }

    /// Notes every connected, bound output's active workspace as last viewed there. Called by
    /// `apply_layout`, the only model-to-Space path.
    pub(crate) fn note_last_viewed_outputs(&mut self) {
        let world = &self.layout.world;
        let viewed: Vec<(OutputId, WorkspaceId, String)> = self
            .space
            .outputs()
            .filter_map(|o| {
                let id = crate::layout::model_output_id(o)?;
                let ws = world.output(id)?.active_workspace();
                Some((id, ws, o.name()))
            })
            .collect();
        note_last_viewed(&mut self.persist.workspace.meta, &viewed);
    }

    /// Closes the focused output's active workspace (`close-workspace`): refuse while a restore is
    /// pending or on the output's last workspace; flush its record (refuse if the write fails; an
    /// ephemeral workspace is never written, so it closes without one); then remove it
    /// ([`Self::remove_workspace`]).
    pub(crate) fn close_workspace(&mut self) {
        let ws = self.layout.world.active_workspace_id();
        match self.remove_workspace(ws, Teardown::Flush) {
            Ok(_) => info!(?ws, "workspace closed"),
            Err(refusal) => refusal.log("close-workspace", ws),
        }
    }

    /// Deletes the active workspace (`delete-workspace`): like [`Self::close_workspace`] (same
    /// refusals, same teardown) but with no final flush, and its saved record is moved to
    /// `deleted/` and its slot pins cleared. A live workspace is never auto-saved after removal,
    /// and the `saved` cache entry is dropped so a later same-named workspace is written afresh.
    pub(crate) fn delete_workspace(&mut self) {
        let ws = self.layout.world.active_workspace_id();
        let name = match self.remove_workspace(ws, Teardown::Discard) {
            Ok(name) => name,
            Err(refusal) => return refusal.log("delete-workspace", ws),
        };
        match self.delete_saved(&name) {
            Ok(_) => info!(?ws, name, "workspace deleted"),
            Err(err) => warn!(%err, name, "workspace closed but its record could not be deleted"),
        }
    }

    /// The one workspace removal: (a) refuse while a restore is pending, (b) refuse on the
    /// output's last workspace, (c) [`Teardown::Flush`] only: flush the record (refuse if the
    /// write fails), [`Teardown::Discard`] only: refuse a vanished workspace (its name is captured
    /// before the model forgets it), (d) snapshot the panes, (e) drop the workspace from the model,
    /// (f) end each of its windows (kill the held child, else a polite close), (g) drop the
    /// per-workspace bookkeeping. Returns the workspace's name.
    pub(super) fn remove_workspace(
        &mut self,
        ws: WorkspaceId,
        teardown: Teardown,
    ) -> Result<String, Refusal> {
        // (a) A restore in flight would race the teardown; refuse before any flush.
        if self.workspace_has_pending(ws) {
            return Err(Refusal::Pending);
        }
        // (b) Never its output's last workspace (checked before flushing anything). For close and
        // delete `ws` is the focused output's active workspace, so this is the focused output.
        let last = (self.layout.world.outputs())
            .find(|(_, o)| o.workspaces().contains(&ws))
            .is_none_or(|(_, o)| o.workspaces().len() < 2);
        if last {
            return Err(Refusal::Last);
        }
        // (c) Flush first; a failed write refuses the removal (never tear down unsaved state).
        let name = self.layout.world.workspace(ws).map(|w| w.name.clone());
        match teardown {
            Teardown::Flush => match self.capture_record(ws) {
                Capture::Record(record) => {
                    if !skip_record(&record) && !self.write_record(record, Instant::now()) {
                        return Err(Refusal::SaveFailed);
                    }
                }
                Capture::Ephemeral => {}
                Capture::Gone => return Err(Refusal::Vanished),
            },
            Teardown::Discard if name.is_none() => return Err(Refusal::Vanished),
            Teardown::Discard => {}
        }
        // (d) Snapshot the panes before the model forgets them (for step (g)).
        let panes = self
            .layout
            .world
            .workspace(ws)
            .map(|w| w.panes())
            .unwrap_or_default();
        // (e) The lifecycle controller drops the workspace, its bindings and its `Space` mappings.
        let ended = self.end_workspace(ws).map_err(Refusal::Model)?;
        // (f) Policy: end each window — kill a CDE-spawned child, else ask the client to close.
        for (element, meta) in ended {
            self.end_window(meta.pid, Some(&element));
        }
        // (g) Drop per-workspace bookkeeping.
        self.forget_workspace(ws, &panes);
        Ok(name.unwrap_or_default())
    }

    /// Moves the saved record `name` to `deleted/`, forgets its `saved` cache entry and clears its
    /// slot pins (saving `slots.kdl` when any were cleared). `Ok(false)`: no such record.
    pub(super) fn delete_saved(&mut self, name: &str) -> Result<bool, String> {
        let deleted = crucible_persist::store::delete(&self.persist.store_dir, name)
            .map_err(|e| e.to_string())?;
        self.persist.saved.remove(name);
        if self.persist.slots.unpin_name(name) {
            self.save_slots();
        }
        Ok(deleted)
    }

    /// Drops everything keyed by the removed workspace `ws`: its meta (root, last output), its
    /// pending placements and its placed entries, by the `panes` it had.
    pub(super) fn forget_workspace(&mut self, ws: WorkspaceId, panes: &[PaneId]) {
        self.persist.workspace.meta.remove(&ws);
        self.persist
            .placement
            .pending
            .retain(|_, p| !p.target.lands_in(ws, panes));
        for pane in panes {
            self.persist.placement.placed.remove(pane);
        }
    }

    /// Removes every ephemeral workspace that [`ephemeral_removals`] selects (empty, nothing
    /// pending, not its output's only workspace), forgetting its meta (and so its flag). It goes
    /// through [`Self::remove_workspace`] with [`Teardown::Discard`]: the selection already passes
    /// every refusal, and an empty workspace ends no window, so no close hook ever runs.
    pub(crate) fn prune_ephemeral(&mut self) {
        let removals = ephemeral_removals(
            &self.layout.world,
            |ws| self.persist.workspace.is_ephemeral(ws),
            |ws| self.persist.placement.lands_in(&self.layout.world, ws),
        );
        for ws in removals {
            match self.remove_workspace(ws, Teardown::Discard) {
                Ok(_) => info!(?ws, "ephemeral workspace emptied; removed"),
                Err(Refusal::Model(err)) => debug!(%err, ?ws, "ephemeral workspace kept"),
                Err(_) => {}
            }
        }
    }

    /// Moves the focused output's active workspace to another output (`move-workspace-to-output`): a
    /// signed step along the screen order (wraps) or the neighbour in a direction (no wrap). No-op with
    /// nothing to move to; refused on the source's last workspace.
    pub(crate) fn move_active_workspace_to_output(&mut self, step: OutputStep) {
        let world = &self.layout.world;
        let source = world.focused_output();
        let target = match step {
            OutputStep::Delta(delta) => {
                World::shifted_output(&world.spatial_order(), source, delta)
            }
            OutputStep::Dir(dir) => world.neighbour(source, dir),
        };
        let Some(target) = target else {
            debug!(
                ?step,
                "move-workspace-to-output: no eligible output; ignoring"
            );
            return;
        };
        let ws = world.active_workspace_id();
        if let Err(err) = self.with_model(|w| w.move_workspace_to_output(ws, target)) {
            info!(%err, ?ws, "move-workspace-to-output refused");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(n: u64) -> OutputId {
        OutputId::from_raw(n)
    }

    #[test]
    fn run_on_uses_live_refuses_saved_and_invalid_and_creates_the_rest() {
        let one = World::new("one").active_workspace_id();
        let saved: HashSet<String> = ["kept".to_string(), "one".to_string()].into();
        let ok = || Ok(());
        // Live (on any output) wins, even when also saved.
        assert_eq!(run_on_target("one", Some(one), &saved, ok()), Ok(Some(one)));
        assert_eq!(
            run_on_target("kept", None, &saved, ok()),
            Err("saved workspace kept exists".to_string())
        );
        assert_eq!(
            run_on_target("a/b", None, &saved, Err("invalid name".into())),
            Err("invalid name".to_string())
        );
        assert_eq!(run_on_target("scratch", None, &saved, ok()), Ok(None));
    }

    #[test]
    fn an_emptied_ephemeral_workspace_is_removed_unless_it_is_the_last() {
        let mut world = World::new("one");
        let out = world.focused_output();
        let single = crucible_layout::WorkspaceLayout::single(());
        let (scratch, _) = world.insert_workspace(out, "scratch", &single).unwrap();
        world.insert_workspace(out, "plain", &single).unwrap();
        let eph = |ws| ws == scratch;
        // Pending (its window has not mapped yet): kept.
        assert!(ephemeral_removals(&world, eph, |_| true).is_empty());
        // Holding a window: kept.
        let pane = world.workspace(scratch).unwrap().focused_pane;
        let w = world.open_window_at(pane, 0).unwrap();
        assert!(ephemeral_removals(&world, eph, |_| false).is_empty());
        // Emptied with nothing pending: removed; a non-ephemeral empty one never is.
        world.close_window(w).unwrap();
        assert_eq!(ephemeral_removals(&world, eph, |_| false), [scratch]);
        // Its output's only workspace: kept.
        let lone = World::new("scratch");
        let only = lone.active_workspace_id();
        assert!(ephemeral_removals(&lone, |ws| ws == only, |_| false).is_empty());
    }

    #[test]
    fn ephemeral_flag_lives_in_the_meta_and_goes_with_it() {
        let mut state = WorkspaceState::default();
        let ws = World::new("one").active_workspace_id();
        assert!(!state.is_ephemeral(ws));
        state.set_ephemeral(ws);
        assert!(state.is_ephemeral(ws));
        // `forget_workspace` drops the meta on removal, and with it the flag.
        state.meta.remove(&ws);
        assert!(!state.is_ephemeral(ws));
    }

    fn last(map: &HashMap<WorkspaceId, WorkspaceMeta>, ws: WorkspaceId) -> Option<&str> {
        map.get(&ws).and_then(|m| m.last_output.as_deref())
    }

    #[test]
    fn note_last_viewed_records_only_active_workspaces() {
        let mut map = HashMap::new();
        let (a, b) = (WorkspaceId::from_raw(1), WorkspaceId::from_raw(2));
        note_last_viewed(&mut map, &[(oid(1), a, "DP-1".into())]);
        note_last_viewed(&mut map, &[(oid(1), b, "HDMI-1".into())]);
        assert_eq!(last(&map, a), Some("DP-1"));
        assert_eq!(last(&map, b), Some("HDMI-1"));
    }

    /// Audit E2: a workspace last viewed on A, migrated inactive onto B by A's unplug, still says A
    /// and returns to A once it reconnects.
    #[test]
    fn unplug_migration_keeps_the_last_viewed_output() {
        let mut world = World::new("1");
        let a = world.focused_output();
        let b = world
            .add_output(crucible_layout::Rect::new(1920, 0, 1920, 1080), "2")
            .unwrap();
        let on_a = world.active_workspace_id();
        let on_b = world.output(b).unwrap().active_workspace();
        let mut map = HashMap::new();
        let viewed =
            |w: &World, outs: &[(OutputId, &str)]| -> Vec<(OutputId, WorkspaceId, String)> {
                outs.iter()
                    .map(|(o, n)| {
                        (
                            *o,
                            w.output(*o).unwrap().active_workspace(),
                            (*n).to_string(),
                        )
                    })
                    .collect()
            };
        note_last_viewed(&mut map, &viewed(&world, &[(a, "DP-1"), (b, "HDMI-1")]));
        world.remove_output(a).unwrap();
        assert!(world.output(b).unwrap().workspaces().contains(&on_a));
        assert_eq!(world.output(b).unwrap().active_workspace(), on_b);
        note_last_viewed(&mut map, &viewed(&world, &[(b, "HDMI-1")]));
        assert_eq!(last(&map, on_a), Some("DP-1"));
        // A reconnects as a fresh model output; the record (output = DP-1) targets it.
        let a2 = world
            .add_output(crucible_layout::Rect::new(0, 0, 1920, 1080), "3")
            .unwrap();
        let connected = vec![("HDMI-1".to_string(), b), ("DP-1".to_string(), a2)];
        assert_eq!(restore_target(last(&map, on_a), &connected, b), a2);
    }
}
