//! ChannelBadges (`src/equicordplugins/channelBadges`, GPL-3.0-or-later):
//! resolves channel type and flag badges shown next to sidebar channels.

/// Synthetic IDs matching upstream Equicord `ChannelBadges` condition badges.
pub(crate) const NSFW_BADGE_ID: u64 = 6100;
pub(crate) const LOCKED_BADGE_ID: u64 = 6101;
pub(crate) const RULES_BADGE_ID: u64 = 6102;
pub(crate) const UNKNOWN_BADGE_ID: u64 = u64::MAX;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BadgeSpec {
    pub type_id: u64,
    pub enabled: bool,
    pub label: String,
    pub color: String,
    /// The colour of the text; empty: white or dark, whichever reads better on the badge.
    pub text_color: String,
    pub default_label: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedBadge {
    pub id: u64,
    pub label: String,
    pub tooltip: String,
    pub rgb: Option<[u8; 3]>,
    pub text_rgb: Option<[u8; 3]>,
}

/// The dark text of a light badge.
const DARK_TEXT: [u8; 3] = [0x11, 0x12, 0x14];

impl ResolvedBadge {
    /// The text's colour: the one chosen for it, else dark on a light badge colour. `None`: the client's white.
    pub(crate) fn text_color(&self) -> Option<[u8; 3]> {
        self.text_rgb.or_else(|| {
            let [r, g, b] = self.rgb?;
            let lum = 0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b);
            (lum > 165.0).then_some(DARK_TEXT)
        })
    }
}

/// Parses `#RGB`, `#RRGGBB`, `RGB`, or `RRGGBB` hex colors.
pub(crate) fn parse_hex_color(raw: &str) -> Option<[u8; 3]> {
    let hex = raw.trim().strip_prefix('#').unwrap_or_else(|| raw.trim());
    let hex = hex
        .strip_prefix("0x")
        .or_else(|| hex.strip_prefix("0X"))
        .unwrap_or(hex);
    if !hex.is_ascii() {
        return None;
    }
    match hex.len() {
        3 => {
            let mut bytes = hex.bytes();
            let nibble = |b: u8| -> Option<u8> {
                let d = (b as char).to_digit(16)? as u8;
                Some(d * 17)
            };
            Some([
                nibble(bytes.next()?)?,
                nibble(bytes.next()?)?,
                nibble(bytes.next()?)?,
            ])
        }
        6 | 8 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some([r, g, b])
        }
        _ => None,
    }
}

impl BadgeSpec {
    /// The badge as the sidebar draws it; an empty label stands for the type's own name.
    pub(crate) fn resolve(&self, id: u64, tooltip: String) -> ResolvedBadge {
        let label = if self.label.trim().is_empty() {
            self.default_label.to_owned()
        } else {
            self.label.clone()
        };
        ResolvedBadge {
            id,
            label,
            tooltip,
            rgb: parse_hex_color(&self.color),
            text_rgb: parse_hex_color(&self.text_color),
        }
    }
}

/// Computes the channel badges to render according to `oneBadgePerChannel`, condition flags, and per-type specs.
/// Every badge follows its own switch: in the original, a type whose switch is off loses the other badges too.
pub(crate) fn resolve_badges(
    channel_type: u64,
    is_locked: bool,
    is_nsfw: bool,
    is_rules: bool,
    one_badge_per_channel: bool,
    specs: &[BadgeSpec],
) -> Vec<ResolvedBadge> {
    let find_spec = |type_id: u64| -> Option<&BadgeSpec> {
        specs
            .iter()
            .find(|spec| spec.type_id == type_id)
            .or_else(|| specs.iter().find(|spec| spec.type_id == UNKNOWN_BADGE_ID))
    };

    let Some(type_spec) = find_spec(channel_type) else {
        return Vec::new();
    };

    let conditions = [
        (LOCKED_BADGE_ID, is_locked, dc_intl::tr("This channel is locked.")),
        (NSFW_BADGE_ID, is_nsfw, dc_intl::tr("This channel is marked as NSFW.")),
        (
            RULES_BADGE_ID,
            is_rules,
            dc_intl::tr("This channel is the server rules channel."),
        ),
    ];

    let mut out: Vec<_> = conditions
        .into_iter()
        .filter(|(_, active, _)| *active)
        .filter_map(|(id, _, tooltip)| {
            let spec = find_spec(id).filter(|spec| spec.enabled)?;
            Some(spec.resolve(id, tooltip.to_owned()))
        })
        .collect();
    if type_spec.enabled {
        let mut badge = type_spec.resolve(channel_type, String::new());
        badge.tooltip.clone_from(&badge.label);
        out.push(badge);
    }
    if one_badge_per_channel {
        out.truncate(1);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_specs() -> Vec<BadgeSpec> {
        vec![
            BadgeSpec {
                type_id: 0,
                enabled: true,
                label: "Text".into(),
                color: String::new(),
                text_color: String::new(),
                default_label: "Text",
            },
            BadgeSpec {
                type_id: LOCKED_BADGE_ID,
                enabled: true,
                label: "Locked".into(),
                color: "#ed4245".into(),
                text_color: String::new(),
                default_label: "Locked",
            },
            BadgeSpec {
                type_id: NSFW_BADGE_ID,
                enabled: true,
                label: "NSFW".into(),
                color: "#f0b232".into(),
                text_color: String::new(),
                default_label: "NSFW",
            },
            BadgeSpec {
                type_id: RULES_BADGE_ID,
                enabled: true,
                label: "Rules".into(),
                color: String::new(),
                text_color: String::new(),
                default_label: "Rules",
            },
            BadgeSpec {
                type_id: UNKNOWN_BADGE_ID,
                enabled: true,
                label: "Unknown".into(),
                color: String::new(),
                text_color: String::new(),
                default_label: "Unknown",
            },
        ]
    }

    #[test]
    fn parses_short_and_long_hex_colors() {
        assert_eq!(parse_hex_color("#fff"), Some([255, 255, 255]));
        assert_eq!(parse_hex_color("#5865f2"), Some([88, 101, 242]));
        assert_eq!(parse_hex_color("invalid"), None);
        // Six and eight bytes long, but no characters to cut at the second byte.
        assert_eq!(parse_hex_color("€€"), None);
        assert_eq!(parse_hex_color("#aéé1"), None);
    }

    #[test]
    fn a_text_colour_replaces_the_white_or_dark_text() {
        let badge = |color: &str, text_color: &str| {
            let mut spec = sample_specs().remove(0);
            spec.color = color.into();
            spec.text_color = text_color.into();
            spec.resolve(0, String::new()).text_color()
        };
        // None chosen, or nothing that is a colour: white, and dark on a light badge.
        for none in ["", "  ", "red"] {
            assert_eq!(badge("", none), None);
            assert_eq!(badge("#5865f2", none), None);
            assert_eq!(badge("#f0b232", none), Some(DARK_TEXT));
            assert_eq!(badge("#ffffff", none), Some(DARK_TEXT));
        }
        for color in ["", "#5865f2", "#ffffff"] {
            assert_eq!(badge(color, "#ff8800"), Some([255, 136, 0]));
            assert_eq!(badge(color, "f80"), Some([255, 136, 0]));
        }
    }

    #[test]
    fn honors_one_badge_per_channel_and_conditions() {
        let specs = sample_specs();
        let multi = resolve_badges(0, true, true, false, false, &specs);
        assert_eq!(multi.len(), 3);
        assert_eq!(multi[0].label, "Locked");
        assert_eq!(multi[0].rgb, Some([237, 66, 69]));
        assert_eq!(multi[1].label, "NSFW");
        assert_eq!(multi[2].label, "Text");

        let single = resolve_badges(0, false, true, true, true, &specs);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].label, "NSFW");

        // Without the badge of text channels, the others stay.
        let mut others = specs.clone();
        others[0].enabled = false;
        for one in [false, true] {
            let shown = resolve_badges(0, false, true, false, one, &others);
            assert_eq!(shown.len(), 1);
            assert_eq!(shown[0].label, "NSFW");
            assert!(resolve_badges(0, false, false, false, one, &others).is_empty());
        }

        let plain_single = resolve_badges(0, false, false, false, true, &specs);
        assert_eq!(plain_single.len(), 1);
        assert_eq!(plain_single[0].label, "Text");
    }
}
