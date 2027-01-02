//! The settings that hold a colour: what colour a stored value is to the plugin that reads it, and how a picked one is
//! stored so that the same plugin reads it. Everything else a setting takes ("Role-25", nothing at all) stays text.

use super::{Kind, Setting};
use serde_json::Value;

/// Whether the settings page puts the colour picker beside this setting. FileUpload's colour is edited in the
/// plugin's own panel.
pub(crate) fn is_colour(id: &str, setting: &Setting) -> bool {
    matches!(setting.kind, Kind::Text { .. } | Kind::Number { .. })
        && (setting.key.ends_with("Color") || (id == "ClientTheme" && setting.key == "color"))
        && id != "FileUpload"
}

/// The colour `value` is to the plugin, `None` when it reads none in it.
pub(crate) fn read(id: &str, value: &Value) -> Option<u32> {
    let Some(text) = value.as_str() else {
        return value
            .as_u64()
            .and_then(|number| u32::try_from(number).ok())
            .filter(|number| *number <= 0xff_ffff);
    };
    let packed = |[r, g, b]: [u8; 3]| u32::from_be_bytes([0, r, g, b]);
    match id {
        "BetterAudioPlayer" => super::better_audio_player::read_color(text).map(packed),
        "ChannelBadges" => super::channel_badges::parse_hex_color(text).map(packed),
        "ClientTheme" => super::client_theme::hex_to_u32(text),
        "Questify" => super::questify::Rgb::parse_setting(text).map(|color| packed([color.r, color.g, color.b])),
        "ShowMeYourName" => super::show_me_your_name::fixed_color(text),
        "Streaks" => super::streaks::parse_color(text),
        "MessageFetchTimer" | "UrlHighlighter" => super::url_highlighter::read_hex_color(text),
        // CursorBuddy and XSOverlay.
        _ => six_digits(text.trim().trim_start_matches('#')),
    }
}

/// `rgb` as the setting keeps it, which its default shows: a number, `"R, G, B"`, or a hex code with or without its
/// "#", in capitals or not.
pub(crate) fn written(default: &Value, rgb: u32) -> Value {
    let Some(default) = default.as_str() else {
        return Value::from(rgb);
    };
    if default.contains(',') {
        let [_, r, g, b] = rgb.to_be_bytes();
        return Value::from(format!("{r}, {g}, {b}"));
    }
    if six_digits(default).is_some() {
        return Value::from(format!("{rgb:06X}"));
    }
    if default.starts_with('#') && default.contains(|ch: char| ch.is_ascii_uppercase()) {
        return Value::from(format!("#{rgb:06X}"));
    }
    Value::from(format!("#{rgb:06x}"))
}

fn six_digits(hex: &str) -> Option<u32> {
    (hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| u32::from_str_radix(hex, 16).ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::{DEFS, State, def};
    use serde_json::json;

    fn colours() -> impl Iterator<Item = (&'static str, &'static Setting)> {
        DEFS.iter()
            .flat_map(|def| def.settings.iter().map(move |setting| (def.id, setting)))
            .filter(|(id, setting)| is_colour(id, setting))
    }

    #[test]
    fn every_colour_setting_reads_what_the_picker_writes() {
        let mut plugins = std::collections::BTreeMap::new();
        for (id, setting) in colours() {
            *plugins.entry(id).or_insert(0) += 1;
            let default = setting.default_value();
            for rgb in [0x00_0000, 0xff_ffff, 0x12_3456, 0x0a_bcde, 0x00_000f, 0xf0_0000] {
                let stored = written(&default, rgb);
                // It goes through the settings as it is, and is the same colour to the plugin.
                assert_eq!(setting.normalize(&stored), Some(stored.clone()), "{id}.{}", setting.key);
                assert_eq!(read(id, &stored), Some(rgb), "{id}.{} = {stored}", setting.key);
            }
            // A setting starts as a colour, as nothing, or as a word of its own.
            let plain = default.as_str().is_some_and(|text| text.is_empty() || text == "Role-25");
            assert_eq!(read(id, &default).is_none(), plain, "{id}.{} = {default}", setting.key);
        }
        let expected = [
            ("BetterAudioPlayer", 2),
            ("ChannelBadges", 30),
            ("ClientTheme", 1),
            ("CursorBuddy", 2),
            ("MessageFetchTimer", 1),
            ("Questify", 5),
            ("ShowMeYourName", 5),
            ("Streaks", 7),
            ("XSOverlay", 2),
        ];
        assert_eq!(plugins.into_iter().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn a_picked_colour_keeps_the_format_of_its_setting() {
        let stored = |id: &str, key: &str, rgb| {
            written(&def(id).unwrap().setting(key).unwrap().default_value(), rgb)
        };
        assert_eq!(stored("BetterAudioPlayer", "oscilloscopeColor", 0x21_96f3), json!("33, 150, 243"));
        assert_eq!(stored("ClientTheme", "color", 0x58_65f2), json!("5865F2"));
        assert_eq!(stored("CursorBuddy", "furColor", 0xf5_a623), json!("#F5A623"));
        assert_eq!(stored("Questify", "questTileClaimedColor", 0x12_3456), json!("#123456"));
        assert_eq!(stored("Questify", "questButtonBadgeColor", 0x2b_5e7f), json!(0x2b_5e7f));
        assert_eq!(stored("ChannelBadges", "textBadgeColor", 0xed_4245), json!("#ed4245"));
        assert_eq!(stored("ShowMeYourName", "usernameColor", 0xed_4245), json!("#ed4245"));
    }

    #[test]
    fn what_a_plugin_does_not_read_as_a_colour_has_none() {
        let at = |id: &str, text: &str| read(id, &json!(text));
        assert_eq!(at("BetterAudioPlayer", "33, 150, 243"), Some(0x21_96f3));
        assert_eq!(at("BetterAudioPlayer", "#2196f3"), Some(0x21_96f3));
        assert_eq!(at("BetterAudioPlayer", "blue"), None);
        // Questify takes six digits without "#" as a decimal number, Streaks nothing without "#".
        assert_eq!(at("Questify", "123456"), Some(123_456));
        assert_eq!(at("Questify", "off"), None);
        assert_eq!(at("Streaks", "9b39fe"), None);
        assert_eq!(at("Streaks", "#93f"), Some(0x99_33ff));
        assert_eq!(at("ShowMeYourName", "#3aF"), Some(0x33_aaff));
        for words in ["Role", "Role-25", "Role-100", "role+10", ""] {
            assert_eq!(at("ShowMeYourName", words), None, "{words}");
        }
        for id in ["ChannelBadges", "ClientTheme", "CursorBuddy", "MessageFetchTimer", "XSOverlay", "UrlHighlighter"] {
            assert_eq!(at(id, "#ff8800"), Some(0xff_8800), "{id}");
            assert_eq!(at(id, "ff8800"), Some(0xff_8800), "{id}");
            assert_eq!(at(id, ""), None, "{id}");
            assert_eq!(at(id, "€€"), None, "{id}");
        }
    }

    /// Whatever a user stored before stays as it is: the picker changes a setting only when a colour is picked.
    #[test]
    fn stored_values_are_kept_as_they_were_written() {
        let mut state = State::default();
        for (id, key, text) in [
            ("BetterAudioPlayer", "oscilloscopeColor", "#2196F3"),
            ("ChannelBadges", "textBadgeColor", "f80"),
            ("ClientTheme", "color", "#5865f2"),
            ("ShowMeYourName", "nicknameColor", "Role+15"),
            ("Streaks", "goldColor", ""),
        ] {
            assert!(state.set_value(id, key, &json!(text)));
            assert_eq!(state.value(id, key), json!(text));
            assert_eq!(State::from_value(&state.to_value()).value(id, key), json!(text));
        }
    }
}
