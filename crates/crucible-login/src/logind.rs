//! Start-up recovery through logind (`loginctl`): discover the seat0 sessions, end CDE's
//! leftover greeter sessions by session id (logind signals the session scope, so nothing outside
//! a CDE session is ever signalled and no pid is reused), and refuse to start beside a CDE user
//! session this daemon did not adopt. Runs before `serve`, each call with a 2 s timeout; any
//! failed, timed-out or unparseable call fails closed.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::daemon::recover::{Recovery, plan_recovery};

/// One `loginctl` call's limit.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a SIGTERMed session (or a blocking one that may be closing) is waited for.
pub const TERM_WAIT: Duration = Duration::from_secs(3);
/// How long a SIGKILLed session is waited for.
pub const KILL_WAIT: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(100);

/// A seat0 session as logind reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundSession {
    /// The session id.
    pub id: String,
    /// Its uid.
    pub uid: u32,
    /// The PAM service (`cde-login`, `cde-login-greeter`, `login`, …).
    pub service: String,
    /// Its VT (`None` for `VTNr=0`).
    pub vt: Option<u32>,
    /// `online`, `active`, `closing`.
    pub state: String,
    /// The session scope unit.
    pub scope: String,
}

/// Runs `loginctl` with these arguments; stdout, or why it failed.
pub trait Runner {
    /// One call.
    fn run(&mut self, args: &[&str]) -> Result<String, String>;
}

/// The real `loginctl`, each call bounded by [`CALL_TIMEOUT`].
#[derive(Debug, Default)]
pub struct Loginctl;

impl Runner for Loginctl {
    fn run(&mut self, args: &[&str]) -> Result<String, String> {
        let what = format!("loginctl {}", args.join(" "));
        let mut child = Command::new("loginctl")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{what}: {e}"))?;
        let end = Instant::now() + CALL_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{what}: timed out after {CALL_TIMEOUT:?}"));
                }
                Err(e) => return Err(format!("{what}: {e}")),
            }
        };
        let mut out = String::new();
        if let Some(mut o) = child.stdout.take() {
            o.read_to_string(&mut out)
                .map_err(|e| format!("{what}: {e}"))?;
        }
        if !status.success() {
            return Err(format!("{what}: {status}"));
        }
        Ok(out)
    }
}

/// `list-sessions --json=short`: `(id, uid, seat)` per session.
pub fn parse_list(json: &str) -> Result<Vec<(String, u32, Option<String>)>, String> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("list-sessions: {e}"))?;
    let arr = v.as_array().ok_or("list-sessions: not an array")?;
    arr.iter()
        .map(|s| {
            let id = s["session"]
                .as_str()
                .ok_or("list-sessions: no session id")?;
            let uid = s["uid"]
                .as_u64()
                .and_then(|u| u32::try_from(u).ok())
                .ok_or("list-sessions: no uid")?;
            Ok((id.to_owned(), uid, s["seat"].as_str().map(str::to_owned)))
        })
        .collect()
}

/// `show-session <id> -p Service -p VTNr -p State -p Scope` (`Key=Value` lines).
pub fn parse_show(id: &str, uid: u32, text: &str) -> Result<FoundSession, String> {
    let get = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(k)?.strip_prefix('='))
            .map(str::to_owned)
            .ok_or_else(|| format!("show-session {id}: no {k}"))
    };
    let vt: u32 = get("VTNr")?
        .parse()
        .map_err(|e| format!("show-session {id}: VTNr: {e}"))?;
    Ok(FoundSession {
        id: id.to_owned(),
        uid,
        service: get("Service")?,
        vt: (vt != 0).then_some(vt),
        state: get("State")?,
        scope: get("Scope")?,
    })
}

fn list(r: &mut dyn Runner) -> Result<Vec<(String, u32, Option<String>)>, String> {
    parse_list(&r.run(&["list-sessions", "--json=short"])?)
}

/// Every seat0 session (the seat the worker manages), typed.
pub fn discover(r: &mut dyn Runner) -> Result<Vec<FoundSession>, String> {
    list(r)?
        .into_iter()
        .filter(|(_, _, seat)| seat.as_deref() == Some("seat0"))
        .map(|(id, uid, _)| {
            let text = r.run(&[
                "show-session",
                &id,
                "-p",
                "Service",
                "-p",
                "VTNr",
                "-p",
                "State",
                "-p",
                "Scope",
            ])?;
            parse_show(&id, uid, &text)
        })
        .collect()
}

/// Polls until none of `ids` is listed, for up to `limit`; the ones still listed.
fn wait_gone(
    r: &mut dyn Runner,
    ids: &[String],
    limit: Duration,
    sleep: &mut dyn FnMut(Duration),
) -> Result<Vec<String>, String> {
    let mut left = limit;
    loop {
        let listed = list(r)?;
        let still: Vec<String> = ids
            .iter()
            .filter(|id| listed.iter().any(|(l, _, _)| l == *id))
            .cloned()
            .collect();
        if still.is_empty() || left.is_zero() {
            return Ok(still);
        }
        sleep(POLL);
        left = left.saturating_sub(POLL);
    }
}

fn kill(r: &mut dyn Runner, ids: &[String], sig: &str) -> Result<(), String> {
    for id in ids {
        r.run(&[
            "kill-session",
            id,
            "--kill-whom=all",
            &format!("--signal={sig}"),
        ])?;
    }
    Ok(())
}

/// Ends `ids` through logind: SIGTERM, a wait of up to [`TERM_WAIT`], SIGKILL for any still
/// listed, a wait of up to [`KILL_WAIT`]; a session still listed then fails closed.
pub fn end_sessions(
    r: &mut dyn Runner,
    ids: &[String],
    sleep: &mut dyn FnMut(Duration),
) -> Result<(), String> {
    if ids.is_empty() {
        return Ok(());
    }
    tracing::info!("recovery: ending CDE greeter sessions {ids:?}");
    kill(r, ids, "SIGTERM")?;
    let left = wait_gone(r, ids, TERM_WAIT, sleep)?;
    if left.is_empty() {
        return Ok(());
    }
    kill(r, &left, "SIGKILL")?;
    let left = wait_gone(r, &left, KILL_WAIT, sleep)?;
    if left.is_empty() {
        Ok(())
    } else {
        Err(format!("sessions {left:?} survived SIGKILL"))
    }
}

/// The whole logind leg of start-up: discover, end every leftover greeter session, and fail
/// closed on a CDE user session other than the adopted one (after up to [`TERM_WAIT`], since a
/// pre-spawn or closing one ends on its own).
pub fn recover(
    r: &mut dyn Runner,
    adopted: Option<&str>,
    sleep: &mut dyn FnMut(Duration),
) -> Result<(), String> {
    let Recovery { end, .. } = plan_recovery(adopted, &discover(r)?);
    end_sessions(r, &end, sleep)?;
    let mut left = TERM_WAIT;
    loop {
        let found = discover(r)?;
        let blocked = plan_recovery(adopted, &found).blocked;
        let Some(s) = blocked.first() else {
            return Ok(());
        };
        if left.is_zero() {
            return Err(format!(
                "CDE user session {} (uid {}, {}) is running but could not be adopted; end it with `loginctl terminate-session {}`, which ends every process in that session",
                s.id,
                s.uid,
                s.vt.map_or("no VT".into(), |v| format!("VT {v}")),
                s.id
            ));
        }
        sleep(POLL);
        left = left.saturating_sub(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // systemd 257 shapes.
    const LIST: &str = r#"[{"session":"3","uid":1000,"user":"alice","seat":"seat0","leader":1201,"class":"user","tty":"tty8","idle":false,"since":null},{"session":"c1","uid":110,"user":"_greetd","seat":"seat0","leader":990,"class":"greeter","tty":"tty7","idle":false,"since":null},{"session":"5","uid":1000,"user":"alice","seat":null,"leader":3000,"class":"user","tty":"pts/0","idle":false,"since":null}]"#;

    fn show(service: &str, vt: u32) -> String {
        format!("Service={service}\nVTNr={vt}\nState=active\nScope=session-x.scope\n")
    }

    /// A scripted `loginctl`: each call is logged; `listed` decides which ids `list-sessions`
    /// shows on each call.
    struct Fake {
        calls: Vec<String>,
        listed: Box<dyn FnMut(usize) -> Vec<&'static str>>,
        lists: usize,
        fail: Option<&'static str>,
    }

    impl Runner for Fake {
        fn run(&mut self, args: &[&str]) -> Result<String, String> {
            let call = args.join(" ");
            self.calls.push(call.clone());
            if let Some(f) = self.fail
                && call.starts_with(f)
            {
                return Err(format!("loginctl {call}: timed out after 2s"));
            }
            match args[0] {
                "list-sessions" => {
                    let ids = (self.listed)(self.lists);
                    self.lists += 1;
                    let v: Vec<serde_json::Value> = serde_json::from_str::<serde_json::Value>(LIST)
                        .unwrap()
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|s| ids.contains(&s["session"].as_str().unwrap()))
                        .cloned()
                        .collect();
                    Ok(serde_json::to_string(&v).unwrap())
                }
                "show-session" => Ok(match args[1] {
                    "3" => show("cde-login", 8),
                    _ => show("cde-login-greeter", 7),
                }),
                _ => Ok(String::new()),
            }
        }
    }

    fn fake(listed: impl FnMut(usize) -> Vec<&'static str> + 'static) -> Fake {
        Fake {
            calls: Vec::new(),
            listed: Box::new(listed),
            lists: 0,
            fail: None,
        }
    }

    #[test]
    fn parses_systemd_257_shapes_and_keeps_seat0_only() {
        let mut f = fake(|_| vec!["3", "c1", "5"]);
        let found = discover(&mut f).unwrap();
        assert_eq!(
            found[0],
            FoundSession {
                id: "3".into(),
                uid: 1000,
                service: "cde-login".into(),
                vt: Some(8),
                state: "active".into(),
                scope: "session-x.scope".into(),
            }
        );
        assert_eq!(found.len(), 2, "the seatless session is skipped");
        assert!(parse_list("{}").is_err());
        assert!(parse_list(r#"[{"session":"3"}]"#).is_err());
        assert!(parse_show("3", 0, "Service=x\nVTNr=8\n").is_err());
        assert_eq!(parse_show("3", 0, &show("login", 0)).unwrap().vt, None);
    }

    #[test]
    fn a_timeout_or_failed_call_fails_closed() {
        let mut f = fake(|_| vec!["3"]);
        f.fail = Some("show-session");
        assert!(discover(&mut f).unwrap_err().contains("timed out"));
        let mut f = fake(|_| vec!["3"]);
        f.fail = Some("list-sessions");
        assert!(recover(&mut f, Some("3"), &mut |_| {}).is_err());
    }

    #[test]
    fn listed_after_term_then_gone_after_kill() {
        // Listed for the whole TERM wait, gone at the first poll after KILL.
        let term_polls = (TERM_WAIT.as_millis() / POLL.as_millis()) as usize + 1;
        let mut f = fake(move |n| if n < term_polls { vec!["c1"] } else { vec![] });
        end_sessions(&mut f, &["c1".into()], &mut |_| {}).unwrap();
        let kills: Vec<&String> = f.calls.iter().filter(|c| c.starts_with("kill")).collect();
        assert_eq!(
            kills,
            [
                "kill-session c1 --kill-whom=all --signal=SIGTERM",
                "kill-session c1 --kill-whom=all --signal=SIGKILL"
            ]
        );
    }

    #[test]
    fn still_listed_after_kill_fails_closed_and_every_call_goes_by_id() {
        let mut f = fake(|_| vec!["c1"]);
        let e = end_sessions(&mut f, &["c1".into()], &mut |_| {}).unwrap_err();
        assert!(e.contains("c1"), "{e}");
        assert!(
            f.calls
                .iter()
                .all(|c| c.starts_with("list-sessions") || c.starts_with("kill-session c1 "))
        );
    }

    #[test]
    fn an_unadopted_user_session_blocks_with_the_remedy() {
        let mut f = fake(|_| vec!["3"]);
        let e = recover(&mut f, None, &mut |_| {}).unwrap_err();
        assert!(e.contains("loginctl terminate-session 3"), "{e}");
        assert!(!f.calls.iter().any(|c| c.starts_with("kill")));
        let mut f = fake(|_| vec!["3"]);
        recover(&mut f, Some("3"), &mut |_| {}).unwrap();
    }
}
