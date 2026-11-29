//! A bare `--help` (alone or beside a backend flag) prints usage and exits 0 without starting a
//! compositor backend — in particular `--tty-udev --help` must not take the DRM/KMS device.
use std::process::Command;

#[test]
fn help_prints_usage_and_starts_no_backend() {
    let dir = std::env::temp_dir().join(format!("cde-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for args in [
        &["--help"][..],
        &["-h"][..],
        &["--winit", "--help"][..],
        &["--tty-udev", "--help"][..],
        &["--help", "--tty-udev"][..],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_crucible"))
            .args(args)
            .current_dir(&dir)
            .output()
            .expect("spawn crucible");
        assert_eq!(out.status.code(), Some(0), "{args:?}: {out:?}");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("usage: crucible"), "{args:?}: {text}");
    }
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        0,
        "help created files"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Each subcommand answers `--help` with its own usage on stdout, exit 0, no side effects — even
/// with `CDE_SOCKET` unset and without a terminal.
#[test]
fn subcommand_help_prints_usage_with_no_side_effects() {
    let dir = std::env::temp_dir().join(format!("cde-cli-sub-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for sub in ["pick", "resume", "msg", "check-runtime"] {
        for flag in ["--help", "-h"] {
            let out = Command::new(env!("CARGO_BIN_EXE_crucible"))
                .args([sub, flag])
                .env_remove("CDE_SOCKET")
                .current_dir(&dir)
                .output()
                .expect("spawn crucible");
            assert_eq!(out.status.code(), Some(0), "{sub} {flag}: {out:?}");
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(
                text.contains(&format!("usage: crucible {sub}")),
                "{sub} {flag}: {text}"
            );
        }
    }
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        0,
        "help created files"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn msg_without_socket_env_is_a_usage_error() {
    let out = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(["msg", "candidates"])
        .env_remove("CDE_SOCKET")
        .output()
        .expect("spawn crucible");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("CDE_SOCKET"));
    assert!(out.stdout.is_empty());
}

#[test]
fn msg_rejects_invalid_requests_before_connecting() {
    let out = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(["msg", "bogus"])
        .env("CDE_SOCKET", "/nonexistent/cde.sock")
        .output()
        .expect("spawn crucible");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}

#[test]
fn pick_without_socket_env_exits_2() {
    let out = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .arg("pick")
        .env_remove("CDE_SOCKET")
        .output()
        .expect("spawn crucible");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}

#[test]
fn msg_round_trips_against_a_socket() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    let dir = std::env::temp_dir().join(format!("cde-cli-msg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("s.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let t = std::thread::spawn(move || {
        for reply in ["ok", "err nope"] {
            let (s, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(line, "open my%3Aname\n");
            writeln!(&s, "{reply}").unwrap();
        }
    });
    for (code, text) in [(0, "ok"), (1, "err nope")] {
        let out = Command::new(env!("CARGO_BIN_EXE_crucible"))
            .args(["msg", "open", "my%3Aname"])
            .env("CDE_SOCKET", &sock)
            .output()
            .expect("spawn crucible");
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), text);
    }
    t.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_without_command_execs_the_shell_in_cwd() {
    let dir = std::env::temp_dir().join(format!("cde-cli-resume-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(["resume", "--cwd"])
        .arg(&dir)
        .env("SHELL", "/bin/pwd")
        .output()
        .expect("spawn crucible");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("CDE restored this terminal in"), "{text}");
    assert!(
        text.contains(dir.canonicalize().unwrap().to_str().unwrap()),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_never_runs_the_command_without_enter() {
    use std::process::Stdio;
    let dir = std::env::temp_dir().join(format!("cde-cli-resume2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("ran");
    // EOF on stdin -> straight to the shell (here /bin/true), command not run.
    let out = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(["resume", "--cwd"])
        .arg(&dir)
        .arg("--")
        .arg(format!("touch {}", marker.display()))
        .env("SHELL", "/bin/true")
        .stdin(Stdio::null())
        .output()
        .expect("spawn crucible");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("Last command: touch"));
    assert!(!marker.exists(), "command ran without Enter");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_runs_the_command_on_enter() {
    use std::io::Write;
    use std::process::Stdio;
    let dir = std::env::temp_dir().join(format!("cde-cli-resume3-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(["resume", "--cwd"])
        .arg(&dir)
        .args(["--", "touch ran"])
        .env("SHELL", "/bin/sh")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn crucible");
    // After the command resume execs an interactive shell, which exits at EOF.
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    assert!(child.wait().unwrap().success());
    assert!(dir.join("ran").exists(), "command did not run on Enter");
    let _ = std::fs::remove_dir_all(&dir);
}

/// While the restored command runs, its parent is still `crucible resume` with the banner argv,
/// so CDE's capture (`ResumeWrapper::from_argv`) keeps recording the command across the next restart.
#[test]
fn resume_stays_resident_and_capturable_while_the_command_runs() {
    use std::io::Write;
    use std::process::Stdio;
    let dir = std::env::temp_dir().join(format!("cde-cli-resume4-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cmd = "echo ran; cat /proc/$PPID/cmdline > parent; sleep 0";
    let mut child = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(["resume", "--cwd"])
        .arg(&dir)
        .args(["--", cmd])
        .env("SHELL", "/bin/sh")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn crucible");
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("ran"));
    let raw = std::fs::read(dir.join("parent")).expect("command recorded its parent");
    let argv: Vec<String> = raw
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    assert!(argv.iter().any(|a| a == "resume"), "{argv:?}");
    assert!(argv.iter().any(|a| a == "--cwd"), "{argv:?}");
    let cap =
        crucible_persist::ResumeWrapper::from_argv(&argv, "crucible").expect("banner argv decodes");
    assert_eq!(cap.command.as_deref(), Some(cmd));
    assert_eq!(cap.cwd, dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Handler invocation under a minimal environment: no `CDE_SOCKET`, only `XDG_RUNTIME_DIR`; the
/// socket is found in `$XDG_RUNTIME_DIR/cde/` and the pid link becomes a `focus-pid` line.
#[test]
fn url_finds_the_socket_under_xdg_runtime_dir() {
    use std::io::{BufRead, BufReader, Write};
    let dir = std::env::temp_dir().join(format!("cde-url-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("cde")).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(dir.join("cde/cde-test.sock")).unwrap();
    let server = std::thread::spawn(move || {
        // The handler's liveness probe connects and closes first: skip empty connections.
        loop {
            let (s, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            if line.is_empty() {
                continue;
            }
            let mut w = s;
            writeln!(w, "ok x").unwrap();
            return line;
        }
    });
    let out = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(["url", "cde:focus?pid=4242"])
        .env_clear()
        .env("XDG_RUNTIME_DIR", &dir)
        .output()
        .expect("spawn crucible");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(server.join().unwrap().trim_end(), "focus-pid 4242");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn url_help_and_malformed_url() {
    let out = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(["url", "--help"])
        .env_clear()
        .output()
        .expect("spawn crucible");
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("usage: crucible url"));
    // PATH is empty, so no notify-send fires from the test.
    let out = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(["url", "cde:focus?pid=0"])
        .env_clear()
        .output()
        .expect("spawn crucible");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}

/// L1: a Wayland socket that cannot be bound is a clean startup error (exit 1 with the socket
/// diagnostic), raised before any backend initialises. `WAYLAND_DISPLAY`/`DISPLAY` are removed so a
/// wrong ordering fails the assertions instead of opening a window.
#[test]
fn winit_exits_1_with_a_diagnostic_when_the_wayland_socket_cannot_be_bound() {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let dir = std::env::temp_dir().join(format!("cde-sock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .arg("--winit")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .env("XDG_RUNTIME_DIR", dir.join("no-such-runtime-dir"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (mut out, mut err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let out_reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let err_reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let output = format!(
        "{}{}",
        out_reader.join().unwrap(),
        err_reader.join().unwrap()
    );
    let _ = std::fs::remove_dir_all(&dir);
    let status = status.unwrap_or_else(|| panic!("--winit hung (killed after 20 s): {output}"));
    assert_eq!(status.code(), Some(1), "{output}");
    assert!(
        output.contains("cannot create the Wayland socket"),
        "missing the socket diagnostic: {output}"
    );
}

#[test]
fn check_runtime_device_without_value_is_a_usage_error() {
    let out = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(["check-runtime", "--device"])
        .output()
        .expect("spawn crucible");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("usage: crucible check-runtime"),
        "{out:?}"
    );
}

/// An explicitly named device that cannot be opened is a FAIL naming the path, never a fallback.
#[test]
fn check_runtime_explicit_missing_device_fails_naming_the_path() {
    let out = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(["check-runtime", "--device", "/nonexistent/renderD999"])
        .output()
        .expect("spawn crucible");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.lines()
            .any(|l| l.starts_with("FAIL ") && l.contains("/nonexistent/renderD999")),
        "{text}"
    );
}
