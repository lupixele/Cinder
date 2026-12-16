//! Native System24 geometry and shared visual constants.
//!
//! This module is the GPUI counterpart of System24's layout CSS. It deliberately contains no CSS
//! parser or network dependency; explicit custom themes can still override these defaults.

use dc_themes::ThemeLayout;
use gpui::{FontWeight, div, prelude::*, px};

pub(super) const FONT_FAMILY: &str = "DM Mono";
pub(super) const FONT_WEIGHT: f32 = 400.;
pub(super) const DIVIDER_THICKNESS: f32 = 4.;
pub(super) const PANEL_LABEL_SIZE: f32 = 16.;

fn top_tabs() -> Option<super::plugin_hooks::channel_tabs::Cfg> {
    super::plugin_hooks::channel_tabs::config().filter(|config| {
        config.tab_bar_position == crate::plugins::channel_tabs::TabBarPosition::Top
    })
}

/// The height of the primary titlebar control row (buttons, window controls, and tabs row).
pub(super) fn titlebar_row_height() -> f32 {
    top_tabs().map_or(36., |config| {
        super::plugin_hooks::channel_tabs::tab_row_height(&config)
    })
}

/// The top bar matches System24's 36px chrome height (with 6px gap below for panel labels).
pub(super) fn titlebar_height() -> f32 {
    top_tabs().map_or(36., |config| {
        super::plugin_hooks::channel_tabs::top_chrome_height(&config)
    })
}

/// Gap below the top bar so `-9px` panel labels sit cleanly without clipping.
pub(super) fn titlebar_bottom_margin() -> f32 {
    6.
}

/// Keep trailing top-bar actions (friends, inbox, help, update) in the 40px top bar alongside window controls.
pub(super) fn actions_in_channel_header() -> bool {
    false
}

/// Default System24's `--gap`, `--border-thickness`, `--bg-4`, and unrounded panel geometry.
pub(super) fn layout() -> ThemeLayout {
    let border_hover = if crate::branding::selected() == crate::branding::IconSet::Cinder {
        dc_tokens::cinder_accent_color("--border-hover")
    } else {
        dc_tokens::system24_color("--border-hover")
    };
    ThemeLayout {
        gap: 12.,
        radius: 0.,
        border_width: 2.,
        border_color: Some(0x6f6f6f33),
        background: Some(0x141414ff),
        rail_full_height: true,
        shell: dc_themes::layout::ThemeShell {
            divider_thickness: Some(DIVIDER_THICKNESS),
            input_height: Some(54.),
            separate_input: true,
            border_hover,
            border_transition: dc_themes::layout::ThemeTransition {
                ms: 200.,
                curve: [0.25, 0.1, 0.25, 1.],
            },
            ..Default::default()
        },
    }
}

/// Maps `origin/main`'s floating-panel frame IDs to System24's panel caption names.
pub(super) fn panel_label_name(id: &str) -> Option<&'static str> {
    Some(match id {
        "panel-frame-rail" => "nav",
        "panel-frame-channels" => "channels",
        "panel-frame-header" => "channel",
        "panel-frame-messages" => "chat",
        "panel-frame-input" => "input",
        "panel-frame-members" => "members",
        "panel-frame-friends" => "friends",
        "panel-frame-list" => "list",
        "panel-frame-activity" => "activity",
        _ => return None,
    })
}

/// Maps `origin/main`'s floating-panel frame IDs to System24's panel caption labels.
pub(super) fn panel_label_for(id: &str) -> Option<gpui::Stateful<gpui::Div>> {
    panel_label_name(id).map(panel_label)
}

/// The CSS pseudo-element panel caption as a real GPUI element.
pub(super) fn panel_label(label: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(gpui::ElementId::Name(format!("panel-label-{label}").into()))
        .absolute()
        .top(px(-9.))
        .left(px(8.))
        .px_1()
        .bg(super::color("--background-base-low"))
        .text_size(px(PANEL_LABEL_SIZE))
        .line_height(px(PANEL_LABEL_SIZE))
        .font_weight(FontWeight(500.))
        .text_color(super::color("--label-color"))
        .group_hover(label, |style| {
            style.text_color(super::color("--label-hover-color"))
        })
        .child(label)
}

#[cfg(test)]
mod tests {
    #[test]
    fn native_layout_matches_system24_defaults() {
        let layout = super::layout();
        assert_eq!(layout.gap, 12.);
        assert_eq!(layout.radius, 0.);
        assert_eq!(layout.border_width, 2.);
        assert_eq!(layout.border_color, Some(0x6f6f6f33));
        assert_eq!(layout.background, Some(0x141414ff));
        assert!(layout.rail_full_height);
        assert!(layout.shell.border_hover.is_some());
        assert_eq!(layout.shell.border_transition.ms, 200.);
        assert_eq!(super::titlebar_row_height(), 36.);
        assert_eq!(super::titlebar_height(), 36.);
        assert_eq!(super::titlebar_bottom_margin(), 6.);
        assert!(!super::actions_in_channel_header());
    }
}
