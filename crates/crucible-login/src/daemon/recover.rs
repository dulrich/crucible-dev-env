//! The pure recovery plan: which logind sessions start-up ends and which block it. No I/O; the
//! `loginctl` leg is [`crate::logind`].

use crate::logind::FoundSession;
use crate::seam::Class;

/// What start-up does about the sessions logind lists.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Recovery {
    /// Session ids to end through logind (every CDE greeter session).
    pub end: Vec<String>,
    /// CDE user sessions that block start-up (never killed by recovery).
    pub blocked: Vec<FoundSession>,
}

/// Plans recovery over `found` (seat0), with `adopted` the session id the fd store returned.
/// Only CDE's sessions (service `cde-login` or `cde-login-greeter`) are considered: every
/// greeter session is ended, the adopted user session is kept, and every other user session
/// blocks. Any other session is ignored here (VT clearance catches it if it holds a CDE VT).
pub fn plan_recovery(adopted: Option<&str>, found: &[FoundSession]) -> Recovery {
    let mut r = Recovery::default();
    for s in found {
        if s.service == Class::Greeter.service() {
            r.end.push(s.id.clone());
        } else if s.service == Class::User.service() && adopted != Some(s.id.as_str()) {
            r.blocked.push(s.clone());
        }
    }
    r
}
