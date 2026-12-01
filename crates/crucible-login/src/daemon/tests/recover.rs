//! L1: the recovery plan, the fd-store hooks and an adopted session's lifecycle.

use super::*;
use crate::daemon::recover::plan_recovery;
use crate::logind::FoundSession;
use crate::vt::Holder;

fn found(id: &str, service: &str, vt: u32) -> FoundSession {
    FoundSession {
        id: id.into(),
        uid: 1000,
        service: service.into(),
        vt: Some(vt),
        state: "active".into(),
        scope: format!("session-{id}.scope"),
    }
}

#[test]
fn plan_recovery_table() {
    let user = found("3", "cde-login", 8);
    let greeter = found("c1", "cde-login-greeter", 7);
    // The adopted user session is kept; the leftover greeter is ended.
    let r = plan_recovery(Some("3"), &[user.clone(), greeter.clone()]);
    assert_eq!((r.end, r.blocked), (vec!["c1".to_owned()], vec![]));
    // No store and a live user session: it blocks, named; it is never ended.
    let r = plan_recovery(None, std::slice::from_ref(&user));
    assert_eq!((r.end, r.blocked), (vec![], vec![user]));
    // A non-CDE session on a CDE VT is not the plan's (clearance catches it).
    let r = plan_recovery(None, &[found("5", "login", 8)]);
    assert_eq!(r, Default::default());
    // Two greeter sessions: both ended.
    let r = plan_recovery(None, &[greeter, found("c2", "cde-login-greeter", 7)]);
    assert_eq!(r.end, ["c1", "c2"]);
}

#[test]
fn a_spawned_session_is_stored_marked_running_and_removed_at_its_end() {
    let (mut d, s, now) = setup(&[]);
    login(&mut d, "alice", now);
    let l = log(&s);
    assert!(pos(&l, "fdstore: stored vt8") > pos(&l, "spawn alice"));
    input(&mut d, b"ready\n", false, now);
    assert!(log(&s).iter().any(|e| e == "fdstore: running"));
    mark(&s, "ended");
    exit(&s, "alice");
    children(&mut d, now);
    assert_eq!(count_after(&log(&s), "ended", "fdstore: removed"), 1);
    // Greeters are never stored.
    assert_eq!(count_after(&log(&s), "begin", "fdstore: stored"), 1);
}

/// A daemon that adopts `alice`'s session (with `active` as the active VT) and then starts.
fn adopted(active: u32) -> (D, S, Instant) {
    let s: S = Rc::default();
    s.borrow_mut().active_vt = active;
    let b = FakeBackend {
        s: s.clone(),
        remap: HashMap::new(),
    };
    let mut d = Daemon::new(b, FakeVt { s: s.clone() }, cfg());
    let p = Rc::new(RefCell::new(Proc::default()));
    s.borrow_mut().procs.push(("alice".into(), p.clone()));
    let child = FakeChild {
        pid: 77,
        proc_: p,
        s: s.clone(),
        adopted: true,
    };
    let (chan, _w) = crate::sys::pipe_cloexec(0).unwrap();
    let now = Instant::now();
    d.adopt(child, chan, now);
    d.start(now);
    mark(&s, "adopted");
    (d, s, now)
}

#[test]
fn adoption_runs_with_no_greeter_no_switch_and_refuses_logins() {
    for active in [2, 7, 8] {
        let (mut d, s, now) = adopted(active);
        assert!(d.session_active() && !d.greeter_running());
        assert!(d.ready_fd().is_some(), "the restored channel is polled");
        assert_eq!(d.child_fds(), vec![2077], "the worker pidfd is polled");
        assert_eq!(d.next_deadline(), None, "no ready timeout");
        assert!(matches!(
            create(&mut d, "bob", now),
            Some(Response::Error { .. })
        ));
        let l = log(&s);
        assert!(
            !l.iter()
                .any(|e| e.starts_with("begin") || e.starts_with("activate"))
        );
        assert!(l.iter().any(|e| e == "fdstore: running"));
    }
}

#[test]
fn a_late_ready_is_ignored_and_the_exit_is_observed_before_and_after_it() {
    for late_ready in [false, true] {
        let (mut d, s, now) = adopted(2);
        if late_ready {
            assert_eq!(input(&mut d, b"ready\n", false, now), None);
            assert!(d.session_active());
        }
        exit(&s, "alice");
        children(&mut d, now);
        assert!(!d.session_active() && d.child_fds().is_empty());
        let l = log(&s);
        assert_eq!(
            count_after(&l, "adopted", "activate vt8"),
            0,
            "no switch on ready"
        );
        assert_eq!(count_after(&l, "adopted", "fdstore: removed"), 1);
        assert_eq!(count_after(&l, "adopted", "begin greeter"), 1, "{l:#?}");
    }
}

#[test]
fn adopted_logout_through_the_restored_channel_takes_the_hand_off() {
    let (mut d, s, now) = adopted(8);
    assert_eq!(input(&mut d, b"quit\n", false, now), None);
    assert!(d.handed_off() && d.greeter_ready_fd().is_some());
    d.on_greeter_ready();
    exit(&s, "alice");
    children(&mut d, now);
    let l = log(&s);
    assert_eq!(count_after(&l, "adopted", "activate vt7"), 1);
    assert_eq!(count_after(&l, "adopted", "holder scan"), 0);
    assert!(d.fatal().is_none());
}

/// E1: the session channel and the worker's exit readable in one iteration: the server reads
/// the channel first, so the quit takes the hand-off, never the crash path (whose holder check
/// would stop the daemon here).
#[test]
fn quit_and_exit_together_take_the_hand_off_in_server_order() {
    let (mut d, s, now) = adopted(8);
    s.borrow_mut().vt_holder = Some(Holder {
        pid: 9,
        comm: "crucible".into(),
        vt: 8,
    });
    exit(&s, "alice");
    d.on_session_input(b"quit\n", false, now);
    d.poll_children(now);
    assert!(d.fatal().is_none());
    let l = log(&s);
    assert_eq!(count_after(&l, "adopted", "holder scan"), 0);
    assert_eq!(count_after(&l, "adopted", "begin greeter"), 1);
}

#[test]
fn an_adopted_crash_starts_the_greeter_only_on_a_clear_vt() {
    let (mut d, s, now) = adopted(8);
    exit(&s, "alice");
    children(&mut d, now);
    assert!(d.fatal().is_none());
    assert_eq!(count_after(&log(&s), "adopted", "begin greeter"), 1);

    let (mut d, s, now) = adopted(8);
    s.borrow_mut().vt_holder = Some(Holder {
        pid: 9,
        comm: "Xwayland".into(),
        vt: 8,
    });
    exit(&s, "alice");
    children(&mut d, now);
    let why = d.fatal().expect("exits 1");
    assert!(why.contains("pid 9 (Xwayland) holds VT 8"), "{why}");
    assert_eq!(count_after(&log(&s), "adopted", "begin"), 0);
    assert_eq!(
        proc_of(&s, "alice").borrow().signals,
        vec![],
        "never signalled"
    );
}

#[test]
fn adopted_shutdown_escalates_through_the_user_pidfd() {
    let (mut d, s, _) = adopted(8);
    proc_of(&s, "alice").borrow_mut().ignores_term = true;
    d.shutdown(Duration::from_millis(30));
    assert_eq!(
        proc_of(&s, "alice").borrow().signals,
        vec![
            (libc::SIGTERM, SignalTarget::Session),
            (libc::SIGKILL, SignalTarget::UserPidfd)
        ]
    );
    assert_eq!(count_after(&log(&s), "adopted", "fdstore: removed"), 1);
}
