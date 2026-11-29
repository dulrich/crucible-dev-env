//! Attribution for `crucible mem`: subtree sums, window apps, cterm daemons and their thin clients.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crucible_persist::capture::{ProcEnv, ProcInfo, ProcSnapshot, is_shell_program};
use crucible_persist::{crucible_subcommand, is_cde_process};

use super::{Row, read_rollup};

/// Whether a process is skipped when labelling: a shell or one of CDE's own `crucible` processes
/// (resume/relaunch wrappers, the overlay host, `crucible mem` itself).
fn skipped_in_label(p: &ProcInfo, own: &str) -> bool {
    is_cde_process(&p.argv, &p.comm, own)
        || p.argv.first().is_some_and(|a| is_shell_program(a))
        || (p.argv.is_empty() && is_shell_program(&p.comm))
}

/// Whether `argv[0]` is `cterm` (basename).
fn is_cterm(argv: &[String]) -> bool {
    argv.first()
        .is_some_and(|a| Path::new(a).file_name().is_some_and(|n| n == "cterm"))
}

/// Whether `argv` is a resident cterm daemon: argv[0] basename `cterm`, argv[1] `daemon`.
fn is_cterm_daemon(argv: &[String]) -> bool {
    is_cterm(argv) && argv.get(1).is_some_and(|a| a == "daemon")
}

/// The subtree of `root` with depths; a visited set guards against cycles.
pub(super) fn subtree(kids: &HashMap<u32, Vec<u32>>, root: u32) -> Vec<(u32, usize)> {
    let mut tree = vec![(root, 0usize)];
    let mut seen = HashSet::from([root]);
    let mut i = 0;
    while i < tree.len() {
        let (p, d) = tree[i];
        for &k in kids.get(&p).map_or(&[][..], Vec::as_slice) {
            if seen.insert(k) {
                tree.push((k, d + 1));
            }
        }
        i += 1;
    }
    tree
}

/// Sums a subtree into a row labelled `label`, plus ` › <deepest non-skipped process>` and the
/// ` (overlay)` suffix when the subtree holds the overlay host.
pub(super) fn subtree_row(
    proc_root: &Path,
    procs: &ProcSnapshot,
    tree: &[(u32, usize)],
    mut label: String,
    own: &str,
) -> Row {
    let (mut pss, mut swap, mut unreadable) = (0, 0, false);
    let mut best: Option<(usize, u64, Reverse<u32>)> = None;
    let mut overlay = false;
    for &(p, d) in tree {
        let mem = read_rollup(proc_root, p);
        unreadable |= mem.is_none();
        let (a, b) = mem.unwrap_or((0, 0));
        pss += a;
        swap += b;
        let Some(info) = procs.get(p) else {
            continue;
        };
        overlay |= crucible_subcommand(&info.argv, own) == Some("overlay-host");
        if d > 0 && !skipped_in_label(info, own) {
            // Deepest first, then largest PSS, then lowest pid (deterministic).
            best = best.max(Some((d, a, Reverse(p))));
        }
    }
    if let Some((_, _, Reverse(p))) = best {
        let n = procs
            .get(p)
            .map_or_else(|| format!("[{p}]"), |i| i.comm.clone());
        let _ = write!(label, " › {n}");
    }
    if overlay {
        label.push_str(" (overlay)");
    }
    Row {
        pss_kb: pss,
        swap_kb: swap,
        procs: tree.len(),
        label,
        unreadable,
    }
}

/// The app a daemon window runs: the deepest process that is neither a shell nor one of CDE's
/// own (ties: lowest pid), else the deepest shell, else the window's root (`crucible resume` for a restore banner not yet confirmed).
fn window_app(procs: &ProcSnapshot, tree: &[(u32, usize)], own: &str) -> String {
    let pick = |skip_shells: bool| {
        tree.iter()
            .filter_map(|&(p, d)| procs.get(p).map(|i| (p, d, i)))
            .filter(|(_, _, i)| {
                if skip_shells {
                    !skipped_in_label(i, own)
                } else {
                    !is_cde_process(&i.argv, &i.comm, own)
                }
            })
            .max_by_key(|&(p, d, _)| (d, Reverse(p)))
            .map(|(_, _, i)| i.comm.clone())
    };
    pick(true)
        .or_else(|| pick(false))
        .or_else(|| {
            tree.first().and_then(|&(p, _)| procs.get(p)).map(|i| {
                crucible_subcommand(&i.argv, own)
                    .map_or_else(|| i.comm.clone(), |s| format!("crucible {s}"))
            })
        })
        .unwrap_or_else(|| "?".into())
}

/// Which kind of cterm daemon serves the compositor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DaemonKind {
    /// Its environment names the compositor's Wayland socket.
    Legacy,
    /// `cterm.service`: no `WAYLAND_DISPLAY`, the compositor's `XDG_RUNTIME_DIR`.
    Service,
}

/// What [`daemon_rows`] needs to find the daemons serving one compositor.
pub(super) struct DaemonScope<'a> {
    /// The `/proc` root every read goes through.
    pub proc_root: &'a Path,
    /// The process snapshot.
    pub procs: &'a ProcSnapshot,
    /// Parent to children.
    pub kids: &'a HashMap<u32, Vec<u32>>,
    /// The compositor's pid.
    pub pid: u32,
    /// Daemons count only when owned by this uid.
    pub uid: u32,
    /// The compositor's Wayland socket (a compositor child's, when one yielded one).
    pub socket: Option<&'a Path>,
    /// The compositor's runtime directory.
    pub runtime: Option<&'a Path>,
    /// Pids already counted in the compositor's children.
    pub counted: &'a HashSet<u32>,
    /// The compositor's direct children.
    pub top: &'a [u32],
    /// CDE's own executable basename.
    pub own: &'a str,
}

impl DaemonScope<'_> {
    /// Classifies process `p` once: `None` unless it is an uncounted cterm daemon owned by the uid
    /// with a readable environment that matches the compositor as legacy or service.
    fn classify(&self, p: u32, info: &ProcInfo) -> Option<DaemonKind> {
        if p == self.pid
            || self.counted.contains(&p)
            || !is_cterm_daemon(&info.argv)
            || !fs::metadata(self.proc_root.join(p.to_string())).is_ok_and(|m| m.uid() == self.uid)
        {
            return None;
        }
        let env = ProcEnv::read(self.proc_root, p)?;
        if self
            .socket
            .is_some_and(|s| env.wayland_socket().is_some_and(|w| w == s))
        {
            Some(DaemonKind::Legacy)
        } else if self
            .runtime
            .is_some_and(|r| env.get("WAYLAND_DISPLAY").is_none() && env.runtime_dir() == Some(r))
        {
            Some(DaemonKind::Service)
        } else {
            None
        }
    }
}

/// The cterm daemon rows for the daemons serving this compositor (see [`DaemonScope`]): one row
/// per daemon, then the per-app rows. Two kinds are selected ([`DaemonKind`]):
/// - legacy: the daemon's environment names a Wayland display and its resolved socket equals
///   `socket` (only when a compositor child yielded one);
/// - service (`cterm.service`, one per user): the environment is readable, has NO
///   `WAYLAND_DISPLAY`, and its `XDG_RUNTIME_DIR` equals `runtime` (the compositor's own, else a
///   child's). Independent of `socket`; an unreadable environment is never selected.
///
/// Thin clients (compositor children named `cterm` with no child process) are attributed to the
/// service daemon when one is selected, else to the first legacy daemon. Each daemon's own
/// children are counted once, in its own row.
pub(super) fn daemon_rows(scope: &DaemonScope<'_>) -> (Vec<Row>, Vec<u32>) {
    let DaemonScope {
        proc_root,
        procs,
        kids,
        top,
        own,
        ..
    } = *scope;
    // Each candidate's environment is read once, by `classify`.
    let mut found: Vec<(u32, DaemonKind)> = procs
        .iter()
        .filter_map(|(p, info)| scope.classify(p, info).map(|k| (p, k)))
        .collect();
    found.sort_unstable_by_key(|&(p, _)| p);
    let of_kind = |kind| {
        found
            .iter()
            .filter(move |&&(_, k)| k == kind)
            .map(|&(p, _)| p)
    };
    let legacy: Vec<u32> = of_kind(DaemonKind::Legacy).collect();
    let service: Vec<u32> = of_kind(DaemonKind::Service).collect();
    let thin_owner = service.first().or(legacy.first()).copied();
    let daemons: Vec<u32> = legacy.into_iter().chain(service).collect();
    // Thin clients (a `cterm` child of the compositor with no child of its own) belong to a
    // daemon row, not their own rows.
    let thin: Vec<u32> = if daemons.is_empty() {
        Vec::new()
    } else {
        top.iter()
            .copied()
            .filter(|c| {
                kids.get(c).is_none_or(Vec::is_empty)
                    && procs
                        .get(*c)
                        .is_some_and(|i| !is_cterm_daemon(&i.argv) && is_cterm(&i.argv))
            })
            .collect()
    };
    let mut rows: Vec<Row> = Vec::new();
    let mut apps: Vec<Row> = Vec::new();
    for d in daemons {
        let windows: &[u32] = kids.get(&d).map_or(&[][..], Vec::as_slice);
        let mut mine: Vec<(u32, usize)> = vec![(d, 0)];
        if Some(d) == thin_owner {
            mine.extend(thin.iter().map(|&c| (c, 0)));
        }
        let mut row = subtree_row(proc_root, procs, &mine, String::new(), own);
        row.label = format!(
            "cterm daemon (+{} window{})",
            windows.len(),
            if windows.len() == 1 { "" } else { "s" }
        );
        rows.push(row);
        // Each window's subtree counts toward its app, summed by app name.
        for &w in windows {
            let tree = subtree(kids, w);
            let label = window_app(procs, &tree, own);
            let r = subtree_row(proc_root, procs, &tree, String::new(), own);
            match apps.iter_mut().find(|a| a.label == label) {
                Some(a) => a.absorb(&r),
                None => apps.push(Row { label, ..r }),
            }
        }
    }
    rows.extend(apps);
    (rows, thin)
}
