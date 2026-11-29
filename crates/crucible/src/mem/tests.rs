//! Tests for `crucible mem` over fixture `/proc` trees.

use super::*;
use std::path::PathBuf;

struct Fixture(PathBuf);
impl Fixture {
    fn new(tag: &str) -> Self {
        let d = std::env::temp_dir().join(format!("cde-mem-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        Self(d)
    }
    /// `rollup`: `Some((pss, swap))` writes smaps_rollup; `None` leaves it unreadable.
    fn proc(&self, pid: u32, ppid: u32, comm: &str, argv: &[&str], rollup: Option<(u64, u64)>) {
        let d = self.0.join(pid.to_string());
        fs::create_dir_all(&d).unwrap();
        fs::write(
            d.join("stat"),
            format!("{pid} ({comm}) S {ppid} 1 1 0 -1 0"),
        )
        .unwrap();
        fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
        let mut cmd = argv.join("\0");
        cmd.push('\0');
        fs::write(d.join("cmdline"), cmd).unwrap();
        if let Some((p, s)) = rollup {
            fs::write(
                d.join("smaps_rollup"),
                format!("Rss: 1 kB\nPss:   {p} kB\nSwapPss:  {s} kB\n"),
            )
            .unwrap();
        }
    }
    /// Writes `/proc/<pid>/environ` as NUL-separated `K=V`.
    fn environ(&self, pid: u32, vars: &[(&str, &str)]) {
        let env: String = vars.iter().map(|(k, v)| format!("{k}={v}\0")).collect();
        fs::write(self.0.join(pid.to_string()).join("environ"), env).unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The fixture files are owned by the live user, so that is the uid the tests pass.
fn uid() -> u32 {
    rustix::process::getuid().as_raw()
}

fn s(a: &[&str]) -> Vec<String> {
    a.iter().map(ToString::to_string).collect()
}

#[test]
fn groups_subtrees_labels_skip_wrappers_and_shells_and_sorts() {
    let f = Fixture::new("tree");
    f.proc(
        10,
        1,
        "crucible",
        &["/x/crucible", "--winit"],
        Some((100, 1)),
    );
    // ghostty -> crucible resume -> bash -> htop
    f.proc(20, 10, "ghostty", &["ghostty"], Some((1000, 10)));
    f.proc(
        21,
        20,
        "crucible",
        &["/x/crucible", "resume", "--cwd", "/"],
        Some((50, 0)),
    );
    f.proc(22, 21, "bash", &["-bash"], Some((20, 0)));
    f.proc(23, 22, "htop", &["htop"], Some((30, 5)));
    // idle terminal: only a wrapper-less shell
    f.proc(30, 10, "ghostty", &["ghostty"], Some((400, 0)));
    f.proc(31, 30, "bash", &["bash"], Some((10, 0)));
    // browser with two same-depth helpers: the larger PSS labels it
    f.proc(40, 10, "firefox-bin", &["firefox-bin"], Some((3000, 100)));
    f.proc(41, 40, "Isolated Web Co", &["x"], Some((10, 0)));
    f.proc(42, 40, "WebExtensions", &["x"], Some((90, 0)));
    // not a child of the compositor
    f.proc(50, 1, "other", &["other"], Some((9999, 0)));

    let r = build_report(&f.0, 10, uid(), "crucible");
    let labels: Vec<_> = r.children.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(
        labels,
        ["firefox-bin › WebExtensions", "ghostty › htop", "ghostty"]
    );
    assert_eq!(r.children[1].pss_kb, 1100);
    assert_eq!(r.children[1].swap_kb, 15);
    assert_eq!(r.children[1].procs, 4);
    assert_eq!(r.total.pss_kb, 100 + 3100 + 1100 + 410);
    assert_eq!(r.total.procs, 1 + 3 + 4 + 2);
    assert!(!r.total.unreadable);
}

#[test]
fn overlay_host_is_suffixed_and_cde_processes_never_label() {
    let f = Fixture::new("overlay");
    f.proc(10, 1, "crucible", &["/x/crucible", "--winit"], None);
    // terminal -> crucible overlay-host
    f.proc(20, 10, "ghostty", &["ghostty"], Some((100, 0)));
    f.proc(
        21,
        20,
        "crucible",
        &["/x/crucible", "overlay-host", "--socket", "/s"],
        Some((10, 0)),
    );
    // terminal -> shell -> crucible mem
    f.proc(30, 10, "ghostty", &["ghostty"], Some((200, 0)));
    f.proc(31, 30, "bash", &["bash"], Some((10, 0)));
    f.proc(32, 31, "crucible", &["crucible", "mem"], Some((10, 0)));
    let r = build_report(&f.0, 10, uid(), "crucible");
    let labels: Vec<_> = r.children.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(labels, ["ghostty", "ghostty (overlay)"]);
}

#[test]
fn report_columns_take_their_widths_from_the_content() {
    let row = |pss_kb, procs, label: &str| Row {
        pss_kb,
        swap_kb: 0,
        procs,
        label: label.into(),
        unreadable: false,
    };
    let r = Report {
        children: vec![row(10240, 3, "ghostty")],
        compositor: row(2048, 1, "crucible"),
        total: row(12288, 4, "TOTAL"),
    };
    // Before (fixed widths 11/11/5), the header row was
    // "        PSS         SWAP  PROCS  APP (compositor pid 10)" and the child row
    // "   10.0 MiB      0.0 MiB      3  ghostty".
    let lines = [
        "     PSS     SWAP  PROCS  APP (compositor pid 10)",
        "10.0 MiB  0.0 MiB      3  ghostty",
        " 2.0 MiB  0.0 MiB      1  crucible",
        "12.0 MiB  0.0 MiB      4  TOTAL",
    ];
    assert_eq!(format_report(10, &r), lines.join("\n") + "\n");
}

#[test]
fn unreadable_process_counts_zero_and_is_flagged() {
    let f = Fixture::new("unread");
    f.proc(10, 1, "crucible", &["crucible", "--winit"], Some((100, 0)));
    f.proc(20, 10, "foot", &["foot"], Some((500, 0)));
    f.proc(21, 20, "gone", &["gone"], None);
    let r = build_report(&f.0, 10, uid(), "crucible");
    assert_eq!(r.children[0].pss_kb, 500);
    assert!(r.children[0].unreadable);
    assert!(r.total.unreadable);
    let text = format_report(10, &r);
    assert!(text.contains("foot › gone *"));
    assert!(text.contains("* some processes"));
}

#[test]
fn compositor_discovery_prefers_ancestor_then_lowest() {
    let f = Fixture::new("find");
    let uid = rustix::process::getuid().as_raw();
    f.proc(5, 1, "crucible", &["/a/crucible", "--tty-udev"], None);
    f.proc(8, 1, "crucible", &["/a/crucible", "--winit"], None);
    f.proc(9, 1, "crucible", &["/a/crucible", "pick"], None);
    f.proc(12, 8, "sh", &["sh"], None);
    f.proc(13, 12, "crucible", &["crucible", "mem"], None);
    assert_eq!(find_compositor(&f.0, uid, 13, "crucible"), Some(8));
    assert_eq!(find_compositor(&f.0, uid, 99, "crucible"), Some(5));
    assert_eq!(
        find_compositor(&f.0, uid.wrapping_add(1), 13, "crucible"),
        None
    );
}

#[test]
fn args_parse_strictly() {
    assert_eq!(parse_args(&s(&["--help"])), Ok(Parsed::Help));
    assert_eq!(
        parse_args(&s(&["--pid", "42"])),
        Ok(Parsed::Run(Args { pid: Some(42) }))
    );
    assert_eq!(parse_args(&s(&[])), Ok(Parsed::Run(Args { pid: None })));
    assert!(parse_args(&s(&["--pid", "x"])).is_err());
    assert!(parse_args(&s(&["--pid"])).is_err());
    assert!(parse_args(&s(&["--pid", "0"])).is_err());
    assert!(parse_args(&s(&["--bogus"])).is_err());
}

/// Compositor 10 (child cterm 20 on wayland-1) plus the given daemon-side processes.
fn daemon_fixture(tag: &str) -> Fixture {
    let f = Fixture::new(tag);
    f.proc(
        10,
        1,
        "crucible",
        &["/x/crucible", "--winit"],
        Some((100, 0)),
    );
    f.proc(20, 10, "cterm", &["/x/cterm"], Some((300, 0)));
    f.environ(
        20,
        &[
            ("HOME", "/h"),
            ("XDG_RUNTIME_DIR", "/run/user/1"),
            ("WAYLAND_DISPLAY", "wayland-1"),
        ],
    );
    // resident daemon on wayland-1: two windows, one running htop
    f.proc(60, 1, "cterm", &["/x/cterm", "daemon"], Some((500, 7)));
    f.environ(
        60,
        &[
            ("XDG_RUNTIME_DIR", "/run/user/1"),
            ("WAYLAND_DISPLAY", "wayland-1"),
        ],
    );
    f.proc(61, 60, "bash", &["-bash"], Some((20, 0)));
    f.proc(62, 61, "htop", &["htop"], Some((30, 1)));
    f.proc(63, 60, "zsh", &["zsh"], Some((10, 0)));
    f
}

#[test]
fn matching_cterm_daemon_gets_one_row_with_its_window_count() {
    let f = daemon_fixture("daemon");
    let r = build_report(&f.0, 10, uid(), "crucible");
    let d: Vec<_> = r
        .children
        .iter()
        .filter(|c| c.label.starts_with("cterm daemon"))
        .collect();
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].label, "cterm daemon (+2 windows)");
    // the daemon itself plus thin client 20; the windows' apps are not counted here
    assert_eq!((d[0].pss_kb, d[0].swap_kb, d[0].procs), (800, 7, 2));
    assert!(format_report(10, &r).contains("  cterm daemon (+2 windows)\n"));
    let row = |l: &str| {
        r.children
            .iter()
            .find(|c| c.label == l)
            .map(|c| (c.pss_kb, c.swap_kb, c.procs))
    };
    assert_eq!(
        row("htop"),
        Some((50, 1, 2)),
        "bash + htop, labelled by the app"
    );
    assert_eq!(
        row("zsh"),
        Some((10, 0, 1)),
        "a bare shell window is the shell"
    );
    assert_eq!(row("cterm"), None, "the thin client has no row of its own");
}

#[test]
fn total_includes_the_daemon_row() {
    let f = daemon_fixture("daemontotal");
    let r = build_report(&f.0, 10, uid(), "crucible");
    assert_eq!(r.children.len(), 3);
    assert_eq!(r.total.pss_kb, 100 + 300 + 560);
    assert_eq!(r.total.procs, 1 + 1 + 4);
}

#[test]
fn daemon_on_another_display_is_excluded() {
    let f = daemon_fixture("daemonother");
    f.proc(70, 1, "cterm", &["/y/cterm", "daemon"], Some((900, 0)));
    f.environ(
        70,
        &[
            ("XDG_RUNTIME_DIR", "/run/user/1"),
            ("WAYLAND_DISPLAY", "wayland-10"),
        ],
    );
    f.proc(71, 70, "bash", &["bash"], Some((10, 0)));
    let r = build_report(&f.0, 10, uid(), "crucible");
    assert_eq!(r.children.len(), 3);
    assert!(r.children.iter().all(|c| c.pss_kb != 910));
}

#[test]
fn cterm_without_daemon_argument_outside_the_tree_is_excluded() {
    let f = daemon_fixture("daemonplain");
    f.proc(
        80,
        1,
        "cterm",
        &["/x/cterm", "-e", "daemon"],
        Some((900, 0)),
    );
    f.environ(
        80,
        &[
            ("XDG_RUNTIME_DIR", "/run/user/1"),
            ("WAYLAND_DISPLAY", "wayland-1"),
        ],
    );
    f.proc(81, 1, "cterm", &["/x/cterm"], Some((900, 0)));
    f.environ(
        81,
        &[
            ("XDG_RUNTIME_DIR", "/run/user/1"),
            ("WAYLAND_DISPLAY", "wayland-1"),
        ],
    );
    let r = build_report(&f.0, 10, uid(), "crucible");
    let labels: Vec<_> = r.children.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(labels, ["cterm daemon (+2 windows)", "htop", "zsh"]);
}

#[test]
fn windows_of_one_app_share_a_row_and_a_standalone_cterm_keeps_its_own() {
    let f = daemon_fixture("daemonapps");
    f.proc(
        64,
        60,
        "crucible",
        &["/x/crucible", "resume", "--cwd", "/", "--", "htop"],
        Some((5, 0)),
    );
    f.proc(65, 64, "htop", &["htop"], Some((40, 0)));
    f.proc(30, 10, "cterm", &["/x/cterm"], Some((900, 0)));
    f.proc(31, 30, "bash", &["bash"], Some((10, 0)));
    // a restore banner not yet confirmed: only the wrapper runs
    f.proc(
        66,
        60,
        "crucible",
        &["/x/crucible", "resume", "--cwd", "/", "--", "vim"],
        Some((3, 0)),
    );
    let r = build_report(&f.0, 10, uid(), "crucible");
    let labels: Vec<_> = r
        .children
        .iter()
        .map(|c| (c.label.as_str(), c.pss_kb, c.procs))
        .collect();
    assert_eq!(
        labels,
        [
            ("cterm", 910, 2),
            ("cterm daemon (+4 windows)", 800, 2),
            ("htop", 95, 4),
            ("zsh", 10, 1),
            ("crucible resume", 3, 1),
        ]
    );
}

#[test]
fn same_display_name_in_another_runtime_dir_is_excluded() {
    let f = daemon_fixture("daemonforeign");
    f.proc(70, 1, "cterm", &["/y/cterm", "daemon"], Some((900, 0)));
    f.environ(
        70,
        &[
            ("XDG_RUNTIME_DIR", "/run/user/2"),
            ("WAYLAND_DISPLAY", "wayland-1"),
        ],
    );
    f.proc(71, 70, "bash", &["bash"], Some((10, 0)));
    let r = build_report(&f.0, 10, uid(), "crucible");
    assert_eq!(r.children.len(), 3);
    assert!(
        r.children
            .iter()
            .all(|c| c.pss_kb != 910 && c.pss_kb != 900)
    );
    assert_eq!(r.total.pss_kb, 100 + 300 + 560);
}

#[test]
fn absolute_wayland_display_without_runtime_dir_matches() {
    let f = Fixture::new("daemonabs");
    f.proc(
        10,
        1,
        "crucible",
        &["/x/crucible", "--winit"],
        Some((100, 0)),
    );
    f.proc(20, 10, "cterm", &["/x/cterm"], Some((300, 0)));
    f.environ(20, &[("WAYLAND_DISPLAY", "/s/wayland-1")]);
    f.proc(60, 1, "cterm", &["/x/cterm", "daemon"], Some((500, 0)));
    f.environ(60, &[("WAYLAND_DISPLAY", "/s/wayland-1")]);
    let r = build_report(&f.0, 10, uid(), "crucible");
    assert_eq!(r.children.len(), 1);
    assert_eq!(r.children[0].label, "cterm daemon (+0 windows)");
    assert_eq!(r.children[0].pss_kb, 800);
}

#[test]
fn daemon_without_a_resolvable_socket_is_excluded() {
    let f = daemon_fixture("daemonnosock");
    f.proc(70, 1, "cterm", &["/y/cterm", "daemon"], Some((900, 0)));
    f.environ(70, &[("WAYLAND_DISPLAY", "wayland-1")]);
    let r = build_report(&f.0, 10, uid(), "crucible");
    assert_eq!(r.children.len(), 3);
    assert_eq!(r.total.pss_kb, 100 + 300 + 560);
}

#[test]
fn thin_clients_attach_to_the_matching_daemon_despite_a_lower_foreign_pid() {
    let f = daemon_fixture("daemonlow");
    f.proc(50, 1, "cterm", &["/y/cterm", "daemon"], Some((900, 0)));
    f.environ(
        50,
        &[
            ("XDG_RUNTIME_DIR", "/run/user/2"),
            ("WAYLAND_DISPLAY", "wayland-1"),
        ],
    );
    let r = build_report(&f.0, 10, uid(), "crucible");
    let d = r
        .children
        .iter()
        .find(|c| c.label.starts_with("cterm daemon"))
        .unwrap();
    assert_eq!((d.pss_kb, d.procs), (800, 2));
    assert!(r.children.iter().all(|c| c.pss_kb != 900));
}

#[test]
fn row_absorb_sums_numbers_and_keeps_the_label() {
    let mut a = Row {
        pss_kb: 1,
        swap_kb: 2,
        procs: 3,
        label: "a".into(),
        unreadable: false,
    };
    let b = Row {
        pss_kb: 10,
        swap_kb: 20,
        procs: 30,
        label: "b".into(),
        unreadable: true,
    };
    a.absorb(&b);
    assert_eq!(
        (a.pss_kb, a.swap_kb, a.procs, a.unreadable),
        (11, 22, 33, true)
    );
    assert_eq!(a.label, "a");
}

/// Compositor 10 (its own runtime dir) with thin client 20 naming wayland-1, plus a service
/// daemon 70 (no `WAYLAND_DISPLAY`, runtime dir `rt`) with one window running htop.
fn service_fixture(tag: &str, rt: &str) -> Fixture {
    let f = Fixture::new(tag);
    f.proc(10, 1, "crucible", &["/x/crucible", "--winit"], None);
    f.environ(10, &[("XDG_RUNTIME_DIR", "/run/user/1")]);
    f.proc(20, 10, "cterm", &["/x/cterm"], Some((300, 0)));
    f.environ(
        20,
        &[
            ("XDG_RUNTIME_DIR", "/run/user/1"),
            ("WAYLAND_DISPLAY", "wayland-1"),
        ],
    );
    f.proc(70, 1, "cterm", &["/x/cterm", "daemon"], Some((900, 0)));
    f.environ(70, &[("XDG_RUNTIME_DIR", rt)]);
    f.proc(71, 70, "bash", &["bash"], Some((10, 0)));
    f.proc(72, 71, "htop", &["htop"], Some((30, 0)));
    f
}

fn daemon_rows_of(r: &Report) -> Vec<(&str, u64, usize)> {
    r.children
        .iter()
        .filter(|c| c.label.starts_with("cterm daemon"))
        .map(|c| (c.label.as_str(), c.pss_kb, c.procs))
        .collect()
}

#[test]
fn service_daemon_without_display_in_the_same_runtime_dir_gets_its_row() {
    let f = service_fixture("svc", "/run/user/1");
    let r = build_report(&f.0, 10, uid(), "crucible");
    // the daemon plus thin client 20; the window's app has its own row
    assert_eq!(daemon_rows_of(&r), [("cterm daemon (+1 window)", 1200, 2)]);
    assert!(
        r.children
            .iter()
            .any(|c| c.label == "htop" && c.pss_kb == 40)
    );
    assert!(r.children.iter().all(|c| c.label != "cterm"));
}

#[test]
fn service_daemon_in_another_runtime_dir_is_excluded() {
    let f = service_fixture("svcother", "/run/user/2");
    let r = build_report(&f.0, 10, uid(), "crucible");
    assert!(daemon_rows_of(&r).is_empty());
    assert!(r.children.iter().all(|c| c.pss_kb != 900));
}

#[test]
fn service_daemon_is_found_without_a_compositor_child_display() {
    let f = Fixture::new("svcnochild");
    f.proc(10, 1, "crucible", &["/x/crucible", "--winit"], None);
    f.environ(10, &[("XDG_RUNTIME_DIR", "/run/user/1")]);
    f.proc(70, 1, "cterm", &["/x/cterm", "daemon"], Some((900, 0)));
    f.environ(70, &[("XDG_RUNTIME_DIR", "/run/user/1")]);
    let r = build_report(&f.0, 10, uid(), "crucible");
    assert_eq!(daemon_rows_of(&r), [("cterm daemon (+0 windows)", 900, 1)]);
}

#[test]
fn coexisting_daemons_each_get_a_row_and_thin_clients_go_to_the_service_one() {
    let f = daemon_fixture("svccoexist");
    f.proc(70, 1, "cterm", &["/x/cterm", "daemon"], Some((900, 0)));
    f.environ(70, &[("XDG_RUNTIME_DIR", "/run/user/1")]);
    f.proc(71, 70, "zsh", &["zsh"], Some((10, 0)));
    let r = build_report(&f.0, 10, uid(), "crucible");
    let mut rows = daemon_rows_of(&r);
    rows.sort_unstable();
    assert_eq!(
        rows,
        [
            // legacy daemon 60 alone; service daemon 70 plus thin client 20
            ("cterm daemon (+1 window)", 1200, 2),
            ("cterm daemon (+2 windows)", 500, 1),
        ]
    );
    // each window subtree counted once: htop 50 (2 procs), zsh 10 + 10 (2 procs)
    assert_eq!(r.children.len(), 4);
    assert_eq!(r.total.procs, 1 + 1 + 2 + 2 + 2);
}

#[test]
fn service_daemon_with_unreadable_environment_is_excluded() {
    let f = service_fixture("svcunread", "/run/user/1");
    fs::remove_file(f.0.join("70").join("environ")).unwrap();
    let r = build_report(&f.0, 10, uid(), "crucible");
    assert!(daemon_rows_of(&r).is_empty());
}
