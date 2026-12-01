//! Frame pacing for `wp_fifo_v1` and `wp_presentation` (plan 56).
//!
//! Every applied content update that carries a still-current fifo barrier or presentation
//! feedback is **registered** at apply time (the compositor commit handler) with a deadline of
//! [`DEADLINE`] after apply. It is resolved exactly once, by whichever comes first:
//! - **presented**: a frame whose render element states show its surface contributing (not
//!   `Skipped`) reaches the screen (DRM flip; winit: a successful submit). The barrier is
//!   signalled and the feedback gets `presented`.
//! - **superseded**: a newer update is applied on the same surface. The feedback gets
//!   `discarded`; a barrier the newer update still carries moves to the newer entry, and one the
//!   newer update no longer carries was signalled by Smithay's managed cache and is only dropped.
//! - **deadline**: barrier signalled, feedback `discarded` (hidden, unmapped or powered-off
//!   surfaces fall back to about one update per second).
//!
//! Rendering or queueing never resolves an update. Each DRM frame carries a [`FrameRecord`] of the
//! updates it included, in a per-CRTC [`FrameSlots`] side record mirroring Smithay's
//! pending/queued frames; a replacement of the queued frame takes over the replaced record's
//! entries it still includes (it selects them itself), the rest stay registered. An empty render
//! resolves the updates it included only when no frame is pending or queued, at the next refresh
//! boundary. The deadline timer is armed only while the registry is non-empty.
//!
//! The decision logic ([`Registry`], [`FrameSlots`], the deadline timer's arming) is Smithay-free and unit
//! tested; the Smithay glue on [`CrucibleState`] signals barriers, sends feedback events and calls
//! `blocker_cleared` once per affected client.

use std::collections::HashMap;
use std::time::Duration;

use smithay::{
    output::Output,
    reexports::{
        calloop::{
            RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::{Resource, protocol::wl_surface::WlSurface},
    },
    utils::IsAlive,
    wayland::{
        compositor::{Barrier, CompositorHandler, with_states},
        fifo::FifoBarrierCachedState,
        presentation::{PresentationFeedbackCachedState, PresentationFeedbackCallback, Refresh},
    },
};

use crate::state::{Backend, CrucibleState};

/// How long after apply time a registered update is resolved if no frame presented it.
pub const DEADLINE: Duration = Duration::from_secs(1);

/// The registered updates one frame included (their registry sequence numbers).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameRecord(Vec<u64>);

impl FrameRecord {
    /// Whether the record includes no update.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// One registered content update.
#[derive(Debug)]
struct Entry<S, B, F> {
    seq: u64,
    surface: S,
    barrier: Option<B>,
    feedback: Vec<F>,
    deadline: Duration,
}

/// What a registry operation resolved; the glue acts on it.
#[derive(Debug)]
pub struct Resolution<S, B, F> {
    /// Barriers to signal (with their surface, for `blocker_cleared`).
    pub release: Vec<(S, B)>,
    /// Feedback to report `presented`.
    pub presented: Vec<F>,
    /// Feedback to report `discarded`.
    pub discarded: Vec<F>,
}

impl<S, B, F> Default for Resolution<S, B, F> {
    fn default() -> Self {
        Self {
            release: Vec::new(),
            presented: Vec::new(),
            discarded: Vec::new(),
        }
    }
}

impl<S, B, F> Resolution<S, B, F> {
    /// Whether nothing was resolved.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.release.is_empty() && self.presented.is_empty() && self.discarded.is_empty()
    }
}

/// The update registry: at most one entry per surface (a newer update supersedes the older).
#[derive(Debug)]
pub struct Registry<S, B, F> {
    entries: Vec<Entry<S, B, F>>,
    next_seq: u64,
}

impl<S, B, F> Default for Registry<S, B, F> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            next_seq: 0,
        }
    }
}

impl<S: PartialEq + Clone, B: PartialEq, F> Registry<S, B, F> {
    /// Whether no update is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The earliest deadline, if any update is registered.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        self.entries.iter().map(|e| e.deadline).min()
    }

    /// Registers an update applied on `surface` at `now` carrying `barrier` (still-current and
    /// unsignalled) and `feedback`. Supersedes the surface's previous entry: its feedback is
    /// discarded; its barrier moves to the new entry (keeping the earlier deadline) when the new
    /// update still carries the same barrier, else it is returned for release (the managed cache
    /// has normally signalled it already).
    pub fn register(
        &mut self,
        surface: S,
        barrier: Option<B>,
        feedback: Vec<F>,
        now: Duration,
    ) -> Resolution<S, B, F> {
        let mut out = Resolution::default();
        let mut deadline = now + DEADLINE;
        let mut barrier = barrier;
        if let Some(pos) = self.entries.iter().position(|e| e.surface == surface) {
            let old = self.entries.remove(pos);
            out.discarded.extend(old.feedback);
            if let Some(old_barrier) = old.barrier {
                if barrier.as_ref() == Some(&old_barrier) {
                    deadline = deadline.min(old.deadline);
                    barrier = Some(old_barrier);
                } else {
                    out.release.push((old.surface, old_barrier));
                }
            }
        }
        if barrier.is_some() || !feedback.is_empty() {
            let seq = self.next_seq;
            self.next_seq += 1;
            self.entries.push(Entry {
                seq,
                surface,
                barrier,
                feedback,
                deadline,
            });
        }
        out
    }

    /// The record of a frame: every registered update whose surface `contributes` to it.
    pub fn select(&self, contributes: impl Fn(&S) -> bool) -> FrameRecord {
        FrameRecord(
            self.entries
                .iter()
                .filter(|e| contributes(&e.surface))
                .map(|e| e.seq)
                .collect(),
        )
    }

    /// Resolves the record's still-registered updates as presented.
    pub fn present(&mut self, record: &FrameRecord) -> Resolution<S, B, F> {
        self.take_where(|e| record.0.contains(&e.seq), true)
    }

    /// Resolves every update whose deadline is at or before `now` (feedback discarded).
    pub fn expire(&mut self, now: Duration) -> Resolution<S, B, F> {
        self.take_where(|e| e.deadline <= now, false)
    }

    /// Resolves (feedback discarded) the updates of surfaces that are no longer `alive`.
    pub fn drop_dead(&mut self, alive: impl Fn(&S) -> bool) -> Resolution<S, B, F> {
        self.take_where(|e| !alive(&e.surface), false)
    }

    fn take_where(
        &mut self,
        pick: impl Fn(&Entry<S, B, F>) -> bool,
        presented: bool,
    ) -> Resolution<S, B, F> {
        let mut out = Resolution::default();
        let (taken, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.entries)
            .into_iter()
            .partition(|e| pick(e));
        self.entries = kept;
        for e in taken {
            if presented {
                out.presented.extend(e.feedback);
            } else {
                out.discarded.extend(e.feedback);
            }
            if let Some(b) = e.barrier {
                out.release.push((e.surface, b));
            }
        }
        out
    }
}

/// The id of one queued DRM frame: the frame's Smithay user data, so `frame_submitted` names the
/// frame that flipped. Drawn from one compositor-wide counter that is never reset (shared by every
/// surface, so it is monotonic per surface too); a [`PresentGate`](crate::present_gate::PresentGate)
/// arm's floor is the counter's next value at arm time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FrameId(pub u64);

/// The compositor-wide [`FrameId`] counter.
#[derive(Debug, Default)]
pub struct FrameIds {
    next: u64,
}

impl FrameIds {
    /// Assigns the next id.
    pub fn next_id(&mut self) -> FrameId {
        let id = FrameId(self.next);
        self.next += 1;
        id
    }

    /// The id the next queued frame will get (an arm's floor).
    #[must_use]
    pub fn floor(&self) -> FrameId {
        FrameId(self.next)
    }
}

/// What Smithay's `frame_submitted` returned for a completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Submitted {
    /// `Ok(Some(id))`: the pending frame `id` flipped.
    Flipped(FrameId),
    /// `Ok(None)`: nothing was pending.
    Nothing,
    /// `Err`: the pending frame flipped, and its queued successor failed to submit and was lost.
    Failed,
}

/// What [`FrameSlots::complete`] decided.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Completion {
    /// The frame that reached the screen, if the mirror held it.
    pub presented: Option<(FrameId, FrameRecord)>,
    /// A stale completion (slots emptied under an in-flight flip) was absorbed: nothing was
    /// presented; the caller resets the compositor's buffers so the next render repaints in full.
    pub absorbed: bool,
    /// The outcome contradicts the mirror (the caller asserts and warns); the mirror resynchronised.
    pub breach: bool,
}

/// Per-output mirror of Smithay's two DRM frame slots (`queue_frame` / `frame_submitted` /
/// `clear`), each holding the frame's [`FrameId`] and [`FrameRecord`], plus an empty render's held
/// record.
///
/// **Unconfirmed**: an operation that may have emptied Smithay's slots while the mirror was
/// non-empty (a successful DPMS-off `clear()`, `initialize_output` on another CRTC of the device,
/// the device reset, a CRTC reused after its surface was dropped mid-flip) leaves the mirror
/// unconfirmed. Nothing is queued then, and the next completion settles it exactly: `Flipped` of
/// the pending id or `Failed` mean the slots were intact; `Nothing` means they were emptied and
/// this is the in-flight flip's stale completion, absorbed with nothing presented.
#[derive(Debug, Default)]
pub struct FrameSlots {
    /// Submitted, waiting for its flip.
    pending: Option<(FrameId, FrameRecord)>,
    /// Queued behind `pending`; a later queue replaces it.
    queued: Option<(FrameId, FrameRecord)>,
    /// Included by an empty render with nothing pending or queued: resolved at the next refresh.
    held: Option<FrameRecord>,
    /// Smithay's slots may have been emptied under an in-flight flip (see the type docs).
    unconfirmed: bool,
}

impl FrameSlots {
    /// A mirror for a surface created on a CRTC whose previous surface was dropped with a flip in
    /// flight: that flip's completion is still outstanding and is absorbed when it arrives.
    #[must_use]
    pub fn awaiting_stale() -> Self {
        Self {
            unconfirmed: true,
            ..Self::default()
        }
    }

    /// Whether the mirror is unconfirmed (queue nothing until the next completion).
    #[must_use]
    pub fn is_unconfirmed(&self) -> bool {
        self.unconfirmed
    }

    /// A frame `id` carrying `record` was queued successfully. With nothing pending Smithay submits
    /// it at once; otherwise it replaces any queued frame. The replacement's record was selected
    /// from the registry, so it already holds every entry of the replaced record it still
    /// includes; the replaced record's other entries stay registered, unresolved.
    pub fn queued(&mut self, id: FrameId, record: FrameRecord) {
        debug_assert!(!self.unconfirmed, "queued on an unconfirmed mirror");
        if self.pending.is_none() {
            self.pending = Some((id, record));
        } else {
            self.queued = Some((id, record));
        }
    }

    /// A completion arrived with `outcome` (see the type docs and [`Completion`]).
    pub fn complete(&mut self, outcome: Submitted) -> Completion {
        let unconfirmed = std::mem::take(&mut self.unconfirmed);
        let pending_id = self.pending.as_ref().map(|(id, _)| *id);
        match outcome {
            // The pending frame flipped (also when unconfirmed: `Err` implies a pending frame, so
            // the slots were intact); its queued successor was lost (B2).
            Submitted::Failed => {
                self.queued = None;
                Completion {
                    presented: self.pending.take(),
                    ..Completion::default()
                }
            }
            Submitted::Flipped(id) if pending_id == Some(id) => {
                let presented = self.pending.take();
                self.pending = self.queued.take();
                Completion {
                    presented,
                    ..Completion::default()
                }
            }
            Submitted::Nothing if unconfirmed => {
                self.pending = None;
                self.queued = None;
                Completion {
                    absorbed: true,
                    ..Completion::default()
                }
            }
            Submitted::Nothing if pending_id.is_none() && self.queued.is_none() => {
                Completion::default()
            }
            // Breach: present the record `id` names if the mirror holds it, drop the rest.
            Submitted::Flipped(id) => {
                let presented = [self.pending.take(), self.queued.take()]
                    .into_iter()
                    .flatten()
                    .find(|(held, _)| *held == id);
                Completion {
                    presented,
                    breach: true,
                    ..Completion::default()
                }
            }
            Submitted::Nothing => {
                self.pending = None;
                self.queued = None;
                Completion {
                    breach: true,
                    ..Completion::default()
                }
            }
        }
    }

    /// Whether a frame is pending or queued, or the mirror is unconfirmed (render reschedules on
    /// the completion either way).
    #[must_use]
    pub fn has_frame(&self) -> bool {
        self.pending.is_some() || self.queued.is_some() || self.unconfirmed
    }

    /// An empty render included `record`: it is held for the next refresh boundary only when no
    /// frame is pending or queued (else the next render after the flip selects it again).
    pub fn rendered_empty(&mut self, record: FrameRecord) {
        if self.has_frame() || record.is_empty() {
            return;
        }
        match &mut self.held {
            Some(held) => {
                for seq in record.0 {
                    if !held.0.contains(&seq) {
                        held.0.push(seq);
                    }
                }
            }
            None => self.held = Some(record),
        }
    }

    /// Takes the held record at the refresh boundary.
    pub fn take_held(&mut self) -> Option<FrameRecord> {
        self.held.take()
    }

    /// A successful DPMS-off `clear()`: Smithay dropped both slots and the scanout. The queued
    /// record and the held record are forgotten at once; a pending record is kept unconfirmed, so
    /// its flip's completion is absorbed. The updates stay registered.
    pub fn cleared(&mut self) {
        self.queued = None;
        self.held = None;
        if self.pending.is_some() {
            self.unconfirmed = true;
        }
    }

    /// An operation that may have emptied Smithay's slots and replaced the scanout of this CRTC
    /// (`initialize_output` of another CRTC of the device, the device reset): a non-empty mirror
    /// becomes unconfirmed (an empty one has no flip in flight), and the held record is
    /// invalidated. The updates stay registered.
    pub fn slots_may_be_cleared(&mut self) {
        self.held = None;
        if self.pending.is_some() || self.queued.is_some() {
            self.unconfirmed = true;
        }
    }

    /// Whether the mirror is non-empty, i.e. a completion is still outstanding on the CRTC (a
    /// surface dropped in this state leaves it to the CRTC's next surface).
    #[must_use]
    pub fn completion_outstanding(&self) -> bool {
        self.pending.is_some() || self.queued.is_some() || self.unconfirmed
    }
}

/// The deadline timer's source token: present exactly while a timer source is inserted. The
/// callback takes it (its source is dropped on return) and re-syncs, which re-arms a fresh source
/// while updates remain; generic so the arming discipline is unit-testable.
#[derive(Debug)]
struct DeadlineTimer<T>(Option<T>);

impl<T> Default for DeadlineTimer<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> DeadlineTimer<T> {
    /// Arms (`insert`) when the registry is non-empty and nothing is armed; disarms (`remove`)
    /// when it emptied.
    fn sync(&mut self, registry_empty: bool, insert: impl FnOnce() -> T, remove: impl FnOnce(T)) {
        match (self.0.is_some(), registry_empty) {
            (false, false) => self.0 = Some(insert()),
            (true, true) => {
                if let Some(token) = self.0.take() {
                    remove(token);
                }
            }
            _ => {}
        }
    }

    /// The callback fired: its source is dropped when it returns `Drop`.
    fn fired(&mut self) {
        self.0 = None;
    }
}

/// The compositor's frame-pacing state: the registry and its deadline timer.
#[derive(Debug, Default)]
pub struct FramePacing {
    registry: Registry<WlSurface, Barrier, PresentationFeedbackCallback>,
    timer: DeadlineTimer<RegistrationToken>,
    /// The compositor-wide DRM [`FrameId`] counter (udev; never reset).
    frame_ids: FrameIds,
}

impl FramePacing {
    /// The record of a frame whose render element states are `states`: registered updates on
    /// surfaces it rendered (absent and `Skipped` elements excluded).
    pub fn select(
        &self,
        states: &smithay::backend::renderer::element::RenderElementStates,
    ) -> FrameRecord {
        self.registry.select(|s| states.element_was_presented(s))
    }

    /// Assigns the next [`FrameId`] (a frame about to be queued).
    pub fn next_frame_id(&mut self) -> FrameId {
        self.frame_ids.next_id()
    }

    /// The next [`FrameId`] to be assigned: a gate arm's floor.
    #[must_use]
    pub fn frame_id_floor(&self) -> FrameId {
        self.frame_ids.floor()
    }
}

/// An output's frame duration from its current mode (`None` without a mode or with a zero or
/// negative refresh).
#[must_use]
pub fn output_frame_duration(output: &Output) -> Option<Duration> {
    output
        .current_mode()
        .and_then(|mode| frame_duration_from_mhz(mode.refresh))
}

/// The frame duration of a refresh rate in mHz (`None` unless positive).
#[must_use]
pub fn frame_duration_from_mhz(refresh_mhz: i32) -> Option<Duration> {
    (refresh_mhz > 0).then(|| Duration::from_secs_f64(1_000f64 / f64::from(refresh_mhz)))
}

/// How a presentation is reported: output, time, refresh, sequence and flags.
pub struct Presented<'a> {
    /// The output the frame reached.
    pub output: &'a Output,
    /// Presentation time on the monotonic clock.
    pub time: Duration,
    /// The output's refresh.
    pub refresh: Refresh,
    /// The vblank sequence (0 when unknown).
    pub seq: u64,
    /// Presentation flags (none on winit).
    pub flags: wp_presentation_feedback::Kind,
}

impl<'a> Presented<'a> {
    /// A presentation with no vblank behind it (winit's submit, a held record at the refresh
    /// boundary): sequence 0, no flags, the refresh from `frame` when known.
    #[must_use]
    pub fn unsynced(output: &'a Output, time: Duration, frame: Option<Duration>) -> Self {
        Self {
            output,
            time,
            refresh: frame.map_or(Refresh::Unknown, Refresh::fixed),
            seq: 0,
            flags: wp_presentation_feedback::Kind::empty(),
        }
    }
}

type SmithayResolution = Resolution<WlSurface, Barrier, PresentationFeedbackCallback>;

impl<B: Backend + 'static> CrucibleState<B> {
    /// Commit-handler hook: registers the update just applied on `surface`.
    pub(crate) fn frame_pacing_commit(&mut self, surface: &WlSurface) {
        let (barrier, feedback) = with_states(surface, |states| {
            let barrier = states
                .cached_state
                .get::<FifoBarrierCachedState>()
                .current()
                .barrier
                .clone()
                .filter(|b| !b.is_signaled());
            let feedback = std::mem::take(
                &mut states
                    .cached_state
                    .get::<PresentationFeedbackCachedState>()
                    .current()
                    .callbacks,
            );
            (barrier, feedback)
        });
        let now: Duration = self.clock.now().into();
        let mut res = self
            .frame_pacing
            .registry
            .register(surface.clone(), barrier, feedback, now);
        let dead = self.frame_pacing.registry.drop_dead(|s| s.alive());
        res.release.extend(dead.release);
        res.discarded.extend(dead.discarded);
        self.frame_pacing_apply(res, None);
        self.frame_pacing_sync_timer();
    }

    /// A surface was destroyed: resolve its update.
    pub(crate) fn frame_pacing_destroyed(&mut self, surface: &WlSurface) {
        let res = self.frame_pacing.registry.drop_dead(|s| s != surface);
        self.frame_pacing_apply(res, None);
        self.frame_pacing_sync_timer();
    }

    /// A frame carrying `record` reached the screen.
    pub(crate) fn frame_pacing_present(&mut self, record: &FrameRecord, presented: Presented<'_>) {
        if record.is_empty() {
            return;
        }
        let res = self.frame_pacing.registry.present(record);
        self.frame_pacing_apply(res, Some(presented));
        self.frame_pacing_sync_timer();
    }

    /// Signals barriers, sends feedback events, then `blocker_cleared` once per affected client
    /// (no layer-map guard is held here; it can re-enter the commit handler).
    fn frame_pacing_apply(&mut self, res: SmithayResolution, presented: Option<Presented<'_>>) {
        if res.is_empty() {
            return;
        }
        let mut clients = HashMap::new();
        for (surface, barrier) in res.release {
            if barrier.is_signaled() {
                continue;
            }
            barrier.signal();
            if let Some(client) = surface.client() {
                clients.insert(client.id(), client);
            }
        }
        match presented {
            Some(p) => {
                for f in res.presented {
                    f.presented(p.output, p.time, p.refresh, p.seq, p.flags);
                }
            }
            None => res.presented.into_iter().for_each(|f| f.discarded()),
        }
        res.discarded.into_iter().for_each(|f| f.discarded());
        let dh = self.display_handle.clone();
        for client in clients.into_values() {
            self.client_compositor_state(&client)
                .blocker_cleared(self, &dh);
        }
    }

    /// Arms the deadline timer when the registry became non-empty, removes it when it emptied.
    fn frame_pacing_sync_timer(&mut self) {
        let empty = self.frame_pacing.registry.is_empty();
        let now: Duration = self.clock.now().into();
        let wait = self
            .frame_pacing
            .registry
            .next_deadline()
            .map_or(DEADLINE, |d| {
                d.saturating_sub(now).max(Duration::from_millis(1))
            });
        let handle = self.handle.clone();
        self.frame_pacing.timer.sync(
            empty,
            || {
                handle
                    .insert_source(Timer::from_duration(wait), |_, _, data| {
                        data.frame_pacing_deadline()
                    })
                    .expect("failed to insert the frame-pacing deadline timer")
            },
            |token| handle.remove(token),
        );
    }

    /// The deadline timer fired: resolve expired and dead updates; this source is dropped and the
    /// re-sync arms a fresh one while updates remain.
    fn frame_pacing_deadline(&mut self) -> TimeoutAction {
        self.frame_pacing.timer.fired();
        let now: Duration = self.clock.now().into();
        let mut res = self.frame_pacing.registry.expire(now);
        let dead = self.frame_pacing.registry.drop_dead(|s| s.alive());
        res.release.extend(dead.release);
        res.discarded.extend(dead.discarded);
        self.frame_pacing_apply(res, None);
        self.frame_pacing_sync_timer();
        TimeoutAction::Drop
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Reg = Registry<u32, &'static str, &'static str>;
    const T0: Duration = Duration::from_millis(100);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn updates_without_barrier_or_feedback_are_not_registered() {
        let mut r = Reg::default();
        assert!(r.register(1, None, vec![], T0).is_empty());
        assert!(r.is_empty());
    }

    #[test]
    fn presentation_releases_barrier_and_presents_feedback() {
        let mut r = Reg::default();
        r.register(1, Some("b1"), vec!["f1"], T0);
        let rec = r.select(|_| true);
        let res = r.present(&rec);
        assert_eq!(res.release, vec![(1, "b1")]);
        assert_eq!(res.presented, vec!["f1"]);
        assert!(res.discarded.is_empty());
        assert!(r.is_empty());
        // A second flip of the same record resolves nothing more (one terminal event).
        assert!(r.present(&rec).is_empty());
    }

    #[test]
    fn supersession_discards_feedback_even_without_new_request() {
        let mut r = Reg::default();
        r.register(1, None, vec!["f1"], T0);
        let res = r.register(1, None, vec![], ms(200));
        assert_eq!(res.discarded, vec!["f1"]);
        assert!(r.is_empty());
    }

    #[test]
    fn supersession_carries_a_still_current_barrier_with_its_deadline() {
        let mut r = Reg::default();
        r.register(1, Some("b1"), vec![], T0);
        let res = r.register(1, Some("b1"), vec!["f2"], ms(600));
        assert!(res.is_empty());
        assert_eq!(r.next_deadline(), Some(T0 + DEADLINE));
    }

    #[test]
    fn supersession_by_a_new_barrier_drops_the_replaced_one_for_release() {
        let mut r = Reg::default();
        r.register(1, Some("b1"), vec![], T0);
        let res = r.register(1, Some("b2"), vec![], ms(200));
        assert_eq!(res.release, vec![(1, "b1")]);
        assert_eq!(r.next_deadline(), Some(ms(200) + DEADLINE));
    }

    #[test]
    fn deadline_releases_barrier_and_discards_feedback() {
        let mut r = Reg::default();
        r.register(1, Some("b1"), vec!["f1"], T0);
        r.register(2, Some("b2"), vec![], ms(500));
        assert!(r.expire(T0 + DEADLINE - ms(1)).is_empty());
        let res = r.expire(T0 + DEADLINE);
        assert_eq!(res.release, vec![(1, "b1")]);
        assert_eq!(res.discarded, vec!["f1"]);
        assert_eq!(r.next_deadline(), Some(ms(500) + DEADLINE));
    }

    #[test]
    fn record_selects_only_contributing_surfaces() {
        // Surface 2 is `Skipped` (or absent) in the frame's render element states.
        let mut r = Reg::default();
        r.register(1, Some("b1"), vec![], T0);
        r.register(2, Some("b2"), vec![], T0);
        let rec = r.select(|s| *s == 1);
        let res = r.present(&rec);
        assert_eq!(res.release, vec![(1, "b1")]);
        assert!(!r.is_empty());
    }

    #[test]
    fn superseded_entry_in_a_record_is_not_presented() {
        let mut r = Reg::default();
        r.register(1, None, vec!["f1"], T0);
        let rec = r.select(|_| true);
        r.register(1, None, vec!["f2"], ms(200));
        let res = r.present(&rec);
        assert!(res.is_empty());
    }

    #[test]
    fn dead_surfaces_are_dropped() {
        let mut r = Reg::default();
        r.register(1, Some("b1"), vec!["f1"], T0);
        r.register(2, Some("b2"), vec![], T0);
        let res = r.drop_dead(|s| *s != 1);
        assert_eq!(res.release, vec![(1, "b1")]);
        assert_eq!(res.discarded, vec!["f1"]);
    }

    fn id(n: u64) -> FrameId {
        FrameId(n)
    }

    fn rec(seqs: &[u64]) -> FrameRecord {
        FrameRecord(seqs.to_vec())
    }

    fn presented(c: &Completion) -> Option<FrameId> {
        c.presented.as_ref().map(|(id, _)| *id)
    }

    #[test]
    fn queue_without_pending_submits_and_flip_returns_it() {
        let mut slots = FrameSlots::default();
        slots.queued(id(0), rec(&[1]));
        assert!(slots.has_frame());
        let c = slots.complete(Submitted::Flipped(id(0)));
        assert_eq!(c.presented, Some((id(0), rec(&[1]))));
        assert!(!c.breach && !c.absorbed);
        assert!(!slots.has_frame());
        // A completion over an empty confirmed mirror is a no-op, not a breach.
        assert_eq!(slots.complete(Submitted::Nothing), Completion::default());
    }

    #[test]
    fn replacement_takes_over_and_leaves_replaced_entries_registered() {
        let mut r = Reg::default();
        r.register(1, Some("b1"), vec![], T0);
        r.register(2, Some("b2"), vec![], T0);
        let mut slots = FrameSlots::default();
        slots.queued(id(0), rec(&[])); // pending
        slots.queued(id(1), r.select(|_| true)); // queued: both surfaces
        // Replacement renders only surface 1: it keeps 1, surface 2 stays registered.
        slots.queued(id(2), r.select(|s| *s == 1));
        assert_eq!(
            presented(&slots.complete(Submitted::Flipped(id(0)))),
            Some(id(0))
        );
        let (_, record) = slots
            .complete(Submitted::Flipped(id(2)))
            .presented
            .expect("the replacement was submitted");
        let res = r.present(&record);
        assert_eq!(res.release, vec![(1, "b1")]);
        assert_eq!(r.select(|_| true), FrameRecord(vec![1]));
    }

    #[test]
    fn failed_submit_presents_the_flipped_frame_and_drops_its_lost_successor() {
        // Submit A, queue B, queue C (replaces B), A flips (C submitted), queue D; `Err` at C's
        // vblank: C flipped and is presented, D was lost, B is never presented.
        let mut slots = FrameSlots::default();
        slots.queued(id(0), rec(&[10]));
        slots.queued(id(1), rec(&[11]));
        slots.queued(id(2), rec(&[12]));
        assert_eq!(
            presented(&slots.complete(Submitted::Flipped(id(0)))),
            Some(id(0))
        );
        slots.queued(id(3), rec(&[13]));
        let c = slots.complete(Submitted::Failed);
        assert_eq!(c.presented, Some((id(2), rec(&[12]))));
        assert!(!c.breach);
        assert!(
            !slots.has_frame(),
            "D is dropped; its updates stay registered"
        );
    }

    #[test]
    fn flip_promotes_the_queued_frame_and_a_mismatch_resynchronises() {
        let mut slots = FrameSlots::default();
        slots.queued(id(0), rec(&[1]));
        slots.queued(id(1), rec(&[2]));
        assert_eq!(
            presented(&slots.complete(Submitted::Flipped(id(0)))),
            Some(id(0))
        );
        assert!(slots.has_frame(), "the queued frame is pending now");
        assert_eq!(
            presented(&slots.complete(Submitted::Flipped(id(1)))),
            Some(id(1))
        );
        // A mismatched id: breach; the held record it names presents, the rest are dropped.
        slots.queued(id(2), rec(&[3]));
        slots.queued(id(3), rec(&[4]));
        let c = slots.complete(Submitted::Flipped(id(3)));
        assert!(c.breach);
        assert_eq!(presented(&c), Some(id(3)));
        assert!(!slots.has_frame());
        // `Ok(None)` over a confirmed non-empty mirror: breach, cleared, nothing presented.
        slots.queued(id(4), rec(&[5]));
        let c = slots.complete(Submitted::Nothing);
        assert!(c.breach && c.presented.is_none() && !c.absorbed);
        assert!(!slots.has_frame());
    }

    #[test]
    fn a_stale_completion_after_dpms_off_is_absorbed_then_rendering_resumes() {
        let mut slots = FrameSlots::default();
        slots.queued(id(0), rec(&[1]));
        slots.queued(id(1), rec(&[2]));
        slots.cleared(); // DPMS off with a flip in flight; the queued frame is gone at once
        assert!(slots.is_unconfirmed() && slots.has_frame());
        // (wake) the in-flight flip's completion finds Smithay's slots empty: absorbed.
        let c = slots.complete(Submitted::Nothing);
        assert!(c.absorbed && !c.breach && c.presented.is_none());
        assert!(!slots.is_unconfirmed() && !slots.has_frame());
        // The next (full) render queues and presents normally.
        slots.queued(id(2), rec(&[1, 2]));
        assert_eq!(
            presented(&slots.complete(Submitted::Flipped(id(2)))),
            Some(id(2))
        );
        // `Err` on an unconfirmed surface: the slots were intact; the pending frame presents.
        slots.queued(id(3), rec(&[3]));
        slots.queued(id(4), rec(&[4]));
        slots.slots_may_be_cleared();
        let c = slots.complete(Submitted::Failed);
        assert_eq!(presented(&c), Some(id(3)));
        assert!(!c.breach && !slots.has_frame());
    }

    #[test]
    fn a_surface_on_a_crtc_dropped_mid_flip_absorbs_the_old_completion() {
        let mut old = FrameSlots::default();
        old.queued(id(0), rec(&[1]));
        assert!(old.completion_outstanding());
        // The device remembers the CRTC; its next surface starts awaiting the stale completion.
        let mut slots = FrameSlots::awaiting_stale();
        assert!(slots.is_unconfirmed() && slots.has_frame());
        let c = slots.complete(Submitted::Nothing);
        assert!(c.absorbed && c.presented.is_none() && !c.breach);
        slots.queued(id(1), rec(&[2]));
        assert_eq!(
            presented(&slots.complete(Submitted::Flipped(id(1)))),
            Some(id(1))
        );
    }

    #[test]
    fn initialize_output_elsewhere_marks_and_the_next_completion_settles_it() {
        // The lower-bandwidth retry did not run: the slots were intact.
        let mut slots = FrameSlots::default();
        slots.queued(id(0), rec(&[1]));
        slots.queued(id(1), rec(&[2]));
        slots.slots_may_be_cleared();
        assert!(slots.is_unconfirmed());
        assert_eq!(
            presented(&slots.complete(Submitted::Flipped(id(0)))),
            Some(id(0))
        );
        assert!(!slots.is_unconfirmed());
        assert_eq!(
            presented(&slots.complete(Submitted::Flipped(id(1)))),
            Some(id(1))
        );
        // The retry ran: the slots were emptied, the in-flight completion is absorbed.
        slots.queued(id(2), rec(&[3]));
        slots.slots_may_be_cleared();
        let c = slots.complete(Submitted::Nothing);
        assert!(c.absorbed && c.presented.is_none() && !c.breach);
    }

    #[test]
    fn an_empty_mirror_is_never_marked() {
        let mut slots = FrameSlots::default();
        slots.slots_may_be_cleared();
        slots.cleared();
        assert!(!slots.is_unconfirmed() && !slots.has_frame());
        assert!(!slots.completion_outstanding());
    }

    #[test]
    fn held_records_are_invalidated_by_slot_clearing_operations() {
        let mut r = Reg::default();
        r.register(1, Some("b1"), vec![], T0);
        // `initialize_output` on another CRTC of the device.
        let mut slots = FrameSlots::default();
        slots.rendered_empty(r.select(|_| true));
        slots.slots_may_be_cleared();
        assert_eq!(slots.take_held(), None);
        assert!(!slots.is_unconfirmed(), "an empty mirror is not marked");
        assert_eq!(r.select(|_| true), rec(&[0]), "the update stays registered");
        // DPMS off before the refresh callback: nothing is reported presented.
        slots.rendered_empty(r.select(|_| true));
        slots.cleared();
        assert_eq!(slots.take_held(), None);
        assert!(!r.is_empty());
    }

    #[test]
    fn empty_render_holds_only_with_nothing_pending() {
        let mut slots = FrameSlots::default();
        slots.queued(id(0), rec(&[7]));
        slots.rendered_empty(rec(&[1]));
        assert_eq!(slots.take_held(), None);
        slots.complete(Submitted::Flipped(id(0)));
        slots.rendered_empty(rec(&[1]));
        slots.rendered_empty(rec(&[1, 2]));
        assert_eq!(slots.take_held(), Some(rec(&[1, 2])));
        assert_eq!(slots.take_held(), None);
        // Nothing is held while unconfirmed either.
        let mut slots = FrameSlots::awaiting_stale();
        slots.rendered_empty(rec(&[1]));
        assert_eq!(slots.take_held(), None);
    }

    #[test]
    fn frame_ids_are_monotonic_and_the_floor_is_the_next_one() {
        let mut ids = FrameIds::default();
        assert_eq!(ids.floor(), id(0));
        assert_eq!(ids.next_id(), id(0));
        assert_eq!(ids.next_id(), id(1));
        assert_eq!(ids.floor(), id(2));
    }

    #[test]
    fn timer_rearms_after_a_fire_and_a_nested_registration_leaves_one_source() {
        use std::cell::Cell;
        let inserted = Cell::new(0u32);
        let removed = Cell::new(0u32);
        let insert = || {
            inserted.set(inserted.get() + 1);
            inserted.get()
        };
        let mut t = DeadlineTimer::default();
        t.sync(true, insert, |_| removed.set(removed.get() + 1));
        assert_eq!(inserted.get(), 0, "an empty registry arms nothing");
        t.sync(false, insert, |_| removed.set(removed.get() + 1));
        t.sync(false, insert, |_| removed.set(removed.get() + 1));
        assert_eq!(inserted.get(), 1, "armed exactly once");
        // The callback fires with updates still pending; during expiry a `blocker_cleared`
        // commit registers another update and syncs (arming a fresh source), then the
        // callback's own re-sync keeps it: one live source.
        t.fired();
        t.sync(false, insert, |_| removed.set(removed.get() + 1));
        t.sync(false, insert, |_| removed.set(removed.get() + 1));
        assert_eq!(inserted.get(), 2);
        assert_eq!(t.0, Some(2));
        // A fire with nothing left re-arms nothing.
        t.fired();
        t.sync(true, insert, |_| removed.set(removed.get() + 1));
        assert_eq!((inserted.get(), removed.get()), (2, 0));
        // Emptying while armed removes the source.
        t.sync(false, insert, |_| removed.set(removed.get() + 1));
        t.sync(true, insert, |_| removed.set(removed.get() + 1));
        assert_eq!((inserted.get(), removed.get(), t.0), (3, 1, None));
    }

    #[test]
    fn an_invalid_refresh_has_no_frame_duration() {
        assert_eq!(frame_duration_from_mhz(0), None);
        assert_eq!(frame_duration_from_mhz(-1), None);
        let d = frame_duration_from_mhz(60_000).expect("60 Hz");
        assert!(d > Duration::from_micros(16_600) && d < Duration::from_micros(16_700));
    }
}
