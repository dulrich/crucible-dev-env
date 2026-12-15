//! The `output "<connector>" { position … ; scale … }` block.

use crate::error::ConfigError;
use crate::model::{
    InputEntry, InputMethod, OUTPUT_POSITION_MAX, OUTPUT_POSITION_MIN, OUTPUT_SCALE_MAX,
    OUTPUT_SCALE_MIN, OUTPUT_SCALE_STEPS, OutputConfig, OutputInputs,
};
use crate::reader::{ChildRules, NodeReader};

/// `scale` in 1/120 steps when it lies in `OUTPUT_SCALE_MIN..=OUTPUT_SCALE_MAX` (inclusive; NaN is
/// outside), else `None`: the one range check and quantisation shared by the `output` block's
/// `scale` and a live `zwlr_output_manager_v1` request.
#[must_use]
pub fn scale_120_from_f64(scale: f64) -> Option<u32> {
    if !(OUTPUT_SCALE_MIN..=OUTPUT_SCALE_MAX).contains(&scale) {
        return None;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some((scale * f64::from(OUTPUT_SCALE_STEPS)).round() as u32)
}

pub(super) fn parse_output(node: NodeReader<'_>) -> Result<(String, OutputConfig), ConfigError> {
    node.no_properties()?;
    let name = node.nonempty_string_arg("a connector name string", "connector name")?;
    let mut out = OutputConfig::default();
    for child in node.children(ChildRules::strict(&[], &["inputs"]).keeping_args())? {
        let child = child?;
        match child.name() {
            "scale" => {
                let n = child.float_arg()?;
                out.scale_120 = scale_120_from_f64(n).ok_or_else(|| {
                    child.invalid(
                        "argument",
                        format!("{n} is outside {OUTPUT_SCALE_MIN}..={OUTPUT_SCALE_MAX}"),
                    )
                })?;
            }
            "position" => {
                out.position = Some(child.int_pair_in(
                    OUTPUT_POSITION_MIN..=OUTPUT_POSITION_MAX,
                    ["an x coordinate", "a y coordinate"],
                )?);
            }
            "inputs" => out.inputs = Some(parse_inputs(&child)?),
            _ => return Err(child.unknown_node("output")),
        }
    }
    Ok((name, out))
}

/// `inputs <name|0-255>… [method="mccs"|"lg"]`: at least two entries; every entry is resolved
/// against the method's code table (never coerced).
fn parse_inputs(node: &NodeReader<'_>) -> Result<OutputInputs, ConfigError> {
    node.allow_properties(&["method"])?;
    let method = match node.string_prop("method", "a string")? {
        None => InputMethod::default(),
        Some(("mccs", _)) => InputMethod::Mccs,
        Some(("lg", _)) => InputMethod::Lg,
        Some((other, at)) => {
            return Err(node.invalid_at(
                at,
                "property `method`",
                format!("`{other}` is not one of mccs, lg"),
            ));
        }
    };
    let mut entries = Vec::new();
    for (value, at) in node.args() {
        let entry = if let Some(name) = value.as_string() {
            let code = method.named_code(name).ok_or_else(|| {
                let why = if name == "dp2" && method == InputMethod::Lg {
                    "has no `dp2` input (use a raw 0-255 value)".to_string()
                } else {
                    "is not one of dp, dp2, hdmi1, hdmi2, usbc or an integer 0-255".to_string()
                };
                node.invalid_at(at, "input", format!("`{name}` {why}"))
            })?;
            InputEntry {
                name: name.to_string(),
                code,
            }
        } else if let Some(n) = value.as_integer() {
            let code = u8::try_from(n)
                .map_err(|_| node.invalid_at(at, "input", format!("{n} is outside 0..=255")))?;
            InputEntry {
                name: n.to_string(),
                code,
            }
        } else {
            return Err(node.invalid_at(
                at,
                "input",
                "must be an input name or an integer 0-255".to_string(),
            ));
        };
        entries.push(entry);
    }
    if entries.len() < 2 {
        return Err(node.invalid(
            "inputs",
            format!("needs at least two entries to cycle, got {}", entries.len()),
        ));
    }
    Ok(OutputInputs { method, entries })
}

#[cfg(test)]
mod tests {
    use super::super::{err_at, parse};
    use crate::error::ConfigError;
    use crate::model::{Config, InputMethod};

    #[test]
    fn output_scale_parses_float_and_integer_and_quantizes() {
        let c =
            parse("output \"DP-1\" { scale 1.4167; }\noutput \"HDMI-A-1\" { scale 2; }\n").unwrap();
        assert_eq!(c.outputs["DP-1"].scale_120, 170);
        assert_eq!(c.outputs["HDMI-A-1"].scale_120, 240);
        assert!((c.output_scale("DP-1") - 170.0 / 120.0).abs() < 1e-12);
        assert!((c.output_scale("HDMI-A-1") - 2.0).abs() < 1e-12);
        assert!((c.max_output_scale() - 2.0).abs() < 1e-12);
    }

    #[test]
    fn output_scale_unlisted_or_unspecified_is_one() {
        let c = parse("output \"DP-1\" { }\n").unwrap();
        assert_eq!(c.outputs["DP-1"].scale_120, 120);
        assert!((c.output_scale("DP-2") - 1.0).abs() < 1e-12);
        assert!((Config::default().max_output_scale() - 1.0).abs() < 1e-12);
    }

    #[test]
    fn output_scale_range_is_inclusive_and_enforced() {
        assert_eq!(
            parse("output \"A\" { scale 0.5; }\n").unwrap().outputs["A"].scale_120,
            60
        );
        assert_eq!(
            parse("output \"A\" { scale 4; }\n").unwrap().outputs["A"].scale_120,
            480
        );
        for bad in ["0.49", "4.01", "0", "-1", "#nan"] {
            let (err, at) = err_at(&format!("output \"A\" {{ scale {bad}; }}\n"));
            assert!(matches!(err, ConfigError::InvalidValue { .. }), "{bad}");
            assert_eq!(at.line, 1);
        }
    }

    #[test]
    fn output_position_parses_and_is_looked_up_by_connector() {
        let c =
            parse("output \"DP-1\" { position -1920 0; scale 2; }\noutput \"B\" { }\n").unwrap();
        assert_eq!(c.outputs["DP-1"].position, Some((-1920, 0)));
        assert_eq!(c.output_position("DP-1"), Some((-1920, 0)));
        assert_eq!(c.output_position("B"), None);
        assert_eq!(c.output_position("missing"), None);
        assert_eq!(c.outputs["DP-1"].scale_120, 240);
    }

    #[test]
    fn output_position_range_is_inclusive_and_never_clamped() {
        let c = parse("output \"A\" { position -65536 65536; }\n").unwrap();
        assert_eq!(c.output_position("A"), Some((-65536, 65536)));
        for bad in [
            "65537 0",
            "0 -65537",
            "0",
            "1 2 3",
            "1.5 2",
            "\"a\" 2",
            "99999999999 0",
            "",
        ] {
            let (err, at) = err_at(&format!("output \"A\" {{ position {bad}; }}\n"));
            assert!(
                matches!(
                    err,
                    ConfigError::InvalidValue { .. }
                        | ConfigError::WrongType { .. }
                        | ConfigError::MissingArgument { .. }
                        | ConfigError::UnexpectedArgument { .. }
                ),
                "{bad}: {err:?}"
            );
            assert_eq!(at.line, 1, "{bad}");
        }
    }

    #[test]
    fn output_position_duplicate_is_an_error() {
        let (err, at) = err_at("output \"A\" {\n position 0 0\n position 1 1\n}\n");
        assert!(matches!(err, ConfigError::Duplicate { .. }), "{err:?}");
        assert_eq!(at.line, 3);
    }

    #[test]
    fn inputs_parse_names_raw_codes_and_methods() {
        let c = parse("output \"A\" { inputs \"dp\" \"hdmi1\" 27 \"usbc\"; }\n").unwrap();
        let i = c.outputs["A"].inputs.as_ref().unwrap();
        assert_eq!(i.method, InputMethod::Mccs);
        let got: Vec<_> = i
            .entries
            .iter()
            .map(|e| (e.name.as_str(), e.code))
            .collect();
        assert_eq!(
            got,
            [("dp", 0x0F), ("hdmi1", 0x11), ("27", 27), ("usbc", 0x1B)]
        );
        let c = parse("output \"A\" { inputs \"dp\" \"hdmi1\" 255 method=\"lg\"; }\n").unwrap();
        let i = c.outputs["A"].inputs.as_ref().unwrap();
        assert_eq!(i.method, InputMethod::Lg);
        let codes: Vec<_> = i.entries.iter().map(|e| e.code).collect();
        assert_eq!(codes, [0xD0, 0x90, 255]);
        assert_eq!((i.method.vcp(), i.method.source_address()), (0xF4, 0x50));
        assert!(
            parse("output \"A\" { }\n").unwrap().outputs["A"]
                .inputs
                .is_none()
        );
    }

    #[test]
    fn inputs_bad_entries_are_errors_naming_the_entry_never_coerced() {
        let cases = [
            ("inputs \"dp\" \"vga\"", "vga"),
            ("inputs \"dp\" \"dp2\" method=\"lg\"", "dp2"),
            ("inputs \"dp\" 256", "256"),
            ("inputs \"dp\" -1", "-1"),
            ("inputs \"dp\" 1.5", "input"),
            ("inputs \"dp\" \"hdmi1\" method=\"ddc\"", "ddc"),
            ("inputs \"dp\"", "at least two"),
            ("inputs", "at least two"),
            ("inputs \"dp\" \"hdmi1\" mode=\"lg\"", "mode"),
        ];
        for (body, needle) in cases {
            let (err, at) = err_at(&format!("output \"A\" {{ {body}; }}\n"));
            assert!(err.to_string().contains(needle), "{body}: {err}");
            assert_eq!(at.line, 1, "{body}");
        }
    }

    #[test]
    fn inputs_may_appear_once_per_output_block() {
        let (err, at) =
            err_at("output \"A\" {\n inputs \"dp\" \"hdmi1\"\n inputs \"dp\" \"hdmi2\"\n}\n");
        assert!(matches!(err, ConfigError::Duplicate { .. }), "{err:?}");
        assert_eq!(at.line, 3);
    }

    #[test]
    fn output_errors_duplicate_unknown_child_missing_name_wrong_type() {
        let (err, at) = err_at("output \"A\" { scale 1; }\noutput \"A\" { scale 2; }\n");
        assert!(matches!(err, ConfigError::Duplicate { .. }));
        assert_eq!(at.line, 2);
        let (err, _) = err_at("output \"A\" { mode 1; }\n");
        assert!(matches!(
            err,
            ConfigError::UnknownNode {
                context: "output",
                ..
            }
        ));
        let (err, _) = err_at("output { scale 1; }\n");
        assert!(matches!(err, ConfigError::MissingArgument { .. }));
        let (err, _) = err_at("output \"A\" { scale \"big\"; }\n");
        assert!(matches!(err, ConfigError::WrongType { .. }));
    }
}
