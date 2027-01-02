//! ClientTheme (`src/plugins/clientTheme`, GPL-3.0-or-later):
//! applies the chosen hex tint color across Discord's background and surface theme tokens
//! (while native Client Themes preview is inactive) and adds presets + reset card UI.

use super::super::Root;
use super::super::color;
use super::super::settings::theme_mix_tokens;
use crate::plugins::State;
use crate::plugins::client_theme::{
    DEFAULT_COLOR, PRESETS, contrast_warning, hex_to_rgb, normalize_hex, prefers_light_base,
    tint_channel_color,
};
use dc_tokens::Theme;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, Rgba,
    StatefulInteractiveElement, Styled, div, prelude::*, px, rgba,
};

const ID: &str = "ClientTheme";

fn read_in(state: &State) -> Option<[u8; 3]> {
    if !state.is_on(ID) {
        return None;
    }
    let val = state.value(ID, "color");
    let raw = val.as_str().unwrap_or(DEFAULT_COLOR);
    hex_to_rgb(raw).or_else(|| hex_to_rgb(DEFAULT_COLOR))
}

pub(in crate::ui) fn active_tint() -> Option<[u8; 3]> {
    if crate::plugins::bypassed() {
        return None;
    }
    crate::plugins::with(read_in)
}

/// Counts an [`overlay`] whose answer was kept from an earlier call, as asking it again would have.
pub(in crate::ui) fn count_overlay() {
    crate::plugins::note(ID);
}

fn mix_weight(name: &str, tint_is_light: bool, theme_is_light: bool) -> Option<f32> {
    let base_list = if theme_is_light {
        theme_mix_tokens::BASE_LIGHT
    } else {
        theme_mix_tokens::BASE_DARK
    };
    if base_list.binary_search(&name).is_ok() {
        let base_strength = match name {
            "--background-base-lowest" | "--app-frame-background" | "--home-background" => 0.56,
            "--background-base-lower" | "--channel-background-default" => 0.48,
            "--background-base-low" | "--chat-background" | "--chat-background-default" => 0.40,
            "--channeltextarea-background" => 0.44,
            "--modal-background" | "--modal-footer-background" | "--panel-bg" => 0.42,
            _ => 0.36,
        };
        let polarity_adjust = if tint_is_light == theme_is_light {
            1.0
        } else {
            0.72
        };
        return Some(base_strength * polarity_adjust);
    }
    let text_list = if theme_is_light {
        theme_mix_tokens::TEXT_LIGHT
    } else {
        theme_mix_tokens::TEXT_DARK
    };
    if text_list.binary_search(&name).is_ok() {
        return Some(0.18);
    }
    None
}

/// Resolves an overridden surface/accent color for `name`, or `None` when ClientTheme is off.
pub(in crate::ui) fn overlay(name: &str, theme: Theme) -> Option<Rgba> {
    let rgb = active_tint()?;
    let theme_is_light = theme == Theme::Light;
    let tint_is_light = prefers_light_base(rgb);
    let weight = mix_weight(name, tint_is_light, theme_is_light)?;
    let raw = rgba(theme.color(name));
    let mixed = tint_channel_color([raw.r, raw.g, raw.b, raw.a], rgb, weight);
    Some(Rgba {
        r: mixed[0],
        g: mixed[1],
        b: mixed[2],
        a: mixed[3],
    })
}

impl Root {
    /// The colour itself is chosen in the setting's own row: here are Reset, the presets and the contrast warning.
    pub(in crate::ui) fn client_theme_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let current = crate::plugins::with(|state| {
            state
                .value(ID, "color")
                .as_str()
                .and_then(normalize_hex)
                .unwrap_or_else(|| DEFAULT_COLOR.to_owned())
        });
        let rgb = hex_to_rgb(&current).unwrap_or([0x31, 0x33, 0x38]);
        let warning = contrast_warning(rgb, super::super::theme() == Theme::Light);

        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        super::action_chip("client-theme-reset", dc_intl::tr("Reset Color"), false, false)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_plugin_value(ID, "color", &DEFAULT_COLOR.into(), cx);
                            })),
                    ),
            )
            .when_some(warning, |this, msg| {
                this.child(
                    div()
                        .text_size(px(12.))
                        .text_color(color("--text-feedback-warning"))
                        .child(msg),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(6.))
                    .children(PRESETS.iter().map(|(label, hex)| {
                        let c = crate::plugins::client_theme::hex_to_u32(hex).unwrap_or(0x313338);
                        let active = current.eq_ignore_ascii_case(hex);
                        div()
                            .id(gpui::SharedString::from(format!(
                                "client-theme-preset-{hex}"
                            )))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .px(px(8.))
                            .h(px(26.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .bg(color(if active {
                                "--background-mod-strong"
                            } else {
                                "--background-mod-subtle"
                            }))
                            .hover(|s| s.bg(color("--background-mod-normal")))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_plugin_value(ID, "color", &(*hex).into(), cx);
                            }))
                            .child(
                                div()
                                    .flex_none()
                                    .size(px(14.))
                                    .rounded_full()
                                    .bg(rgba((c << 8) | 0xff)),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight(500.))
                                    .text_color(color("--text-default"))
                                    .child(crate::plugins::word(label)),
                            )
                    })),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn off_state_and_overlay_tint_follow_client_theme() {
        let mut state = State::default();
        assert_eq!(read_in(&state), None);
        state.set_enabled(ID, true);
        assert_eq!(read_in(&state), Some([0x31, 0x33, 0x38]));
        state.set_value(ID, "color", &json!("5865F2"));
        assert_eq!(read_in(&state), Some([0x58, 0x65, 0xf2]));
    }
}
