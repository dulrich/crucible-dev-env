//! `crucible check-runtime` — proves the runtime-loaded EGL/GBM path works on this host: prints
//! one verdict line per tier on stdout and exits 1 if any tier FAILs. Starts no compositor.

use crucible_compositor::selfcheck::{exit_code, render_line, run_checks};

use crate::cli::{Parsed, help_requested, parse_or_exit};

/// Usage text for `crucible check-runtime --help`.
pub const USAGE: &str = "usage: crucible check-runtime [--device <path>]\n\nChecks the libraries CDE loads at runtime, without starting a compositor:\n  libEGL          libEGL.so.1 loads (dlopen)\n  gbm-platform    the EGL client extensions carry EGL_KHR_platform_gbm or EGL_MESA_platform_gbm\n  render-device   a GBM device on a render node yields an EGL display and context; with no\n                  readable /dev/dri/renderD* node it is skipped and a software EGL device\n                  (software-device) is checked instead\n\n  --device <path>   probe this node (a failure to open it is a FAIL, never a fallback);\n                    else $CDE_DRM_DEVICE, else the first readable renderD*\n  -h, --help        print this usage and exit 0\n\nOne verdict line per tier goes to stdout, starting `ok `, `FAIL ` or `skip `; libEGL's own\nwarnings go to stderr. Exit 0 when no tier FAILs, 1 on any FAIL, 2 on a bad argument.\n";

/// Parses the arguments into the optional `--device` path.
///
/// # Errors
/// A message for a missing `--device` value or an unknown argument.
pub fn parse_args(args: &[String]) -> Result<Parsed<Option<String>>, String> {
    if help_requested(args, &["--device"], false) {
        return Ok(Parsed::Help);
    }
    let mut device = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--device" => match it.next() {
                Some(v) => device = Some(v.clone()),
                None => return Err("--device needs a path".to_string()),
            },
            other => return Err(format!("unexpected argument {other:?}")),
        }
    }
    Ok(Parsed::Run(device))
}

/// Entry point.
pub fn run(args: &[String]) -> i32 {
    let device = match parse_or_exit("check-runtime", USAGE, parse_args(args)) {
        Ok(d) => d,
        Err(code) => return code,
    };
    let verdicts = run_checks(device.as_deref());
    for (tier, outcome) in &verdicts {
        println!("{}", render_line(tier, outcome));
    }
    exit_code(&verdicts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(a: &[&str]) -> Vec<String> {
        a.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn parses_device_help_and_errors() {
        assert_eq!(parse_args(&[]), Ok(Parsed::Run(None)));
        assert_eq!(
            parse_args(&s(&["--device", "/d"])),
            Ok(Parsed::Run(Some("/d".into())))
        );
        assert_eq!(parse_args(&s(&["-h"])), Ok(Parsed::Help));
        assert!(parse_args(&s(&["--device"])).is_err());
        assert!(parse_args(&s(&["x"])).is_err());
    }
}
