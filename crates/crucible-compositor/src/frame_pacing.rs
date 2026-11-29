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
//! The decision logic ([`Registry`], [`FrameSlots`], [`timer_plan`]) is Smithay-free and unit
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

/// Per-output side record mirroring Smithay's DRM frame slots (`queue_frame` /
/// `frame_submitted` / `clear`), plus an empty render's held record.
#[derive(Debug, Default)]
pub struct FrameSlots {
    /// Submitted, waiting for its flip.
    pending: Option<FrameRecord>,
    /// Queued behind `pending`; a later queue replaces it.
    queued: Option<FrameRecord>,
    /// Included by an empty render with nothing pending or queued: resolved at the next refresh.
    held: Option<FrameRecord>,
}

impl FrameSlots {
    /// A frame carrying `record` was queued successfully. With nothing pending Smithay submits
    /// it at once; otherwise it replaces any queued frame. The replacement's record was selected
    /// from the registry, so it already holds every entry of the replaced record it still
    /// includes; the replaced record's other entries stay registered, unresolved.
    pub fn queued(&mut self, record: FrameRecord) {
        if self.pending.is_none() {
            self.pending = Some(record);
        } else {
            self.queued = Some(record);
        }
    }

    /// The pending frame flipped: returns its record and submits the queued one (as Smithay's
    /// `frame_submitted` does).
    pub fn flipped(&mut self) -> Option<FrameRecord> {
        let flipped = self.pending.take();
        self.pending = self.queued.take();
        flipped
    }

    /// Whether a frame is pending or queued.
    #[must_use]
    pub fn has_frame(&self) -> bool {
        self.pending.is_some() || self.queued.is_some()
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

    /// Smithay dropped its pending and queued frames (`clear`, a failed flip): forget them; their
    /// updates stay registered.
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// The deadline timer's state.
#[derive(Debug, Default)]
enum TimerState {
    /// No timer source.
    #[default]
    Idle,
    /// A timer source is inserted.
    Armed(RegistrationToken),
    /// Its callback is running (it re-arms or drops itself on return).
    Firing(RegistrationToken),
}

/// What to do with the deadline timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerPlan {
    /// Insert a timer source.
    Arm,
    /// Remove the timer source.
    Disarm,
    /// Leave it as it is.
    Keep,
}

/// The timer decision: armed exactly while the registry is non-empty; while the callback runs
/// it decides itself.
#[must_use]
pub fn timer_plan(armed: bool, firing: bool, registry_empty: bool) -> TimerPlan {
    match (firing, armed, registry_empty) {
        (true, _, _) => TimerPlan::Keep,
        (false, false, false) => TimerPlan::Arm,
        (false, true, true) => TimerPlan::Disarm,
        _ => TimerPlan::Keep,
    }
}

/// The compositor's frame-pacing state: the registry and its deadline timer.
#[derive(Debug, Default)]
pub struct FramePacing {
    registry: Registry<WlSurface, Barrier, PresentationFeedbackCallback>,
    timer: TimerState,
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
        let (armed, firing) = match self.frame_pacing.timer {
            TimerState::Idle => (false, false),
            TimerState::Armed(_) => (true, false),
            TimerState::Firing(_) => (true, true),
        };
        match timer_plan(armed, firing, self.frame_pacing.registry.is_empty()) {
            TimerPlan::Arm => {
                let now: Duration = self.clock.now().into();
                let wait = self
                    .frame_pacing
                    .registry
                    .next_deadline()
                    .map_or(DEADLINE, |d| d.saturating_sub(now));
                let token = self
                    .handle
                    .insert_source(Timer::from_duration(wait), |_, _, data| {
                        data.frame_pacing_deadline()
                    })
                    .expect("failed to insert the frame-pacing deadline timer");
                self.frame_pacing.timer = TimerState::Armed(token);
            }
            TimerPlan::Disarm => {
                if let TimerState::Armed(token) = std::mem::take(&mut self.frame_pacing.timer) {
                    self.handle.remove(token);
                }
            }
            TimerPlan::Keep => {}
        }
    }

    /// The deadline timer fired: resolve expired and dead updates, then re-arm or drop.
    fn frame_pacing_deadline(&mut self) -> TimeoutAction {
        let token = match std::mem::take(&mut self.frame_pacing.timer) {
            TimerState::Armed(token) | TimerState::Firing(token) => token,
            TimerState::Idle => return TimeoutAction::Drop,
        };
        self.frame_pacing.timer = TimerState::Firing(token);
        let now: Duration = self.clock.now().into();
        let mut res = self.frame_pacing.registry.expire(now);
        let dead = self.frame_pacing.registry.drop_dead(|s| s.alive());
        res.release.extend(dead.release);
        res.discarded.extend(dead.discarded);
        self.frame_pacing_apply(res, None);
        let now: Duration = self.clock.now().into();
        match self.frame_pacing.registry.next_deadline() {
            Some(deadline) => {
                self.frame_pacing.timer = TimerState::Armed(token);
                TimeoutAction::ToDuration(
                    deadline.saturating_sub(now).max(Duration::from_millis(1)),
                )
            }
            None => {
                self.frame_pacing.timer = TimerState::Idle;
                TimeoutAction::Drop
            }
        }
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

    #[test]
    fn queue_without_pending_submits_and_flip_returns_it() {
        let mut slots = FrameSlots::default();
        slots.queued(FrameRecord(vec![1]));
        assert!(slots.has_frame());
        assert_eq!(slots.flipped(), Some(FrameRecord(vec![1])));
        assert!(!slots.has_frame());
    }

    #[test]
    fn replacement_takes_over_and_leaves_replaced_entries_registered() {
        let mut r = Reg::default();
        r.register(1, Some("b1"), vec![], T0);
        r.register(2, Some("b2"), vec![], T0);
        let mut slots = FrameSlots::default();
        slots.queued(FrameRecord(vec![])); // pending
        slots.queued(r.select(|_| true)); // queued: both surfaces
        // Replacement renders only surface 1: it keeps 1, surface 2 stays registered.
        slots.queued(r.select(|s| *s == 1));
        assert_eq!(slots.flipped(), Some(FrameRecord(vec![])));
        let rec = slots.flipped().expect("the replacement was submitted");
        let res = r.present(&rec);
        assert_eq!(res.release, vec![(1, "b1")]);
        assert_eq!(r.select(|_| true), FrameRecord(vec![1]));
    }

    #[test]
    fn empty_render_holds_only_with_nothing_pending() {
        let mut slots = FrameSlots::default();
        slots.queued(FrameRecord(vec![7]));
        slots.rendered_empty(FrameRecord(vec![1]));
        assert_eq!(slots.take_held(), None);
        slots.flipped();
        slots.rendered_empty(FrameRecord(vec![1]));
        slots.rendered_empty(FrameRecord(vec![1, 2]));
        assert_eq!(slots.take_held(), Some(FrameRecord(vec![1, 2])));
        assert_eq!(slots.take_held(), None);
    }

    #[test]
    fn clear_forgets_frames() {
        let mut slots = FrameSlots::default();
        slots.queued(FrameRecord(vec![1]));
        slots.queued(FrameRecord(vec![2]));
        slots.clear();
        assert!(!slots.has_frame());
        assert_eq!(slots.flipped(), None);
    }

    #[test]
    fn timer_is_armed_exactly_while_registry_is_non_empty() {
        assert_eq!(timer_plan(false, false, false), TimerPlan::Arm);
        assert_eq!(timer_plan(false, false, true), TimerPlan::Keep);
        assert_eq!(timer_plan(true, false, true), TimerPlan::Disarm);
        assert_eq!(timer_plan(true, false, false), TimerPlan::Keep);
        // The firing callback decides itself.
        assert_eq!(timer_plan(true, true, true), TimerPlan::Keep);
    }
}
