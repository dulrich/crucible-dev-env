//! `crucible check-runtime`: proves the runtime-loaded EGL/GBM path works on this host without
//! starting a compositor. Pure verdict/selection logic on top, the probing I/O edge below.
//!
//! Tiers: (1) `libEGL.so.1` loads; (2) the EGL client extensions carry a GBM platform; (3) a GBM
//! device on a render node yields an EGL display and a context, or, with no readable auto-chosen
//! node (an ssh user outside the `render` group), a software EGL device does. Measured behaviour:
//! `docs/spikes/egl-probe/`.

use std::ffi::{CStr, CString};
use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};

use smithay::backend::allocator::gbm::GbmDevice;
use smithay::backend::egl::{EGLContext, EGLDevice, EGLDisplay, ffi};

/// The verdict of one tier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The tier passed.
    Ok(String),
    /// The tier failed: the runtime cannot render.
    Fail(String),
    /// The tier does not apply or could not run, without being a failure.
    Skip(String),
}

/// One tier's name and verdict.
pub type Verdict = (&'static str, Outcome);

/// Renders one verdict as its stdout line: `ok `, `FAIL ` or `skip ` then the tier and detail.
pub fn render_line(tier: &str, outcome: &Outcome) -> String {
    match outcome {
        Outcome::Ok(d) => format!("ok {tier}: {d}"),
        Outcome::Fail(d) => format!("FAIL {tier}: {d}"),
        Outcome::Skip(d) => format!("skip {tier}: {d}"),
    }
}

/// The process exit code for a set of verdicts: 1 if any tier failed, else 0.
pub fn exit_code(verdicts: &[Verdict]) -> i32 {
    i32::from(verdicts.iter().any(|(_, o)| matches!(o, Outcome::Fail(_))))
}

/// True when the space-separated EGL client extension string carries a GBM platform extension
/// (exact tokens; look-alikes such as `EGL_KHR_platform_gbm_foo` do not count).
pub fn has_gbm_platform(extensions: &str) -> bool {
    extensions
        .split_whitespace()
        .any(|e| e == "EGL_KHR_platform_gbm" || e == "EGL_MESA_platform_gbm")
}

/// Which node tier 3 probes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeChoice {
    /// Named by `--device` or `CDE_DRM_DEVICE`: failing to open it is a FAIL, never a fallback.
    Explicit(PathBuf),
    /// The first readable `renderD*` candidate.
    Auto(PathBuf),
    /// No readable candidate: the hardware device is skipped and the software path runs.
    None,
}

/// Chooses the node: `--device` wins, then a non-empty `CDE_DRM_DEVICE`, else the first readable
/// entry of the (sorted) candidate list.
pub fn choose_node(
    device_arg: Option<&str>,
    env_device: Option<&str>,
    candidates: &[(PathBuf, bool)],
) -> NodeChoice {
    if let Some(p) = device_arg {
        return NodeChoice::Explicit(PathBuf::from(p));
    }
    if let Some(p) = env_device.filter(|s| !s.is_empty()) {
        return NodeChoice::Explicit(PathBuf::from(p));
    }
    candidates
        .iter()
        .find(|(_, readable)| *readable)
        .map_or(NodeChoice::None, |(p, _)| NodeChoice::Auto(p.clone()))
}

/// The sorted `/dev/dri/renderD*` candidates with their readability (read+write open check).
fn render_candidates() -> Vec<(PathBuf, bool)> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("renderD"))
        })
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|p| {
            let ok = OpenOptions::new().read(true).write(true).open(&p).is_ok();
            (p, ok)
        })
        .collect()
}

/// Runs a tier, turning a panic (Smithay `expect`s libEGL) into a FAIL naming the message.
fn guarded(f: impl FnOnce() -> Outcome) -> Outcome {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(o) => o,
        Err(p) => {
            let msg = p
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            Outcome::Fail(format!("panicked: {msg}"))
        }
    }
}

/// Tier 1: `dlopen("libEGL.so.1")`.
#[allow(unsafe_code)] // SAFETY comments at each block
fn tier_dlopen() -> Outcome {
    let name = CString::new("libEGL.so.1").expect("no NUL");
    // SAFETY: dlopen with a valid NUL-terminated name; the handle is only closed below.
    let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if handle.is_null() {
        // SAFETY: dlerror returns null or a valid C string owned by libc, read immediately.
        let err = unsafe {
            let e = libc::dlerror();
            if e.is_null() {
                "unknown dlopen error".to_string()
            } else {
                CStr::from_ptr(e).to_string_lossy().into_owned()
            }
        };
        return Outcome::Fail(format!("dlopen libEGL.so.1: {err}"));
    }
    // SAFETY: handle came from a successful dlopen above. Smithay loads its own handle.
    unsafe { libc::dlclose(handle) };
    Outcome::Ok("libEGL.so.1 loads".to_string())
}

/// Tier 2: the client extension list carries a GBM platform extension.
fn tier_gbm_platform() -> Outcome {
    match ffi::make_sure_egl_is_loaded() {
        Ok(exts) if has_gbm_platform(&exts.join(" ")) => {
            Outcome::Ok("EGL_KHR_platform_gbm / EGL_MESA_platform_gbm present".to_string())
        }
        Ok(_) => Outcome::Fail(
            "no EGL_KHR_platform_gbm or EGL_MESA_platform_gbm client extension".to_string(),
        ),
        Err(e) => Outcome::Fail(format!("EGL client extensions unavailable: {e}")),
    }
}

/// Tier 3 on a node: open rw, GBM device, EGL display, context.
#[allow(unsafe_code)] // SAFETY comments at each block
fn tier_hardware(node: &Path) -> Outcome {
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(node)
    {
        Ok(f) => f,
        Err(e) => return Outcome::Fail(format!("cannot open {}: {e}", node.display())),
    };
    let gbm = match GbmDevice::new(file) {
        Ok(g) => g,
        Err(e) => return Outcome::Fail(format!("GBM device on {}: {e}", node.display())),
    };
    // SAFETY: the display is created from a live GbmDevice that EGLDisplay keeps alive.
    let display = match unsafe { EGLDisplay::new(gbm) } {
        Ok(d) => d,
        Err(e) => return Outcome::Fail(format!("EGL display on {}: {e}", node.display())),
    };
    let (maj, min) = display.get_egl_version();
    match EGLContext::new(&display) {
        Ok(_) => Outcome::Ok(format!("{}: GBM + EGL {maj}.{min} context", node.display())),
        Err(e) => Outcome::Fail(format!("EGL context on {}: {e}", node.display())),
    }
}

/// Tier 3 fallback: the first software EGL device gets a display and a context.
#[allow(unsafe_code)] // SAFETY comments at each block
fn tier_software() -> Outcome {
    let mut devices = match EGLDevice::enumerate() {
        Ok(d) => d,
        Err(e) => return Outcome::Fail(format!("EGL device enumeration: {e}")),
    };
    let Some(device) = devices.find(EGLDevice::is_software) else {
        return Outcome::Fail("no software EGL device".to_string());
    };
    // SAFETY: the display is created from a live EGLDevice handle owned by libEGL.
    let display = match unsafe { EGLDisplay::new(device) } {
        Ok(d) => d,
        Err(e) => return Outcome::Fail(format!("software EGL display: {e}")),
    };
    let (maj, min) = display.get_egl_version();
    match EGLContext::new(&display) {
        Ok(_) => Outcome::Ok(format!("software device: EGL {maj}.{min} context")),
        Err(e) => Outcome::Fail(format!("software EGL context: {e}")),
    }
}

/// Runs every tier and returns the verdicts in order. `device_arg` is `--device`.
pub fn run_checks(device_arg: Option<&str>) -> Vec<Verdict> {
    let mut out: Vec<Verdict> = Vec::new();
    let t1 = guarded(tier_dlopen);
    let t1_failed = matches!(t1, Outcome::Fail(_));
    out.push(("libEGL", t1));
    if t1_failed {
        let why = "libEGL.so.1 did not load".to_string();
        out.push(("gbm-platform", Outcome::Skip(why.clone())));
        out.push(("render-device", Outcome::Skip(why)));
        return out;
    }
    out.push(("gbm-platform", guarded(tier_gbm_platform)));
    let env = std::env::var("CDE_DRM_DEVICE").ok();
    match choose_node(device_arg, env.as_deref(), &render_candidates()) {
        NodeChoice::Explicit(p) | NodeChoice::Auto(p) => {
            out.push(("render-device", guarded(|| tier_hardware(&p))));
        }
        NodeChoice::None => {
            out.push((
                "render-device",
                Outcome::Skip(
                    "no readable /dev/dri/renderD* node (not in the render group?)".to_string(),
                ),
            ));
            out.push(("software-device", guarded(tier_software)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(p: &str, r: bool) -> (PathBuf, bool) {
        (PathBuf::from(p), r)
    }

    #[test]
    fn lines_carry_their_prefix() {
        assert_eq!(render_line("t", &Outcome::Ok("d".into())), "ok t: d");
        assert_eq!(render_line("t", &Outcome::Fail("d".into())), "FAIL t: d");
        assert_eq!(render_line("t", &Outcome::Skip("d".into())), "skip t: d");
    }

    #[test]
    fn exit_is_one_only_on_fail() {
        let ok: Vec<Verdict> = vec![
            ("a", Outcome::Ok("x".into())),
            ("b", Outcome::Skip("y".into())),
        ];
        assert_eq!(exit_code(&ok), 0);
        let bad: Vec<Verdict> = vec![
            ("a", Outcome::Ok("x".into())),
            ("b", Outcome::Fail("y".into())),
        ];
        assert_eq!(exit_code(&bad), 1);
        assert_eq!(exit_code(&[]), 0);
    }

    #[test]
    fn gbm_extension_match_is_exact() {
        assert!(has_gbm_platform("EGL_EXT_foo EGL_KHR_platform_gbm EGL_bar"));
        assert!(has_gbm_platform("EGL_MESA_platform_gbm"));
        assert!(!has_gbm_platform("EGL_KHR_platform_gbm_foo"));
        assert!(!has_gbm_platform("XEGL_MESA_platform_gbm"));
        assert!(!has_gbm_platform("EGL_KHR_platform_wayland"));
        assert!(!has_gbm_platform(""));
    }

    #[test]
    fn device_arg_wins_over_env_and_candidates() {
        let cands = [c("/dev/dri/renderD128", true)];
        assert_eq!(
            choose_node(Some("/x"), Some("/y"), &cands),
            NodeChoice::Explicit("/x".into())
        );
    }

    #[test]
    fn non_empty_env_wins_over_candidates() {
        let cands = [c("/dev/dri/renderD128", true)];
        assert_eq!(
            choose_node(None, Some("/y"), &cands),
            NodeChoice::Explicit("/y".into())
        );
        assert_eq!(
            choose_node(None, Some(""), &cands),
            NodeChoice::Auto("/dev/dri/renderD128".into())
        );
    }

    #[test]
    fn auto_takes_first_readable_candidate() {
        let cands = [
            c("/dev/dri/renderD128", false),
            c("/dev/dri/renderD129", true),
        ];
        assert_eq!(
            choose_node(None, None, &cands),
            NodeChoice::Auto("/dev/dri/renderD129".into())
        );
        assert_eq!(choose_node(None, None, &[c("/d", false)]), NodeChoice::None);
        assert_eq!(choose_node(None, None, &[]), NodeChoice::None);
    }

    #[test]
    fn a_panic_is_a_fail_naming_the_message() {
        let o = guarded(|| panic!("boom"));
        assert_eq!(o, Outcome::Fail("panicked: boom".into()));
    }
}
