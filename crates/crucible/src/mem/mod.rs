//! `crucible mem [--pid <n>]` — real memory (PSS and swap) per logical app of a running CDE.
//!
//! Every direct child of the compositor process is one logical app (a terminal, a browser,
//! Xwayland, ...); its whole process subtree is summed from `/proc/<pid>/smaps_rollup`. Read-only
//! on `/proc`: no IPC, no compositor involvement. Every `/proc` read goes through a `proc_root`
//! parameter so the core is tested on a fixture tree.
//!
//! Layout: this module holds the arguments, the report types and [`build_report`]; `attribution`
//! sums subtrees and attributes daemon and thin-client windows; `format` renders the table.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crucible_persist::capture::{ProcEnv, ProcSnapshot, ancestors};
use crucible_persist::crucible_subcommand;

use crate::cli::{Parsed, help_requested};

mod attribution;
mod format;
#[cfg(test)]
mod tests;

use attribution::{DaemonScope, daemon_rows, subtree, subtree_row};
pub use format::format_report;

/// Usage text for `crucible mem --help`.
pub const USAGE: &str = "usage: crucible mem [--pid <n>]\n\nReal memory per logical app of a running CDE: one row per direct child process of the compositor\n(PSS, swap, process count, label), largest PSS first, then the compositor itself and a TOTAL.\nPSS and swap are summed over the child's whole process subtree from /proc/<pid>/smaps_rollup. The\nlabel is the child's name plus the deepest process under it that is not a shell and\nnot one of CDE's own `crucible` processes (ties: largest PSS), e.g. `ghostty › htop`. A child whose\nsubtree holds the overlay host gets ` (overlay)` appended. A cterm daemon serving this compositor (owned by you, with the same\nWAYLAND_DISPLAY, or a service daemon with none and the same XDG_RUNTIME_DIR) gets one row, `cterm daemon (+N windows)`: the daemon plus its thin clients\n(compositor children named cterm with no child process). What runs in its windows is not in that row:\neach window counts toward its app (the deepest process that is not a shell or one of CDE's own, else\nthe shell), and windows running the same app share one row, e.g. `claude`, `htop`.\n\n  --pid <n>    the compositor's pid. Without it, the compositor is the process owned by you whose\n               command is `crucible` with `--winit` or `--tty-udev`; with several, the one that is an\n               ancestor of this command, else the lowest pid. None found: message on stderr, exit 1.\n  -h, --help   print this usage and exit 0\n\nOnly processes CDE spawned itself are counted: D-Bus-activated apps parented to `systemd --user`\nare not. A process that is unreadable or vanished counts as zero and its row is marked `*`.\n";

/// Parsed arguments.
#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    /// `--pid`, if given.
    pub pid: Option<u32>,
}

/// Parses the arguments; `--help`/`-h` (not as the `--pid` value) is [`Parsed::Help`].
///
/// # Errors
/// A message for an unknown argument or a missing/invalid `--pid` value.
pub fn parse_args(args: &[String]) -> Result<Parsed<Args>, String> {
    if help_requested(args, &["--pid"], false) {
        return Ok(Parsed::Help);
    }
    let mut pid = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--pid" => {
                if pid.is_some() {
                    return Err("--pid given twice".into());
                }
                let v = it.next().ok_or("--pid needs a value")?;
                let n: u32 = v
                    .parse()
                    .map_err(|_| format!("--pid: {v:?} is not a pid"))?;
                if n == 0 {
                    return Err("--pid: 0 is not a pid".into());
                }
                pid = Some(n);
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(Parsed::Run(Args { pid }))
}

/// `(pss_kb, swap_pss_kb)` from the text of an `smaps_rollup` file; a missing field is 0.
fn parse_rollup(text: &str) -> (u64, u64) {
    let field = |name: &str| {
        text.lines()
            .find_map(|l| {
                l.strip_prefix(name)?
                    .split_whitespace()
                    .next()?
                    .parse()
                    .ok()
            })
            .unwrap_or(0)
    };
    (field("Pss:"), field("SwapPss:"))
}

fn read_rollup(proc_root: &Path, pid: u32) -> Option<(u64, u64)> {
    let text = fs::read_to_string(proc_root.join(pid.to_string()).join("smaps_rollup")).ok()?;
    Some(parse_rollup(&text))
}

/// The compositor pid: the process owned by `uid` whose argv[0] is `crucible` (basename) with a
/// `--winit` or `--tty-udev` argument. Several: an ancestor of `self_pid` wins, else the lowest.
#[must_use]
pub fn find_compositor(proc_root: &Path, uid: u32, self_pid: u32, own: &str) -> Option<u32> {
    let mut found: Vec<u32> = ProcSnapshot::read(proc_root)
        .iter()
        .filter(|(pid, p)| {
            crucible_subcommand(&p.argv, own).is_some()
                && p.argv.iter().any(|a| a == "--winit" || a == "--tty-udev")
                && fs::metadata(proc_root.join(pid.to_string())).is_ok_and(|m| m.uid() == uid)
        })
        .map(|(pid, _)| pid)
        .collect();
    found.sort_unstable();
    let up = ancestors(proc_root, self_pid, 64);
    found
        .iter()
        .copied()
        .find(|p| up.contains(p))
        .or_else(|| found.first().copied())
}

/// One output row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// PSS in kB.
    pub pss_kb: u64,
    /// Swap (SwapPss) in kB.
    pub swap_kb: u64,
    /// Processes counted.
    pub procs: usize,
    /// Display label.
    pub label: String,
    /// Some process in the row was unreadable or vanished (counted as zero).
    pub unreadable: bool,
}

impl Row {
    /// Adds `other`'s numbers into this row (the label is kept).
    fn absorb(&mut self, other: &Row) {
        self.pss_kb += other.pss_kb;
        self.swap_kb += other.swap_kb;
        self.procs += other.procs;
        self.unreadable |= other.unreadable;
    }
}

/// The whole report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// One row per direct child of the compositor, PSS descending.
    pub children: Vec<Row>,
    /// The compositor's own process.
    pub compositor: Row,
    /// Sum of everything above.
    pub total: Row,
}

/// Builds the report for the compositor `pid` from a `/proc`-shaped tree; cterm daemons count
/// only when owned by `uid`.
#[must_use]
pub fn build_report(proc_root: &Path, pid: u32, uid: u32, own: &str) -> Report {
    let procs = ProcSnapshot::read(proc_root);
    let mut kids = procs.children();
    // The compositor is never anybody's child here (also guards a pid-1 style self-parent).
    for list in kids.values_mut() {
        list.retain(|&p| p != pid);
    }
    let name = |p: u32| {
        procs
            .get(p)
            .map_or_else(|| format!("[{p}]"), |i| i.comm.clone())
    };

    let mut children: Vec<Row> = Vec::new();
    let mut top_rows: Vec<(u32, Row)> = Vec::new();
    let mut counted: HashSet<u32> = HashSet::new();
    let top: &[u32] = kids.get(&pid).map_or(&[][..], Vec::as_slice);
    for &child in top {
        let tree = subtree(&kids, child);
        counted.extend(tree.iter().map(|&(p, _)| p));
        top_rows.push((
            child,
            subtree_row(proc_root, &procs, &tree, name(child), own),
        ));
    }
    // cterm daemons serving this compositor: detached into their own session, so they are not
    // descendants; matched by the resolved Wayland socket path of the first compositor child.
    // Each child's environment is read once.
    let child_envs: Vec<ProcEnv> = top
        .iter()
        .filter_map(|&c| ProcEnv::read(proc_root, c))
        .collect();
    let socket = child_envs.iter().find_map(ProcEnv::wayland_socket);
    // The runtime directory a service daemon must share: the compositor's, else a child's.
    let absolute_runtime = |e: &ProcEnv| {
        e.runtime_dir()
            .filter(|d| d.is_absolute())
            .map(Path::to_path_buf)
    };
    let runtime = ProcEnv::read(proc_root, pid)
        .and_then(|e| absolute_runtime(&e))
        .or_else(|| child_envs.iter().find_map(absolute_runtime));
    let (rows, thin) = daemon_rows(&DaemonScope {
        proc_root,
        procs: &procs,
        kids: &kids,
        pid,
        uid,
        socket: socket.as_deref(),
        runtime: runtime.as_deref(),
        counted: &counted,
        top,
        own,
    });
    children.extend(rows);
    top_rows.retain(|(p, _)| !thin.contains(p));
    children.extend(top_rows.into_iter().map(|(_, r)| r));
    children.sort_by(|a, b| b.pss_kb.cmp(&a.pss_kb).then_with(|| a.label.cmp(&b.label)));

    let mem = read_rollup(proc_root, pid);
    let (cp, cs) = mem.unwrap_or((0, 0));
    let compositor = Row {
        pss_kb: cp,
        swap_kb: cs,
        procs: 1,
        label: format!("{} (compositor)", name(pid)),
        unreadable: mem.is_none(),
    };
    let mut total = Row {
        pss_kb: 0,
        swap_kb: 0,
        procs: 0,
        label: "TOTAL".into(),
        unreadable: false,
    };
    for r in std::iter::once(&compositor).chain(&children) {
        total.absorb(r);
    }
    Report {
        children,
        compositor,
        total,
    }
}

/// Runs the subcommand; returns the exit code.
pub fn run(args: &[String]) -> i32 {
    let parsed = match crate::cli::parse_or_exit("mem", USAGE, parse_args(args)) {
        Ok(v) => v,
        Err(code) => return code,
    };
    let proc_root = Path::new("/proc");
    let uid = rustix::process::getuid().as_raw();
    // CDE's own basename, resolved once for the whole report.
    let own = crucible_persist::own_exe_name();
    let pid = parsed
        .pid
        .or_else(|| find_compositor(proc_root, uid, std::process::id(), &own));
    let Some(pid) = pid else {
        eprintln!("crucible mem: no running CDE compositor found (pass --pid <n>)");
        return 1;
    };
    if !proc_root.join(pid.to_string()).is_dir() {
        eprintln!("crucible mem: no process {pid}");
        return 1;
    }
    print!(
        "{}",
        format_report(pid, &build_report(proc_root, pid, uid, &own))
    );
    0
}
