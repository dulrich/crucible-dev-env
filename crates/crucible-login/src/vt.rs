//! Virtual terminal control. The daemon only ever puts a VT into graphics mode and switches VTs: it
//! never sets `KD_TEXT`, never clears and never writes to a VT.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

/// VT operations the daemon needs; faked in tests.
pub trait Vt {
    /// Puts `vt` into `KD_GRAPHICS` so the kernel never draws its console there.
    fn set_graphics(&mut self, vt: u32) -> io::Result<()>;
    /// Switches to `vt` and waits until it is active.
    fn activate(&mut self, vt: u32) -> io::Result<()>;
    /// The active VT (`/sys/class/tty/tty0/active`), for logs.
    fn active(&mut self) -> io::Result<u32>;
    /// The first live process whose controlling terminal is `vt`, if any.
    fn holder(&mut self, vt: u32) -> io::Result<Option<Holder>>;
}

// ioctl numbers and values, from the Linux UAPI headers:
// linux/kd.h:  #define KDSETMODE 0x4B3A ; #define KD_GRAPHICS 0x01
// linux/vt.h:  #define VT_ACTIVATE 0x5606 ; #define VT_WAITACTIVE 0x5607
const KDSETMODE: libc::c_ulong = 0x4B3A;
const KD_GRAPHICS: libc::c_ulong = 0x01;
const VT_ACTIVATE: libc::c_ulong = 0x5606;
const VT_WAITACTIVE: libc::c_ulong = 0x5607;

/// The real VT implementation (root only; never exercised by the tests).
#[derive(Debug, Default)]
pub struct RealVt;

fn open_tty(vt: u32) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(format!("/dev/tty{vt}"))
}

fn check(rc: libc::c_int) -> io::Result<()> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[allow(unsafe_code)]
impl Vt for RealVt {
    fn set_graphics(&mut self, vt: u32) -> io::Result<()> {
        let tty = open_tty(vt)?;
        // SAFETY: KDSETMODE takes an integer argument; the fd is open for the call.
        check(unsafe { libc::ioctl(tty.as_raw_fd(), KDSETMODE as _, KD_GRAPHICS) })
    }

    fn activate(&mut self, vt: u32) -> io::Result<()> {
        let tty = open_tty(vt)?;
        let n = libc::c_ulong::from(vt);
        // SAFETY: VT_ACTIVATE / VT_WAITACTIVE take an integer VT number.
        check(unsafe { libc::ioctl(tty.as_raw_fd(), VT_ACTIVATE as _, n) })?;
        // SAFETY: as above.
        crate::sys::retry_eintr(|| {
            check(unsafe { libc::ioctl(tty.as_raw_fd(), VT_WAITACTIVE as _, n) })
        })
    }

    fn active(&mut self) -> io::Result<u32> {
        let s = std::fs::read_to_string("/sys/class/tty/tty0/active")?;
        s.trim()
            .strip_prefix("tty")
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("active VT {s:?}")))
    }

    fn holder(&mut self, vt: u32) -> io::Result<Option<Holder>> {
        Ok(holders(&RealProcfs, vt)?.into_iter().next())
    }
}

// ---- VT holders ------------------------------------------------------------------------------

/// A process whose controlling terminal is a VT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    /// Its pid.
    pub pid: i32,
    /// Its `comm`.
    pub comm: String,
    /// The VT it holds.
    pub vt: u32,
}

impl std::fmt::Display for Holder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pid {} ({}) holds VT {}", self.pid, self.comm, self.vt)
    }
}

/// The process table, read-only: the holder scan never signals anything.
pub trait Procfs {
    /// Every pid listed now.
    fn pids(&self) -> io::Result<Vec<i32>>;
    /// `/proc/<pid>/stat`; `None` when the process exited meanwhile.
    fn stat(&self, pid: i32) -> Option<String>;
}

/// `/proc`.
#[derive(Debug, Default)]
pub struct RealProcfs;

impl Procfs for RealProcfs {
    fn pids(&self) -> io::Result<Vec<i32>> {
        Ok(std::fs::read_dir("/proc")?
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .collect())
    }

    fn stat(&self, pid: i32) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()
    }
}

/// `comm` and `tty_nr` from a `/proc/<pid>/stat` line. `comm` sits in parentheses and may hold
/// spaces and `)`, so the line splits at the last `)`; `tty_nr` is the 5th field after it.
pub fn parse_stat(s: &str) -> Option<(String, i64)> {
    let open = s.find('(')?;
    let close = s.rfind(')')?;
    let comm = s.get(open + 1..close)?.to_owned();
    let tty_nr = s
        .get(close + 1..)?
        .split_whitespace()
        .nth(4)?
        .parse()
        .ok()?;
    Some((comm, tty_nr))
}

/// Every live process whose controlling terminal is VT `vt` (device 4:`vt`), whatever its
/// parent; a process that exits mid-scan is skipped.
pub fn holders(p: &dyn Procfs, vt: u32) -> io::Result<Vec<Holder>> {
    let want = (4i64 << 8) | i64::from(vt);
    Ok(p.pids()?
        .into_iter()
        .filter_map(|pid| {
            let (comm, tty) = parse_stat(&p.stat(pid)?)?;
            (vt < 256 && tty == want).then_some(Holder { pid, comm, vt })
        })
        .collect())
}

/// The last gate before serving: none of `vts` may have a holder. A holder is never signalled;
/// start-up fails closed naming it.
pub fn clearance(p: &dyn Procfs, vts: &[u32]) -> Result<(), String> {
    for &vt in vts {
        let found = holders(p, vt).map_err(|e| format!("scanning /proc: {e}"))?;
        if let Some(h) = found.first() {
            return Err(format!(
                "{h}, which is not in a CDE login session; it is not signalled: end it, then restart cde-login"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeProc(Vec<(i32, &'static str)>);

    impl Procfs for FakeProc {
        fn pids(&self) -> io::Result<Vec<i32>> {
            // A pid listed but gone by the time its stat is read.
            Ok(self.0.iter().map(|(p, _)| *p).chain([999]).collect())
        }
        fn stat(&self, pid: i32) -> Option<String> {
            self.0
                .iter()
                .find(|(p, _)| *p == pid)
                .map(|(_, s)| (*s).to_owned())
        }
    }

    // tty_nr 1032 = 4:8 (tty8), 1031 = tty7, 0 = no controlling terminal.
    fn table() -> FakeProc {
        FakeProc(vec![
            (1, "1 (systemd) S 0 1 1 0 -1 4194560"),
            (10, "10 (crucible) S 1 10 10 1032 -1 4194560"),
            (11, "11 (we ird) comm)) S 4321 11 11 1032 -1 0"),
            (12, "12 (cterm) S 1 12 12 0 -1 0"),
            (13, "13 (agetty) S 1 13 13 1031 -1 0"),
        ])
    }

    #[test]
    fn stat_splits_at_the_last_paren() {
        assert_eq!(
            parse_stat("11 (we ird) comm)) S 4321 11 11 1032 -1 0"),
            Some(("we ird) comm)".into(), 1032))
        );
        assert_eq!(parse_stat("garbage"), None);
    }

    #[test]
    fn a_holder_is_found_whatever_its_parent_and_no_ctty_is_never_one() {
        let h = holders(&table(), 8).unwrap();
        assert_eq!(h.iter().map(|h| h.pid).collect::<Vec<_>>(), vec![10, 11]);
        assert_eq!(holders(&table(), 7).unwrap()[0].comm, "agetty");
        // pid 12 (tty_nr 0) and pid 1 hold nothing.
        assert!(holders(&table(), 9).unwrap().is_empty());
    }

    #[test]
    fn a_remaining_holder_fails_closed_naming_it() {
        // `Procfs` has no way to signal: the scan only reads.
        let e = clearance(&table(), &[9, 7]).unwrap_err();
        assert!(e.contains("pid 13 (agetty) holds VT 7"), "{e}");
        assert!(clearance(&table(), &[9]).is_ok());
    }
}
