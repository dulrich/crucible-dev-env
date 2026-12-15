//! DDC/CI monitor input switching (`cycle-input`): the pure packet builder, sysfs bus
//! resolution and per-connector cycle bookkeeping, plus one tiny I/O function.
//!
//! The write goes straight to the display's `/dev/i2c-N` node (I2C slave 0x37), no `ddcutil`.
//! Access needs ddcutil's `60-ddcutil-i2c.rules` (`uaccess` on display i2c-dev nodes) on the host.
//! The monitors in use cannot report their input, so CDE tracks the cycle position itself.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use crucible_config::{OutputConfig, OutputInputs};

/// The DDC/CI 7-bit slave address of a display.
const DDC_ADDRESS: libc::c_ulong = 0x37;
/// The `I2C_SLAVE` ioctl request (`linux/i2c-dev.h`).
const I2C_SLAVE: libc::c_ulong = 0x0703;

/// Why a connector's DDC bus could not be found or written.
#[derive(Debug, thiserror::Error)]
pub enum DdcError {
    /// No `card*-<connector>` directory exists.
    #[error("no DRM connector `{0}` in sysfs")]
    NoConnector(String),
    /// Several connectors of that name qualify (two GPUs): never an arbitrary bus.
    #[error("connector `{0}` is ambiguous: several cards expose it")]
    Ambiguous(String),
    /// The connector directory has neither an `i2c-*` child nor a `ddc` link.
    #[error("connector `{0}` exposes no DDC bus")]
    NoBus(String),
    /// Opening or writing the bus failed.
    #[error("{}", io_message(.path, .source))]
    Io {
        /// The i2c-dev node.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
}

fn io_message(path: &Path, source: &io::Error) -> String {
    let hint = if source.kind() == io::ErrorKind::PermissionDenied {
        " (needs ddcutil's 60-ddcutil-i2c.rules, which grants `uaccess` on display i2c-dev nodes)"
    } else {
        ""
    };
    format!(
        "{}: {source} (errno {}){hint}",
        path.display(),
        source.raw_os_error().unwrap_or(0)
    )
}

/// The 7-byte DDC/CI "set VCP feature" packet `[src, 0x84, 0x03, vcp, 0x00, value, chk]`, where
/// `chk` is `0x6E` xor every earlier byte.
#[must_use]
pub fn packet(src: u8, vcp: u8, value: u8) -> [u8; 7] {
    let body = [src, 0x84, 0x03, vcp, 0x00, value];
    let chk = body.iter().fold(0x6E, |acc, b| acc ^ b);
    [body[0], body[1], body[2], body[3], body[4], body[5], chk]
}

/// The `/dev/i2c-N` node of `connector` under the DRM sysfs root `sysfs_drm`: among the
/// `card*-<connector>` directories, the single one whose `status` is `connected` (more than one is
/// ambiguous), else a sole match; then its `i2c-*` child, else the basename of its `ddc` link.
///
/// # Errors
/// [`DdcError`] when no (or no single) connector or bus is found.
pub fn resolve_bus(sysfs_drm: &Path, connector: &str) -> Result<PathBuf, DdcError> {
    let mut matches: Vec<PathBuf> = std::fs::read_dir(sysfs_drm)
        .map_err(|source| DdcError::Io {
            path: sysfs_drm.to_path_buf(),
            source,
        })?
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            name.to_str()
                .and_then(|n| n.strip_prefix("card"))
                .and_then(|n| n.split_once('-'))
                .is_some_and(|(digits, conn)| {
                    !digits.is_empty()
                        && digits.bytes().all(|b| b.is_ascii_digit())
                        && conn == connector
                })
        })
        .map(|entry| entry.path())
        .collect();
    matches.sort();
    let connected: Vec<PathBuf> = matches
        .iter()
        .filter(|dir| {
            std::fs::read_to_string(dir.join("status")).is_ok_and(|s| s.trim() == "connected")
        })
        .cloned()
        .collect();
    let dir = match (connected.as_slice(), matches.as_slice()) {
        ([one], _) | ([], [one]) => one.clone(),
        ([], []) => return Err(DdcError::NoConnector(connector.to_string())),
        _ => return Err(DdcError::Ambiguous(connector.to_string())),
    };
    let no_bus = || DdcError::NoBus(connector.to_string());
    let mut children: Vec<String> = std::fs::read_dir(&dir)
        .map_err(|source| DdcError::Io {
            path: dir.clone(),
            source,
        })?
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| {
            n.strip_prefix("i2c-")
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
        })
        .collect();
    children.sort();
    if let Some(child) = children.first() {
        return Ok(Path::new("/dev").join(child));
    }
    let link = std::fs::read_link(dir.join("ddc")).map_err(|_| no_bus())?;
    let base = link
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(no_bus)?;
    Ok(Path::new("/dev").join(base))
}

/// Writes one DDC/CI packet to the i2c-dev node `dev`: open read-write, select slave 0x37, one
/// `write` of all seven bytes (a short write is an error). Blocking; never call it on the event
/// loop.
///
/// # Errors
/// The open, ioctl or write error, or `WriteZero` on a short write.
pub fn write_vcp(dev: &Path, packet: &[u8; 7]) -> io::Result<()> {
    let mut file = OpenOptions::new().read(true).write(true).open(dev)?;
    // SAFETY: `file` owns a valid open fd for the duration of the call; I2C_SLAVE takes an int.
    #[allow(unsafe_code)]
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), I2C_SLAVE, DDC_ADDRESS) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    let n = file.write(packet)?;
    if n == packet.len() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::WriteZero,
            format!("short write: {n} of {} bytes", packet.len()),
        ))
    }
}

/// Resolves `connector`'s bus under `sysfs_drm` and writes `packet` to it. Blocking.
///
/// # Errors
/// [`DdcError`] from resolution or the write.
pub fn switch_input(
    sysfs_drm: &Path,
    connector: &str,
    packet: &[u8; 7],
) -> Result<PathBuf, DdcError> {
    let dev = resolve_bus(sysfs_drm, connector)?;
    write_vcp(&dev, packet).map_err(|source| DdcError::Io {
        path: dev.clone(),
        source,
    })?;
    Ok(dev)
}

/// Why a `cycle-input` press was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PressRefused {
    /// The connector has no `inputs` configured.
    #[error("no `inputs` configured for this connector")]
    NoInputs,
    /// A write for this connector has not completed.
    #[error("an input switch is already in flight for this connector")]
    InFlight,
}

/// An accepted press: what to write and how to commit it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Press {
    /// The index the cycle moves to once the write succeeds.
    pub target: usize,
    /// The cycle generation the press belongs to (see [`InputCycles::finish`]).
    pub epoch: u64,
    /// The target entry as written in the config.
    pub name: String,
    /// The packet to write.
    pub packet: [u8; 7],
}

#[derive(Debug, Default)]
struct Cycle {
    index: usize,
    in_flight: bool,
    /// Bumped when a reload resets the cycle, so a write begun before it cannot commit.
    epoch: u64,
}

/// Per-connector input-cycle state: the committed index and the one-write-in-flight rule.
#[derive(Debug, Default)]
pub struct InputCycles {
    cycles: BTreeMap<String, Cycle>,
}

impl InputCycles {
    /// Starts a press for `connector` against its configured `inputs`: the next entry modulo the
    /// list, one write per connector at a time.
    ///
    /// # Errors
    /// [`PressRefused`] when there is no cycle configured or a write is in flight.
    pub fn begin(
        &mut self,
        connector: &str,
        inputs: Option<&OutputInputs>,
    ) -> Result<Press, PressRefused> {
        let inputs = inputs
            .filter(|i| !i.entries.is_empty())
            .ok_or(PressRefused::NoInputs)?;
        let cycle = self.cycles.entry(connector.to_string()).or_default();
        if cycle.in_flight {
            return Err(PressRefused::InFlight);
        }
        let target = (cycle.index + 1) % inputs.entries.len();
        let entry = &inputs.entries[target];
        cycle.in_flight = true;
        Ok(Press {
            target,
            epoch: cycle.epoch,
            name: entry.name.clone(),
            packet: packet(
                inputs.method.source_address(),
                inputs.method.vcp(),
                entry.code,
            ),
        })
    }

    /// Records the end of a write begun with [`Self::begin`]. The index commits to `target` only on
    /// `ok` and only when no reload reset the cycle meanwhile (`epoch` unchanged). Returns whether
    /// it committed.
    pub fn finish(&mut self, connector: &str, epoch: u64, target: usize, ok: bool) -> bool {
        let Some(cycle) = self.cycles.get_mut(connector) else {
            return false;
        };
        cycle.in_flight = false;
        if ok && cycle.epoch == epoch {
            cycle.index = target;
            true
        } else {
            false
        }
    }

    /// A reload from `old` to `new` outputs: every connector whose input cycle (method and codes)
    /// changed or disappeared goes back to index 0.
    pub fn reset_changed(
        &mut self,
        old: &BTreeMap<String, OutputConfig>,
        new: &BTreeMap<String, OutputConfig>,
    ) {
        let inputs_of = |m: &'_ BTreeMap<String, OutputConfig>, c: &str| -> Option<OutputInputs> {
            m.get(c).and_then(|o| o.inputs.clone())
        };
        for (connector, cycle) in &mut self.cycles {
            let new_inputs = inputs_of(new, connector);
            if inputs_of(old, connector) != new_inputs {
                cycle.index = 0;
                cycle.epoch += 1;
            }
        }
    }

    /// The committed index for `connector` (0 when it never cycled).
    #[must_use]
    pub fn index(&self, connector: &str) -> usize {
        self.cycles.get(connector).map_or(0, |c| c.index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucible_config::{InputEntry, InputMethod};
    use std::fs;

    #[test]
    fn packets_match_the_measured_goldens() {
        assert_eq!(
            packet(0x51, 0x10, 0x64),
            [0x51, 0x84, 0x03, 0x10, 0x00, 0x64, 0xcc]
        );
        assert_eq!(
            packet(0x50, 0xf4, 0x90),
            [0x50, 0x84, 0x03, 0xf4, 0x00, 0x90, 0xdd]
        );
        assert_eq!(
            packet(0x50, 0xf4, 0xd0),
            [0x50, 0x84, 0x03, 0xf4, 0x00, 0xd0, 0x9d]
        );
    }

    fn tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("cde-ddc-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn connector(root: &Path, dir: &str, status: &str, children: &[&str], ddc: Option<&str>) {
        let d = root.join(dir);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("status"), format!("{status}\n")).unwrap();
        for c in children {
            fs::create_dir_all(d.join(c)).unwrap();
        }
        if let Some(target) = ddc {
            std::os::unix::fs::symlink(format!("../../i2c/{target}"), d.join("ddc")).unwrap();
        }
    }

    #[test]
    fn bus_prefers_the_i2c_child_then_the_ddc_link() {
        let root = tree("bus");
        connector(
            &root,
            "card1-DP-5",
            "connected",
            &["i2c-16"],
            Some("i2c-13"),
        );
        connector(&root, "card1-HDMI-A-2", "connected", &[], Some("i2c-11"));
        connector(&root, "card1-DP-6", "connected", &[], None);
        assert_eq!(
            resolve_bus(&root, "DP-5").unwrap(),
            Path::new("/dev/i2c-16")
        );
        assert_eq!(
            resolve_bus(&root, "HDMI-A-2").unwrap(),
            Path::new("/dev/i2c-11")
        );
        assert!(matches!(
            resolve_bus(&root, "DP-6"),
            Err(DdcError::NoBus(_))
        ));
        assert!(matches!(
            resolve_bus(&root, "DP-9"),
            Err(DdcError::NoConnector(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bus_picks_the_connected_duplicate_and_refuses_ambiguity() {
        let root = tree("amb");
        connector(&root, "card0-DP-1", "disconnected", &["i2c-3"], None);
        connector(&root, "card1-DP-1", "connected", &["i2c-7"], None);
        assert_eq!(resolve_bus(&root, "DP-1").unwrap(), Path::new("/dev/i2c-7"));
        connector(&root, "card2-DP-1", "connected", &["i2c-9"], None);
        assert!(matches!(
            resolve_bus(&root, "DP-1"),
            Err(DdcError::Ambiguous(_))
        ));
        let _ = fs::remove_dir_all(&root);

        let root = tree("none");
        connector(&root, "card0-DP-2", "disconnected", &["i2c-4"], None);
        assert_eq!(resolve_bus(&root, "DP-2").unwrap(), Path::new("/dev/i2c-4"));
        connector(&root, "card1-DP-2", "disconnected", &["i2c-5"], None);
        assert!(matches!(
            resolve_bus(&root, "DP-2"),
            Err(DdcError::Ambiguous(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    fn inputs(method: InputMethod, codes: &[u8]) -> OutputInputs {
        OutputInputs {
            method,
            entries: codes
                .iter()
                .map(|&code| InputEntry {
                    name: code.to_string(),
                    code,
                })
                .collect(),
        }
    }

    #[test]
    fn press_advances_modulo_commits_on_success_only_and_allows_one_in_flight() {
        let cfg = inputs(InputMethod::Lg, &[0xD0, 0x90]);
        let mut cycles = InputCycles::default();
        assert_eq!(cycles.begin("DP-5", None), Err(PressRefused::NoInputs));
        let p = cycles.begin("DP-5", Some(&cfg)).unwrap();
        assert_eq!((p.target, p.packet), (1, packet(0x50, 0xf4, 0x90)));
        assert_eq!(
            cycles.begin("DP-5", Some(&cfg)),
            Err(PressRefused::InFlight)
        );
        assert!(
            cycles.begin("DP-6", Some(&cfg)).is_ok(),
            "other connectors are independent"
        );
        assert!(!cycles.finish("DP-5", p.epoch, p.target, false));
        assert_eq!(cycles.index("DP-5"), 0, "a failed write keeps the index");
        let p = cycles.begin("DP-5", Some(&cfg)).unwrap();
        assert_eq!(p.target, 1);
        assert!(cycles.finish("DP-5", p.epoch, p.target, true));
        let p = cycles.begin("DP-5", Some(&cfg)).unwrap();
        assert_eq!((p.target, p.packet), (0, packet(0x50, 0xf4, 0xd0)));
    }

    #[test]
    fn reload_resets_only_a_changed_cycle_and_voids_an_in_flight_commit() {
        let a = inputs(InputMethod::Lg, &[0xD0, 0x90]);
        let b = inputs(InputMethod::Mccs, &[0x0F, 0x11]);
        let outputs = |i: Option<&OutputInputs>| {
            let o = OutputConfig {
                inputs: i.cloned(),
                ..OutputConfig::default()
            };
            BTreeMap::from([("DP-5".to_string(), o)])
        };
        let mut cycles = InputCycles::default();
        let p = cycles.begin("DP-5", Some(&a)).unwrap();
        cycles.finish("DP-5", p.epoch, p.target, true);
        assert_eq!(cycles.index("DP-5"), 1);
        cycles.reset_changed(&outputs(Some(&a)), &outputs(Some(&a)));
        assert_eq!(cycles.index("DP-5"), 1, "unchanged cycle keeps its index");
        let p = cycles.begin("DP-5", Some(&a)).unwrap();
        cycles.reset_changed(&outputs(Some(&a)), &outputs(Some(&b)));
        assert_eq!(cycles.index("DP-5"), 0);
        assert!(
            !cycles.finish("DP-5", p.epoch, p.target, true),
            "stale write cannot commit"
        );
        assert_eq!(cycles.index("DP-5"), 0);
        cycles.reset_changed(&outputs(Some(&b)), &outputs(None));
        assert_eq!(cycles.begin("DP-5", None), Err(PressRefused::NoInputs));
    }

    #[test]
    fn permission_errors_name_the_udev_prerequisite() {
        let err = DdcError::Io {
            path: PathBuf::from("/dev/i2c-16"),
            source: io::Error::from(io::ErrorKind::PermissionDenied),
        };
        assert!(err.to_string().contains("60-ddcutil-i2c.rules"));
    }
}
