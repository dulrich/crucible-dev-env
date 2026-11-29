//! The `header { mode; start; active; font; size; divider …; slots }` block.

use crate::error::ConfigError;
use crate::model::{
    HEADER_DIVIDER_INSET_MAX, HEADER_DIVIDER_MAX, HEADER_SIZE_MAX, HEADER_SIZE_MIN, HeaderConfig,
};
use crate::reader::{ChildRules, NodeReader};

pub(super) fn parse_header(node: NodeReader<'_>) -> Result<HeaderConfig, ConfigError> {
    let mut out = HeaderConfig::default();
    for child in node.children(ChildRules::strict(&[], &["divider"]))? {
        let child = child?;
        match child.name() {
            "mode" => out.mode = child.enum_arg("a mode string")?,
            "start" => out.start = child.enum_arg("a start string")?,
            "active" => out.active = child.enum_arg("an active string")?,
            "font" => {
                out.font = child.nonempty_string_arg("a font path or family string", "font")?;
            }
            "size" => out.size = child.font_size_arg_in(HEADER_SIZE_MIN..=HEADER_SIZE_MAX)?,
            "divider" => {
                child.allow_properties(&["inset", "color"])?;
                out.divider = child.px_arg_in(0..=HEADER_DIVIDER_MAX)?;
                if let Some(inset) = child.px_prop_in("inset", 0..=HEADER_DIVIDER_INSET_MAX)? {
                    out.divider_inset = inset;
                }
                if let Some(c) = child.hex_prop("color")? {
                    out.divider_color = Some(c);
                }
            }
            "slots" => out.slots = child.bool_arg()?,
            "style" => out.style = Some(super::surface::parse_style(&child)?),
            "accent" => out.accent = super::surface::parse_accent(&child)?,
            _ => return Err(child.unknown_node("header")),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::super::parse;
    use crate::error::ConfigError;
    use crate::model::{Config, HeaderMode, Named, Rgb};

    #[test]
    fn header_defaults_and_modes() {
        let d = Config::default().header;
        assert_eq!(
            (d.mode, d.size, d.font.as_str()),
            (HeaderMode::Toggle, 14, "DejaVu Sans")
        );
        for (name, mode) in [
            ("off", HeaderMode::Off),
            ("always", HeaderMode::Always),
            ("toggle", HeaderMode::Toggle),
        ] {
            let c = parse(&format!("header {{\n mode \"{name}\"\n}}\n")).unwrap();
            assert_eq!(c.header.mode, mode);
        }
        let c = parse("header {\n font \"Noto Sans\"\n}\n").unwrap();
        assert_eq!(
            (c.header.font.as_str(), c.header.font_path()),
            ("Noto Sans", None)
        );
        // The old `alt` spelling is not an alias.
        for bad in ["sometimes", "alt"] {
            let err = parse(&format!("header {{\n mode \"{bad}\"\n}}\n")).unwrap_err();
            assert!(err.to_string().contains("off, always, toggle"), "{err}");
        }
    }

    #[test]
    fn header_active_default_parse_and_error() {
        use crate::model::HeaderActive;
        assert_eq!(Config::default().header.active, HeaderActive::Fill);
        assert_eq!(
            parse("header {\n}\n").unwrap().header.active,
            HeaderActive::Fill
        );
        for (name, active) in [
            ("fill", HeaderActive::Fill),
            ("text", HeaderActive::Text),
            ("text-bold", HeaderActive::TextBold),
        ] {
            let c = parse(&format!("header {{\n active \"{name}\"\n}}\n")).unwrap();
            assert_eq!(c.header.active, active);
        }
        let err = parse("header {\n active \"bold\"\n}\n").unwrap_err();
        assert!(err.to_string().contains("fill, text, text-bold"), "{err}");
    }

    #[test]
    fn header_start_default_and_parse() {
        use crate::model::{HeaderStart, Named};
        assert_eq!(Config::default().header.start, HeaderStart::Hidden);
        for (name, start) in [
            ("shown", HeaderStart::Shown),
            ("hidden", HeaderStart::Hidden),
        ] {
            let c = parse(&format!("header {{\n start \"{name}\"\n}}\n")).unwrap();
            assert_eq!(c.header.start, start);
            assert_eq!(start.as_str(), name);
        }
        assert!(HeaderStart::Shown.is_shown() && !HeaderStart::Hidden.is_shown());
    }

    #[test]
    fn header_start_rejects_other_values() {
        for bad in ["\"sometimes\"", "\"Shown\"", "#true", "1"] {
            assert!(
                parse(&format!("header {{\n start {bad}\n}}\n")).is_err(),
                "{bad}"
            );
        }
        let err = parse("header {\n start \"x\"\n}\n").unwrap_err();
        assert_eq!(
            err.to_string(),
            "2:2: `start` argument: `x` is not one of shown, hidden"
        );
    }

    #[test]
    fn header_slots_setting() {
        assert!(!Config::default().header.slots);
        assert!(parse("header {\n slots #true\n}\n").unwrap().header.slots);
        assert!(!parse("header {\n slots #false\n}\n").unwrap().header.slots);
        let err = parse("header {\n slots \"yes\"\n}\n").unwrap_err();
        assert!(matches!(err, ConfigError::WrongType { .. }), "{err:?}");
    }

    #[test]
    fn header_size_bounds() {
        assert_eq!(parse("header {\n size (px)6\n}\n").unwrap().header.size, 6);
        assert_eq!(
            parse("header {\n size (px)96\n}\n").unwrap().header.size,
            96
        );
        for bad in ["(px)5", "(px)97", "(px)0", "(px)-3"] {
            let err = parse(&format!("header {{\n size {bad}\n}}\n")).unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidValue { .. }),
                "{bad}: {err:?}"
            );
        }
        let err = parse("header {\n size (px)1.5\n}\n").unwrap_err();
        assert!(matches!(err, ConfigError::WrongType { .. }), "{err:?}");
    }

    #[test]
    fn header_divider_inset_color_defaults_and_parse() {
        let h = parse("").unwrap().header;
        assert_eq!(h.divider_inset, 0);
        assert_eq!(h.divider_color, None);
        let h = parse("header {\n divider (px)1 inset=(px)6 color=\"#5c6370\"\n}\n")
            .unwrap()
            .header;
        assert_eq!((h.divider, h.divider_inset), (1, 6));
        assert_eq!(h.divider_color, Some(Rgb(0x5c, 0x63, 0x70)));
        // Properties are accepted (and inert) with a zero width.
        assert_eq!(
            parse("header {\n divider (px)0 inset=(px)32\n}\n")
                .unwrap()
                .header
                .divider_inset,
            32
        );
    }

    #[test]
    fn header_divider_rejects_bad_properties() {
        for bad in [
            "divider (px)1 inset=(px)33",
            "divider (px)1 inset=(px)-1",
            "divider (px)1 color=\"red\"",
            "divider (px)1 color=\"#12345\"",
        ] {
            let err = parse(&format!("header {{\n {bad}\n}}\n")).unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidValue { .. }),
                "{bad}: {err:?}"
            );
        }
        for bad in [
            "divider (px)1 inset=(px)1.5",
            "divider (px)1 inset=(px)\"2\"",
            "divider (px)1 color=3",
        ] {
            let err = parse(&format!("header {{\n {bad}\n}}\n")).unwrap_err();
            assert!(
                matches!(err, ConfigError::WrongType { .. }),
                "{bad}: {err:?}"
            );
        }
        for bad in ["divider (px)1 foo=1", "size (px)14 x=1"] {
            assert!(parse(&format!("header {{\n {bad}\n}}\n")).is_err(), "{bad}");
        }
    }

    #[test]
    fn header_divider_default_and_bounds() {
        assert_eq!(parse("").unwrap().header.divider, 0);
        assert_eq!(
            parse("header {\n divider (px)2\n}\n")
                .unwrap()
                .header
                .divider,
            2
        );
        assert_eq!(
            parse("header {\n divider (px)0\n}\n")
                .unwrap()
                .header
                .divider,
            0
        );
        assert_eq!(
            parse("header {\n divider (px)16\n}\n")
                .unwrap()
                .header
                .divider,
            16
        );
        for bad in ["(px)-1", "(px)17"] {
            let err = parse(&format!("header {{\n divider {bad}\n}}\n")).unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidValue { .. }),
                "{bad}: {err:?}"
            );
        }
        for bad in ["(px)1.5", "(px)\"2\""] {
            let err = parse(&format!("header {{\n divider {bad}\n}}\n")).unwrap_err();
            assert!(
                matches!(err, ConfigError::WrongType { .. }),
                "{bad}: {err:?}"
            );
        }
    }

    /// Characterization: the exact message and location of each checked value.
    #[test]
    fn checked_value_errors_pin_message_and_location() {
        let msg = |text: &str| parse(text).unwrap_err().to_string();
        assert_eq!(
            msg("header {\n mode \"x\"\n}\n"),
            "2:2: `mode` argument: `x` is not one of off, always, toggle"
        );
        assert_eq!(
            msg("header {\n size (px)-1\n}\n"),
            "2:2: `size` argument: (px)-1 is outside 6..=96"
        );
        assert_eq!(
            msg("header {\n size (px)97\n}\n"),
            "2:2: `size` argument: (px)97 is outside 6..=96"
        );
        assert_eq!(
            msg("header {\n divider (px)17\n}\n"),
            "2:2: `divider` argument: (px)17 is outside 0..=16"
        );
        assert_eq!(
            msg("header {\n divider (px)1 inset=(px)33\n}\n"),
            "2:2: `divider` property `inset`: (px)33 is outside 0..=32"
        );
        assert_eq!(
            msg("header {\n divider (px)1 inset=(px)-1\n}\n"),
            "2:16: `divider` property `inset`: (px)-1 is outside 0..=4294967295"
        );
        assert_eq!(
            msg("header {\n divider (px)1 color=\"red\"\n}\n"),
            "2:16: `divider` property `color`: `red` is not a #rrggbb colour"
        );
    }

    #[test]
    fn mode_names_roundtrip_in_table_order() {
        let names: Vec<&str> = HeaderMode::NAMES.iter().map(|(_, n)| *n).collect();
        assert_eq!(names, ["off", "always", "toggle"]);
        for &(mode, name) in HeaderMode::NAMES {
            assert_eq!(mode.as_str(), name);
            assert_eq!(HeaderMode::from_name(name), Some(mode));
        }
    }

    #[test]
    fn size_units_convert_and_reject() {
        let size = |v: &str| parse(&format!("header {{\n size {v}\n}}\n")).map(|c| c.header.size);
        assert_eq!(size("(pt)14").unwrap(), 19);
        assert_eq!(size("(pt)10.5").unwrap(), 14);
        assert_eq!(size("(pt)12").unwrap(), 16);
        assert_eq!(size("(px)19").unwrap(), 19);
        let msg = |text: &str| parse(text).unwrap_err().to_string();
        assert_eq!(
            msg("header {\n size 14\n}\n"),
            "2:7: `size` argument: `size` needs a unit: (px)14 or (pt)14"
        );
        assert_eq!(
            msg("header {\n size (em)14\n}\n"),
            "2:7: `size` argument: `size` has unknown unit (em); use (px)14 or (pt)14"
        );
        assert_eq!(
            msg("header {\n size (PX)14\n}\n"),
            "2:7: `size` argument: `size` has unknown unit (PX); use (px)14 or (pt)14"
        );
        assert!(matches!(
            parse("header {\n size (px)1.5\n}\n").unwrap_err(),
            ConfigError::WrongType { .. }
        ));
        assert_eq!(
            msg("header {\n size (pt)80\n}\n"),
            "2:2: `size` argument: (pt)80 = 107px is outside 6..=96"
        );
        assert_eq!(
            msg("header {\n size (pt)-1\n}\n"),
            "2:7: `size` argument: (pt)-1 must not be negative"
        );
        assert_eq!(
            msg("header {\n divider (pt)1\n}\n"),
            "2:10: `divider` argument: `divider` accepts only (px), e.g. (px)1"
        );
        assert_eq!(
            msg("header {\n divider 1\n}\n"),
            "2:10: `divider` argument: `divider` needs a unit: (px)1"
        );
        assert_eq!(
            msg("header {\n divider (px)1 inset=6\n}\n"),
            "2:16: `divider` property `inset`: `inset` needs a unit: (px)6"
        );
    }

    #[test]
    fn header_style_is_optional_and_validated() {
        use crate::surface::SurfaceStyle;
        assert_eq!(Config::default().header.style, None);
        assert_eq!(
            parse("header {\n mode \"always\"\n}\n")
                .unwrap()
                .header
                .style,
            None
        );
        let c = parse("header {\n style \"n1-light\"\n}\n").unwrap();
        assert_eq!(c.header.style, Some(SurfaceStyle::N1Light));
        for bad in [
            "style \"bogus\"",
            "style 1",
            "style \"n1-med\"\n style \"n1-dark\"",
        ] {
            let err = parse(&format!("header {{\n {bad}\n}}\n")).unwrap_err();
            assert!(
                matches!(
                    err,
                    ConfigError::InvalidValue { .. }
                        | ConfigError::WrongType { .. }
                        | ConfigError::Duplicate { .. }
                ),
                "{bad}: {err:?}"
            );
        }
    }
}
