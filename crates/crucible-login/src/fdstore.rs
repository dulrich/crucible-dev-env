//! The systemd fd store: what keeps a user session adoptable across a daemon restart.
//!
//! At a user session's spawn the daemon sends five fds to `$NOTIFY_SOCKET` (`FDSTORE=1` +
//! `FDNAME=<name>`, one datagram each, the fd over `SCM_RIGHTS`): its end of the worker socket,
//! the session channel, a pidfd of the worker, the user process's pidfd and a memfd holding a
//! [`Record`]. A restarted daemon gets them back as `LISTEN_FDS`/`LISTEN_FDNAMES` (in arbitrary
//! order, so by name) and [`classify`]s them. The store keeps handed-back fds until
//! `FDSTOREREMOVE=1`, so every name is removed when the session ends ([`Store::remove_all`]).
//! Greeter sessions and pre-spawn workers are never stored.
#![allow(unsafe_code)]

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

/// The worker socket (the daemon's end).
pub const SOCK: &str = "user-sock";
/// The session channel (the ready pipe's read end).
pub const READY: &str = "user-ready";
/// A pidfd of the worker.
pub const WORKER: &str = "user-worker";
/// The user process's pidfd.
pub const CHILD: &str = "user-child";
/// The memfd holding the [`Record`].
pub const STATE: &str = "user-state";
/// Every stored name.
pub const NAMES: [&str; 5] = [SOCK, READY, WORKER, CHILD, STATE];

/// How far the stored session got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Spawned; `ready` not seen yet.
    Starting,
    /// Ready seen.
    Running,
}

/// The `user-state` record: `v1 <session-id> <uid> <vt> <Starting|Running>\n`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// The logind session id.
    pub session: String,
    /// The uid the session runs as.
    pub uid: u32,
    /// The session VT.
    pub vt: u32,
    /// The phase.
    pub phase: Phase,
}

impl Record {
    /// The one-line encoding.
    pub fn encode(&self) -> String {
        let phase = match self.phase {
            Phase::Starting => "Starting",
            Phase::Running => "Running",
        };
        format!("v1 {} {} {} {phase}\n", self.session, self.uid, self.vt)
    }

    /// Parses exactly one encoded record; anything else is `None`.
    pub fn parse(s: &str) -> Option<Self> {
        let w: Vec<&str> = s.strip_suffix('\n')?.split(' ').collect();
        let [v, session, uid, vt, phase] = w[..] else {
            return None;
        };
        if v != "v1" || session.is_empty() || !session.bytes().all(|b| b.is_ascii_graphic()) {
            return None;
        }
        Some(Self {
            session: session.to_owned(),
            uid: uid.parse().ok()?,
            vt: vt.parse().ok()?,
            phase: match phase {
                "Starting" => Phase::Starting,
                "Running" => Phase::Running,
                _ => return None,
            },
        })
    }
}

fn last_err() -> io::Error {
    io::Error::last_os_error()
}

/// A datagram socket connected to the service manager's notify socket.
#[derive(Debug)]
pub struct Notify {
    sock: OwnedFd,
}

impl Notify {
    /// Connects to `$NOTIFY_SOCKET` (a path, or `@name` for the abstract namespace).
    pub fn connect(path: &str) -> io::Result<Self> {
        let bytes = path.as_bytes();
        // SAFETY: zeroed sockaddr_un is valid.
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        if bytes.is_empty() || bytes.len() >= addr.sun_path.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "NOTIFY_SOCKET"));
        }
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (i, b) in bytes.iter().enumerate() {
            addr.sun_path[i] = *b as libc::c_char;
        }
        if bytes[0] == b'@' {
            addr.sun_path[0] = 0;
        }
        let len = std::mem::size_of::<libc::sa_family_t>() + bytes.len();
        // SAFETY: socket(2) creates an fd.
        let s = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if s < 0 {
            return Err(last_err());
        }
        // SAFETY: a fresh fd we own.
        let sock = unsafe { OwnedFd::from_raw_fd(s) };
        // SAFETY: `addr` is a live sockaddr_un of at least `len` bytes.
        let rc = unsafe {
            libc::connect(
                sock.as_raw_fd(),
                (&addr as *const libc::sockaddr_un).cast(),
                len as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(last_err());
        }
        Ok(Self { sock })
    }

    /// Wraps an already connected datagram socket (tests use one end of a socketpair).
    pub fn from_fd(sock: OwnedFd) -> Self {
        Self { sock }
    }

    fn send(&self, msg: &str, fd: Option<BorrowedFd<'_>>) -> io::Result<()> {
        let mut iov = libc::iovec {
            iov_base: msg.as_ptr() as *mut _,
            iov_len: msg.len(),
        };
        // SAFETY: CMSG_SPACE is a pure size computation.
        let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize;
        let mut cbuf = vec![0u8; space];
        // SAFETY: zeroed msghdr is valid.
        let mut mh: libc::msghdr = unsafe { std::mem::zeroed() };
        mh.msg_iov = &mut iov;
        mh.msg_iovlen = 1;
        if let Some(fd) = fd {
            mh.msg_control = cbuf.as_mut_ptr().cast();
            mh.msg_controllen = space;
            // SAFETY: the control buffer holds one cmsg with room for one fd.
            unsafe {
                let c = libc::CMSG_FIRSTHDR(&mh);
                (*c).cmsg_level = libc::SOL_SOCKET;
                (*c).cmsg_type = libc::SCM_RIGHTS;
                (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as usize;
                std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<RawFd>(), fd.as_raw_fd());
            }
        }
        // SAFETY: every pointer in `mh` refers to a live local.
        let r = crate::sys::retry_eintr(|| {
            crate::sys::cvt(unsafe { libc::sendmsg(self.sock.as_raw_fd(), &mh, 0) })
        });
        r.map(|_| ())
    }

    /// `FDSTORE=1` for `fd` under `name`.
    pub fn store(&self, name: &str, fd: BorrowedFd<'_>) -> io::Result<()> {
        self.send(&format!("FDSTORE=1\nFDNAME={name}\n"), Some(fd))
    }

    /// `FDSTOREREMOVE=1` for `name` (no fds attached).
    pub fn remove(&self, name: &str) -> io::Result<()> {
        self.send(&format!("FDSTOREREMOVE=1\nFDNAME={name}\n"), None)
    }
}

/// The fds [`Store::store`] hands over (besides the record's memfd it creates).
pub struct SessionFds<'a> {
    /// [`SOCK`].
    pub sock: BorrowedFd<'a>,
    /// [`READY`].
    pub ready: BorrowedFd<'a>,
    /// [`WORKER`].
    pub worker: BorrowedFd<'a>,
    /// [`CHILD`].
    pub child: BorrowedFd<'a>,
}

/// The daemon's view of what it stored: the record's memfd (rewritten in place) while a
/// session is stored.
#[derive(Debug)]
pub struct Store {
    notify: Notify,
    state: Option<(OwnedFd, Record)>,
}

fn write_record(fd: BorrowedFd<'_>, rec: &Record) -> io::Result<()> {
    let b = rec.encode();
    // SAFETY: pwrite(2) from a live buffer.
    let n = unsafe { libc::pwrite(fd.as_raw_fd(), b.as_ptr().cast(), b.len(), 0) };
    if usize::try_from(n).ok() != Some(b.len()) {
        return Err(if n < 0 {
            last_err()
        } else {
            io::Error::other("short write")
        });
    }
    // SAFETY: ftruncate(2) on our memfd.
    crate::sys::cvt(unsafe { libc::ftruncate(fd.as_raw_fd(), b.len() as libc::off_t) })?;
    Ok(())
}

/// Reads the record from a `user-state` memfd (from offset 0).
pub fn read_record(fd: BorrowedFd<'_>) -> Option<Record> {
    let mut buf = [0u8; 256];
    // SAFETY: pread(2) into a local buffer.
    let n = unsafe { libc::pread(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
    let n = usize::try_from(n).ok()?;
    Record::parse(std::str::from_utf8(&buf[..n]).ok()?)
}

impl Store {
    /// Nothing stored yet.
    pub fn new(notify: Notify) -> Self {
        Self {
            notify,
            state: None,
        }
    }

    /// The store as a restarted daemon finds it: the adopted session's names are stored.
    pub fn adopted(notify: Notify, state: OwnedFd, rec: Record) -> Self {
        Self {
            notify,
            state: Some((state, rec)),
        }
    }

    /// Stores the session: the record's memfd, then the four fds. A failure removes whatever
    /// was sent and leaves nothing stored.
    pub fn store(&mut self, fds: &SessionFds<'_>, rec: Record) -> io::Result<()> {
        self.remove_all();
        // SAFETY: memfd_create(2) with a static NUL-terminated name.
        let m = unsafe { libc::memfd_create(c"user-state".as_ptr(), libc::MFD_CLOEXEC) };
        if m < 0 {
            return Err(last_err());
        }
        // SAFETY: a fresh fd we own.
        let memfd = unsafe { OwnedFd::from_raw_fd(m) };
        write_record(memfd.as_fd(), &rec)?;
        self.state = Some((memfd, rec));
        let (memfd, _) = self.state.as_ref().expect("just set");
        let sent = [
            (SOCK, fds.sock),
            (READY, fds.ready),
            (WORKER, fds.worker),
            (CHILD, fds.child),
            (STATE, memfd.as_fd()),
        ]
        .into_iter()
        .try_for_each(|(name, fd)| self.notify.store(name, fd));
        if sent.is_err() {
            self.remove_all();
        }
        sent
    }

    /// The session reported ready: the record is rewritten in place as `Running`.
    pub fn running(&mut self) -> io::Result<()> {
        if let Some((fd, rec)) = &mut self.state
            && rec.phase != Phase::Running
        {
            rec.phase = Phase::Running;
            write_record(fd.as_fd(), rec)?;
        }
        Ok(())
    }

    /// Whether a session is stored.
    pub fn holds(&self) -> bool {
        self.state.is_some()
    }

    /// The session ended: every `user-*` name is removed (one datagram per name).
    pub fn remove_all(&mut self) {
        if self.state.take().is_some() {
            remove_names(&self.notify, &NAMES);
        }
    }

    /// The notify socket.
    pub fn notify(&self) -> &Notify {
        &self.notify
    }
}

/// Removes `names` from the store, logging failures.
pub fn remove_names(notify: &Notify, names: &[&str]) {
    for name in names {
        if let Err(e) = notify.remove(name) {
            tracing::warn!("fd store: removing {name}: {e}");
        }
    }
}

// ---- restore ---------------------------------------------------------------------------------

/// The `LISTEN_FDNAMES` of a start with stored fds, or `None`: the variables are honoured only
/// when `LISTEN_PID` is `pid` and `LISTEN_FDS` is a positive count matching the names.
pub fn listen_names(get: impl Fn(&str) -> Option<String>, pid: u32) -> Option<Vec<String>> {
    if get("LISTEN_PID")?.parse::<u32>().ok()? != pid {
        return None;
    }
    let n: usize = get("LISTEN_FDS")?.parse().ok()?;
    let names: Vec<String> = get("LISTEN_FDNAMES")
        .unwrap_or_default()
        .split(':')
        .map(str::to_owned)
        .collect();
    (n > 0 && names.len() == n).then_some(names)
}

/// The first fd systemd passes.
pub const LISTEN_FDS_START: RawFd = 3;

/// Takes ownership of the passed fds (`3..3+n`, named in order) and marks each close-on-exec,
/// since they arrive without it.
///
/// # Safety
/// Only on the names [`listen_names`] returned for this process, once, before any other fd is
/// opened at those numbers.
pub unsafe fn take_listen_fds(names: Vec<String>) -> Vec<(String, OwnedFd)> {
    names
        .into_iter()
        .zip(LISTEN_FDS_START..)
        .map(|(name, fd)| {
            // SAFETY: systemd passed this fd to us; FD_CLOEXEC is set before anything spawns.
            unsafe {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                (name, OwnedFd::from_raw_fd(fd))
            }
        })
        .collect()
}

/// An adoptable session from the store.
#[derive(Debug)]
pub struct Restored {
    /// [`SOCK`].
    pub sock: OwnedFd,
    /// [`READY`].
    pub ready: OwnedFd,
    /// [`WORKER`].
    pub worker: OwnedFd,
    /// [`CHILD`].
    pub child: OwnedFd,
    /// [`STATE`].
    pub state: OwnedFd,
    /// The parsed record.
    pub record: Record,
}

/// What the store returned.
#[derive(Debug)]
pub enum Restore {
    /// Nothing.
    Nothing,
    /// A complete, live set: adopt it.
    Adopt(Restored),
    /// A set recorded on another session VT than `--session-vt`: start-up fails closed and the
    /// store is left intact (for a daemon with the old flag).
    VtMismatch {
        /// The record's VT.
        stored: u32,
        /// `--session-vt`.
        configured: u32,
    },
    /// Not adoptable: these names are removed (their fds close when dropped, so a live worker
    /// sees EOF on its socket).
    Discard {
        /// Every name the store returned.
        names: Vec<String>,
        /// Why.
        reason: String,
    },
}

/// Classifies the returned fds, by name (never position). A duplicate name (a stale generation
/// whose removal failed), a missing name, an unparseable record or a dead worker makes the set
/// not adoptable.
pub fn classify(
    fds: Vec<(String, OwnedFd)>,
    session_vt: u32,
    alive: impl Fn(BorrowedFd<'_>) -> bool,
) -> Restore {
    if fds.is_empty() {
        return Restore::Nothing;
    }
    let names: Vec<String> = fds.iter().map(|(n, _)| n.clone()).collect();
    let discard = |reason: &str| Restore::Discard {
        names: names.clone(),
        reason: reason.to_owned(),
    };
    let mut sorted = names.clone();
    sorted.sort();
    sorted.dedup();
    if sorted.len() != names.len() {
        return discard("a name is stored more than once");
    }
    let mut fds = fds;
    let mut take = |want: &str| {
        let i = fds.iter().position(|(n, _)| n == want)?;
        Some(fds.swap_remove(i).1)
    };
    let (Some(sock), Some(ready), Some(worker), Some(child), Some(state)) = (
        take(SOCK),
        take(READY),
        take(WORKER),
        take(CHILD),
        take(STATE),
    ) else {
        return discard("incomplete set");
    };
    if !fds.is_empty() {
        return discard("unknown names");
    }
    let Some(record) = read_record(state.as_fd()) else {
        return discard("unreadable user-state record");
    };
    if record.vt != session_vt {
        return Restore::VtMismatch {
            stored: record.vt,
            configured: session_vt,
        };
    }
    if !alive(worker.as_fd()) {
        return discard("the session worker is gone");
    }
    Restore::Adopt(Restored {
        sock,
        ready,
        worker,
        child,
        state,
        record,
    })
}

/// Whether a pidfd's process is alive: signal 0 succeeds and the fd is not readable (a pidfd
/// becomes readable when its process exits).
pub fn pidfd_alive(fd: BorrowedFd<'_>) -> bool {
    // SAFETY: pidfd_send_signal(2) with signal 0 and a NULL siginfo only checks.
    let r = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            0,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    r == 0 && !readable(fd)
}

/// One `poll(2)` with no wait: readable (or hung up).
pub fn readable(fd: BorrowedFd<'_>) -> bool {
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one live pollfd.
    let r = unsafe { libc::poll(&mut p, 1, 0) };
    r > 0 && p.revents != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(phase: Phase) -> Record {
        Record {
            session: "c3".into(),
            uid: 1000,
            vt: 8,
            phase,
        }
    }

    fn memfd_with(text: &str) -> OwnedFd {
        // SAFETY: as in `Store::store`.
        let fd = unsafe { OwnedFd::from_raw_fd(libc::memfd_create(c"t".as_ptr(), 0)) };
        // SAFETY: write from a live buffer.
        unsafe { libc::write(fd.as_raw_fd(), text.as_ptr().cast(), text.len()) };
        fd
    }

    fn pipe_fd() -> OwnedFd {
        crate::sys::pipe_cloexec(0).unwrap().0
    }

    /// A complete set in a scrambled order, with the raw fd of each name.
    type Named<T> = Vec<(String, T)>;

    fn set(record: &str) -> (Named<OwnedFd>, Named<RawFd>) {
        let fds: Vec<(String, OwnedFd)> = [STATE, CHILD, SOCK, WORKER, READY]
            .into_iter()
            .map(|n| {
                let fd = if n == STATE {
                    memfd_with(record)
                } else {
                    pipe_fd()
                };
                (n.to_owned(), fd)
            })
            .collect();
        let raw = fds
            .iter()
            .map(|(n, f)| (n.clone(), f.as_raw_fd()))
            .collect();
        (fds, raw)
    }

    fn raw_of(raw: &[(String, RawFd)], name: &str) -> RawFd {
        raw.iter().find(|(n, _)| n == name).unwrap().1
    }

    #[test]
    fn record_round_trips_and_rejects_anything_else() {
        for p in [Phase::Starting, Phase::Running] {
            assert_eq!(Record::parse(&rec(p).encode()), Some(rec(p)));
        }
        assert_eq!(rec(Phase::Running).encode(), "v1 c3 1000 8 Running\n");
        for bad in [
            "",
            "v1 c3 1000 8 Running",
            "v2 c3 1000 8 Running\n",
            "v1 c3 1000 8 Ready\n",
            "v1 c3 x 8 Running\n",
            "v1  1000 8 Running\n",
            "v1 c3 1000 8 Running extra\n",
        ] {
            assert_eq!(Record::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn listen_pid_for_another_pid_is_ignored() {
        let env = |pid: &'static str| {
            move |k: &str| match k {
                "LISTEN_PID" => Some(pid.to_owned()),
                "LISTEN_FDS" => Some("2".to_owned()),
                "LISTEN_FDNAMES" => Some("user-ready:user-sock".to_owned()),
                _ => None,
            }
        };
        assert_eq!(
            listen_names(env("42"), 42),
            Some(vec!["user-ready".into(), "user-sock".into()])
        );
        assert_eq!(listen_names(env("43"), 42), None);
        assert_eq!(listen_names(|_| None, 42), None);
    }

    #[test]
    fn a_complete_live_set_is_adopted_whatever_the_order() {
        let (fds, raw) = set(&rec(Phase::Starting).encode());
        let Restore::Adopt(r) = classify(fds, 8, |_| true) else {
            panic!("not adopted")
        };
        assert_eq!(r.record, rec(Phase::Starting));
        for (name, fd) in [
            (SOCK, &r.sock),
            (READY, &r.ready),
            (WORKER, &r.worker),
            (CHILD, &r.child),
            (STATE, &r.state),
        ] {
            assert_eq!(fd.as_raw_fd(), raw_of(&raw, name), "{name}");
        }
    }

    #[test]
    fn partial_duplicate_bad_record_or_dead_worker_is_discarded() {
        let good = rec(Phase::Running).encode();
        let (mut partial, _) = set(&good);
        partial.retain(|(n, _)| n != CHILD);
        let (mut dup, _) = set(&good);
        dup.push((READY.to_owned(), pipe_fd()));
        let cases = [
            (partial, true, "incomplete"),
            (dup, true, "more than once"),
            (set("v1 c3 1000 8\n").0, true, "record"),
            (set(&good).0, false, "worker is gone"),
        ];
        for (fds, alive, why) in cases {
            match classify(fds, 8, |_| alive) {
                Restore::Discard { names, reason } => {
                    assert!(reason.contains(why), "{reason} vs {why}");
                    assert!(!names.is_empty());
                }
                other => panic!("{why}: {other:?}"),
            }
        }
        assert!(matches!(
            classify(Vec::new(), 8, |_| true),
            Restore::Nothing
        ));
    }

    #[test]
    fn another_session_vt_fails_closed_without_discarding() {
        let (fds, _) = set(&rec(Phase::Running).encode());
        assert!(matches!(
            classify(fds, 9, |_| true),
            Restore::VtMismatch {
                stored: 8,
                configured: 9
            }
        ));
    }

    /// Reads every datagram queued on `peer`: its text and whether an fd came with it.
    fn datagrams(peer: &OwnedFd) -> Vec<(String, bool)> {
        let mut out = Vec::new();
        loop {
            let mut buf = [0u8; 256];
            let mut iov = libc::iovec {
                iov_base: buf.as_mut_ptr().cast(),
                iov_len: buf.len(),
            };
            let mut cbuf = [0u8; 64];
            // SAFETY: zeroed msghdr pointing at live locals.
            let mut mh: libc::msghdr = unsafe { std::mem::zeroed() };
            mh.msg_iov = &mut iov;
            mh.msg_iovlen = 1;
            mh.msg_control = cbuf.as_mut_ptr().cast();
            mh.msg_controllen = cbuf.len();
            // SAFETY: as above.
            let n = unsafe { libc::recvmsg(peer.as_raw_fd(), &mut mh, libc::MSG_DONTWAIT) };
            if n < 0 {
                return out;
            }
            // SAFETY: the kernel filled the control buffer; a passed fd is closed here.
            let fd = unsafe {
                let c = libc::CMSG_FIRSTHDR(&mh);
                if c.is_null() {
                    false
                } else {
                    drop(OwnedFd::from_raw_fd(std::ptr::read_unaligned(
                        libc::CMSG_DATA(c).cast::<RawFd>(),
                    )));
                    true
                }
            };
            out.push((String::from_utf8_lossy(&buf[..n as usize]).into_owned(), fd));
        }
    }

    #[test]
    fn store_sends_every_name_and_session_end_removes_every_name() {
        let mut sv = [0; 2];
        // SAFETY: socketpair fills two fds.
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
                    0,
                    sv.as_mut_ptr(),
                )
            },
            0
        );
        // SAFETY: both fresh.
        let (ours, peer) = unsafe { (OwnedFd::from_raw_fd(sv[0]), OwnedFd::from_raw_fd(sv[1])) };
        let mut store = Store::new(Notify::from_fd(ours));
        let (a, b, c, d) = (pipe_fd(), pipe_fd(), pipe_fd(), pipe_fd());
        let fds = SessionFds {
            sock: a.as_fd(),
            ready: b.as_fd(),
            worker: c.as_fd(),
            child: d.as_fd(),
        };
        store.store(&fds, rec(Phase::Starting)).unwrap();
        let sent = datagrams(&peer);
        let mut names: Vec<&str> = sent
            .iter()
            .map(|(m, fd)| {
                assert!(*fd && m.starts_with("FDSTORE=1\nFDNAME="), "{m:?}");
                m.trim_end().rsplit('=').next().unwrap()
            })
            .collect();
        names.sort();
        let mut want = NAMES.to_vec();
        want.sort();
        assert_eq!(names, want);

        // Rewritten in place on the transition to Running.
        store.running().unwrap();
        let (memfd, _) = store.state.as_ref().unwrap();
        assert_eq!(read_record(memfd.as_fd()), Some(rec(Phase::Running)));

        store.remove_all();
        let removed = datagrams(&peer);
        assert_eq!(
            removed,
            NAMES
                .iter()
                .map(|n| (format!("FDSTOREREMOVE=1\nFDNAME={n}\n"), false))
                .collect::<Vec<_>>()
        );
        assert!(!store.holds());
        store.remove_all();
        assert!(datagrams(&peer).is_empty(), "removed once");
    }
}
