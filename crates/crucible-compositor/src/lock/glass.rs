//! The glass exception of the screen lock (plan 52): which locker is glass ([`GlassEligibility`]),
//! which layer surfaces are the trusted wallpaper ([`is_trusted_wallpaper`], `WallpaperTrusted`)
//! and the locked frame's element stack ([`glass_stack`]). Everything but the surface tagging is
//! pure and tests without Smithay objects; [`super`] owns the lock machine and rendering.

use smithay::{
    desktop::{LayerSurface, layer_map_for_output},
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point},
    wayland::{compositor::with_states, shell::wlr_layer::Layer},
};

/// The glass eligibility state machine, generic over the lock handle `H` (like [`LockMachine`]) so
/// it tests without Smithay objects.
///
/// A launch is **pending** for the PID of the CDE-spawned glass locker ([`Self::expect`]); the
/// entry is dropped when that spawn is reaped ([`Self::reaped`]) or replaced by a later launch,
/// and is consumed by the first accepted lock whose peer PID equals it ([`Self::accept`]), which
/// binds glass to that lock handle. Every accepted lock first forgets the previous binding, so a
/// replacement locker is glass only if it was itself an eligible spawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlassEligibility<H> {
    pending: Option<u32>,
    bound: Option<H>,
}

impl<H> Default for GlassEligibility<H> {
    fn default() -> Self {
        Self {
            pending: None,
            bound: None,
        }
    }
}

impl<H: PartialEq> GlassEligibility<H> {
    /// A locker launch finished spawning as `pid`: `Some(pid)` for an eligible glass launch,
    /// `None` for an ineligible one or a failed spawn. Replaces any earlier pending entry.
    pub fn launched(&mut self, pid: Option<u32>) {
        self.pending = pid;
    }

    /// The spawn registry reaped `pids`: a pending entry for one of them is dropped.
    pub fn reaped(&mut self, pids: &[u32]) {
        if self.pending.is_some_and(|p| pids.contains(&p)) {
            self.pending = None;
        }
    }

    /// A lock was accepted for `handle` from a client whose peer PID is `peer`: glass is bound to
    /// `handle` only when `peer` is the pending spawn (which is consumed); otherwise the lock is
    /// not glass. Returns whether it is glass.
    pub fn accept(&mut self, peer: Option<u32>, handle: H) -> bool {
        self.bound = None;
        if peer.is_some() && peer == self.pending {
            self.pending = None;
            self.bound = Some(handle);
            return true;
        }
        false
    }

    /// Whether glass is bound to `current`, the pending or confirmed lock handle.
    #[must_use]
    pub fn is_bound(&self, current: Option<&H>) -> bool {
        current.is_some() && self.bound.as_ref() == current
    }
}

/// The per-surface marker of a wallpaper-trusted layer surface; it lives in the surface's data
/// map and so dies with the surface.
#[derive(Debug)]
struct WallpaperTrusted;

/// Whether a new layer surface is wallpaper-trusted: it is on the `Background` layer and its
/// client's executable basename is exactly `swaybg`. The gate guards accidental exposure of
/// another background-layer app on the lock screen, not a hostile same-UID process. **Pure.**
#[must_use]
pub fn is_trusted_wallpaper(
    layer: Layer,
    exe: impl FnOnce() -> Option<std::path::PathBuf>,
) -> bool {
    layer == Layer::Background
        && exe()
            .as_deref()
            .and_then(std::path::Path::file_name)
            .is_some_and(|n| n == "swaybg")
}

/// Tags `surface` wallpaper-trusted (see [`is_trusted_wallpaper`]).
pub fn tag_wallpaper_trusted(surface: &WlSurface) {
    with_states(surface, |states| {
        states
            .data_map
            .insert_if_missing_threadsafe(|| WallpaperTrusted);
    });
}

fn is_wallpaper_tagged(surface: &WlSurface) -> bool {
    with_states(surface, |states| {
        states.data_map.get::<WallpaperTrusted>().is_some()
    })
}

/// The trusted wallpaper surfaces of `output` (Background layer, tagged) with their output-local
/// logical positions.
pub(super) fn wallpaper_layers(output: &Output) -> Vec<(LayerSurface, Point<i32, Logical>)> {
    let map = layer_map_for_output(output);
    map.layers_on(Layer::Background)
        .filter(|l| is_wallpaper_tagged(l.wl_surface()))
        .filter_map(|l| Some((l.clone(), map.layer_geometry(l)?.loc)))
        .collect()
}

/// The locked frame's element list (front-to-back) for one output: the lock surface's `lock`
/// elements, then — only for a glass-bound lock whose lock surface produced at least one
/// element — the trusted `wallpaper` elements beneath. With no lock element the result is empty
/// (black), glass or not. `wallpaper` is only evaluated when needed. **Pure.**
pub fn glass_stack<T>(
    glass_bound: bool,
    mut lock: Vec<T>,
    wallpaper: impl FnOnce() -> Vec<T>,
) -> Vec<T> {
    if glass_bound && !lock.is_empty() {
        lock.extend(wallpaper());
    }
    lock
}

#[cfg(test)]
mod tests {
    use super::{GlassEligibility, Layer, glass_stack, is_trusted_wallpaper};
    use std::path::Path;

    #[test]
    fn a_matching_accept_binds_glass_to_that_lock_only() {
        let mut g: GlassEligibility<u8> = GlassEligibility::default();
        g.launched(Some(100));
        assert!(g.accept(Some(100), 1));
        assert!(g.is_bound(Some(&1)));
        assert!(!g.is_bound(Some(&2)), "bound to the accepted handle");
        assert!(!g.is_bound(None), "no current lock, no glass");
    }

    #[test]
    fn a_peer_pid_mismatch_is_not_glass() {
        let mut g: GlassEligibility<u8> = GlassEligibility::default();
        g.launched(Some(100));
        assert!(!g.accept(Some(101), 1));
        assert!(!g.accept(None, 2), "an unknown peer is never glass");
        assert!(!g.is_bound(Some(&2)));
        // The pending entry survives a foreign locker: the real one can still take the lock.
        assert!(g.accept(Some(100), 3));
        assert!(g.is_bound(Some(&3)));
    }

    #[test]
    fn a_locker_reaped_before_acceptance_is_not_eligible() {
        let mut g: GlassEligibility<u8> = GlassEligibility::default();
        g.launched(Some(100));
        g.reaped(&[7, 100]);
        assert!(!g.accept(Some(100), 1));
        assert!(!g.is_bound(Some(&1)));
        // An unrelated reap leaves the entry alone.
        g.launched(Some(200));
        g.reaped(&[100]);
        assert!(g.accept(Some(200), 2));
    }

    #[test]
    fn a_replacement_lock_is_not_glass_unless_it_was_itself_eligible() {
        let mut g: GlassEligibility<u8> = GlassEligibility::default();
        g.launched(Some(100));
        assert!(g.accept(Some(100), 1));
        // The locker crashed; a replacement (same or new PID) takes the lock without a spawn.
        assert!(!g.accept(Some(100), 2), "the entry was consumed");
        assert!(!g.is_bound(Some(&1)) && !g.is_bound(Some(&2)));
        // A replacement that is itself an eligible spawn is glass.
        g.launched(Some(300));
        assert!(g.accept(Some(300), 3));
        assert!(g.is_bound(Some(&3)));
    }

    #[test]
    fn a_later_launch_replaces_the_pending_entry() {
        let mut g: GlassEligibility<u8> = GlassEligibility::default();
        g.launched(Some(100));
        g.launched(Some(101));
        assert!(!g.accept(Some(100), 1), "replaced");
        assert!(g.accept(Some(101), 2));
        // An ineligible launch (or a failed spawn) clears it.
        g.launched(Some(102));
        g.launched(None);
        assert!(!g.accept(Some(102), 3));
    }

    #[test]
    fn only_a_swaybg_background_surface_is_trusted() {
        let swaybg = || Some(Path::new("/usr/bin/swaybg").to_path_buf());
        assert!(is_trusted_wallpaper(Layer::Background, swaybg));
        assert!(!is_trusted_wallpaper(Layer::Bottom, swaybg));
        assert!(!is_trusted_wallpaper(Layer::Overlay, swaybg));
        // A non-Background layer never reads the client's exe.
        assert!(!is_trusted_wallpaper(Layer::Top, || unreachable!(
            "exe read for a non-Background layer"
        )));
        for exe in [
            "/usr/bin/swaybg2",
            "/usr/bin/swaybg.sh",
            "/x/not-swaybg",
            "/",
        ] {
            assert!(
                !is_trusted_wallpaper(Layer::Background, || Some(Path::new(exe).to_path_buf())),
                "{exe}"
            );
        }
        assert!(!is_trusted_wallpaper(Layer::Background, || None));
    }

    #[test]
    fn the_locked_stack_adds_wallpaper_only_for_glass_with_a_lock_element() {
        let wall = || vec![10, 11];
        // Glass, a lock element, trusted surfaces: lock first, wallpaper beneath.
        assert_eq!(glass_stack(true, vec![1], wall), vec![1, 10, 11]);
        // Glass with no trusted surface: the lock element over black.
        assert_eq!(glass_stack(true, vec![1], Vec::new), vec![1]);
        // Glass but no usable lock element: black, and the wallpaper is never even built.
        assert_eq!(
            glass_stack(true, Vec::<i32>::new(), || unreachable!("no lock element")),
            Vec::<i32>::new()
        );
        // Not glass: exactly today's stack.
        assert_eq!(
            glass_stack(false, vec![1], || unreachable!("not glass")),
            vec![1]
        );
        assert_eq!(
            glass_stack(false, Vec::<i32>::new(), || unreachable!("not glass")),
            Vec::<i32>::new()
        );
    }

    // The presentation rules (every lit output presents a post-acceptance frame, off outputs
    // exempt, a synchronous adoption commit counts, output removal re-evaluates) are the gate's
    // lock arm: `present_gate::tests`.
}
